//! Notification-area icon, owned by a dedicated message-pump thread.
//!
//! The icon has to outlive the overlay window: it is how the user brings the
//! overlay back after closing it, so it cannot depend on the overlay's event
//! loop being alive. The Windows implementation behind it does not pump
//! messages on its own — it relies on the caller running a loop on the thread
//! that created the icon — so this module owns that thread and that loop.
//!
//! The thread sleeps inside `GetMessageW` and is woken only by an actual user
//! interaction, so it costs nothing while idle.
//!
//! The menu reads "Open Resonance (<shortcut>)", "Show corner icon", "Start
//! with Windows" and "Quit Resonance". The two settings are check items whose
//! marks are brought up to date from the shared settings on every event the
//! icon receives — the pointer moving over it, a click — since the overlay
//! and the widget can change both while the menu is closed. The icon itself
//! is redrawn when the taskbar switches between light and dark.

use std::cell::{Cell, RefCell};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread::JoinHandle;

use crossbeam_channel::Sender;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PostThreadMessageW, TranslateMessage, MSG, WM_APP, WM_QUIT,
};

use crate::hotkey::{self, HotkeyControl};
use crate::icon::tray_icon_rgba;
use crate::{wake, SharedSettings, UiSignal, Waker};

const OPEN_ITEM_ID: &str = "resonance.open-overlay";

/// Asks the tray thread to check whether its icon needs redrawing for the
/// taskbar's light or dark mode.
const WM_TRAY_THEME: u32 = WM_APP + 1;
const SHOW_WIDGET_ITEM_ID: &str = "resonance.show-widget";
const AUTOSTART_ITEM_ID: &str = "resonance.autostart";
const QUIT_ITEM_ID: &str = "resonance.quit";

/// The menu items whose label or mark changes while the application runs.
/// They belong to the tray thread, so they live in its thread-local storage;
/// the event handlers below run on that thread and reach them there.
struct LiveItems {
    open: MenuItem,
    show_widget: CheckMenuItem,
    autostart: CheckMenuItem,
}

thread_local! {
    static LIVE_ITEMS: RefCell<Option<LiveItems>> = const { RefCell::new(None) };
    /// The taskbar mode the icon was last drawn for.
    static ICON_LIGHT: Cell<bool> = const { Cell::new(false) };
}

/// Asks the tray thread, if it is running, to redraw its icon should the
/// taskbar have switched between light and dark.
pub(crate) fn notify_theme_change(shared: &SharedSettings) {
    let thread_id = shared.tray_thread.load(Ordering::Relaxed);
    if thread_id == 0 {
        return;
    }
    // SAFETY: Posting a parameterless message to the tray thread's queue. The
    // id is cleared before that thread ends (see `spawn`), and a stale id at
    // worst makes the post fail, which is ignored.
    let _ = unsafe { PostThreadMessageW(thread_id, WM_TRAY_THEME, WPARAM(0), LPARAM(0)) };
}

/// The taskbar's mode; dark is the Windows default and the guess when the
/// setting cannot be read.
fn light_taskbar() -> bool {
    crate::theme::taskbar_prefers_light().unwrap_or(false)
}

/// What a menu item asks for, given the settings as they stand. The check
/// items flip the setting rather than read the mark the menu showed.
fn signal_for(item: &str, widget_visible: bool, autostart: bool) -> Option<UiSignal> {
    Some(match item {
        OPEN_ITEM_ID => UiSignal::OpenOverlay,
        SHOW_WIDGET_ITEM_ID if widget_visible => UiSignal::HideWidget,
        SHOW_WIDGET_ITEM_ID => UiSignal::ShowWidget,
        AUTOSTART_ITEM_ID => UiSignal::SetAutostart(!autostart),
        QUIT_ITEM_ID => UiSignal::Quit,
        _ => return None,
    })
}

/// "Open Resonance (Ctrl+Alt+V)", or without the shortcut while none is
/// registered.
fn open_label(hotkey: &HotkeyControl) -> String {
    if hotkey.is_registered() {
        format!("Open Resonance ({})", hotkey::describe(hotkey.config()))
    } else {
        "Open Resonance".to_owned()
    }
}

/// Brings the live items up to date with the shared settings.
fn sync_items(shared: &SharedSettings, hotkey: &HotkeyControl) {
    LIVE_ITEMS.with(|items| {
        if let Some(items) = items.borrow().as_ref() {
            items.open.set_text(open_label(hotkey));
            items
                .show_widget
                .set_checked(shared.widget_visible.load(Ordering::Relaxed));
            items
                .autostart
                .set_checked(shared.autostart.load(Ordering::Relaxed));
        }
    });
}

/// A running tray icon. Dropping it stops the thread, which removes the icon
/// from the notification area.
pub(crate) struct Tray {
    thread_id: u32,
    handle: Option<JoinHandle<()>>,
}

/// Creates the icon on its own thread and starts pumping messages for it.
///
/// The icon and its menu are built inside the thread because they belong to
/// the thread whose message queue serves them; they are never moved across a
/// thread boundary.
pub(crate) fn spawn(
    signal_tx: Sender<UiSignal>,
    waker: Waker,
    shared: Arc<SharedSettings>,
    hotkey: Arc<HotkeyControl>,
) -> Result<Tray, String> {
    let (ready_tx, ready_rx) = crossbeam_channel::bounded::<Result<u32, String>>(1);

    let handle = std::thread::Builder::new()
        .name("resonance-tray".into())
        .spawn(move || {
            // SAFETY: GetCurrentThreadId reads the calling thread's own id and
            // cannot fail or touch memory we own.
            let thread_id = unsafe { GetCurrentThreadId() };

            // Held for the lifetime of this thread; dropped when the pump ends,
            // which is what removes the icon.
            let tray = match build_icon(&shared, &hotkey) {
                Ok(tray) => {
                    if ready_tx.send(Ok(thread_id)).is_err() {
                        return;
                    }
                    tray
                }
                Err(err) => {
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            };

            shared.tray_thread.store(thread_id, Ordering::Relaxed);
            install_handlers(signal_tx, waker, Arc::clone(&shared), hotkey);
            pump_messages(&tray);
            shared.tray_thread.store(0, Ordering::Relaxed);

            // The handlers are process-wide and hold the shared settings and
            // the shortcut; clearing them lets those go — and the shortcut's
            // registration with them — when the interface shuts down, rather
            // than at process exit.
            MenuEvent::set_event_handler(None::<fn(MenuEvent)>);
            TrayIconEvent::set_event_handler(None::<fn(TrayIconEvent)>);
            LIVE_ITEMS.with(|items| items.borrow_mut().take());
        })
        .map_err(|e| e.to_string())?;

    match ready_rx.recv() {
        Ok(Ok(thread_id)) => Ok(Tray {
            thread_id,
            handle: Some(handle),
        }),
        Ok(Err(err)) => {
            let _ = handle.join();
            Err(err)
        }
        Err(_) => {
            let _ = handle.join();
            Err("the tray thread stopped before it was ready".to_owned())
        }
    }
}

fn build_icon(
    shared: &SharedSettings,
    hotkey: &HotkeyControl,
) -> Result<tray_icon::TrayIcon, String> {
    let light = light_taskbar();
    ICON_LIGHT.with(|cell| cell.set(light));
    let icon = tray_icon(light)?;

    let open = MenuItem::with_id(OPEN_ITEM_ID, open_label(hotkey), true, None);
    // The corner widget hides itself from its own menu, so this is the way
    // back; it is a check item that also hides it.
    let show_widget = CheckMenuItem::with_id(
        SHOW_WIDGET_ITEM_ID,
        "Show corner icon",
        true,
        shared.widget_visible.load(Ordering::Relaxed),
        None,
    );
    let autostart = CheckMenuItem::with_id(
        AUTOSTART_ITEM_ID,
        "Start with Windows",
        true,
        shared.autostart.load(Ordering::Relaxed),
        None,
    );
    let quit = MenuItem::with_id(QUIT_ITEM_ID, "Quit Resonance", true, None);
    let separator = PredefinedMenuItem::separator();

    let menu = Menu::with_items(&[&open, &show_widget, &autostart, &separator, &quit])
        .map_err(|e| e.to_string())?;

    LIVE_ITEMS.with(|items| {
        *items.borrow_mut() = Some(LiveItems {
            open,
            show_widget,
            autostart,
        });
    });

    TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_icon(icon)
        .with_tooltip("Resonance")
        .build()
        .map_err(|e| e.to_string())
}

fn tray_icon(light_taskbar: bool) -> Result<Icon, String> {
    let (rgba, width, height) = tray_icon_rgba(light_taskbar);
    Icon::from_rgba(rgba, width, height).map_err(|e| e.to_string())
}

/// Redraws the icon if the taskbar's mode changed since it was last drawn.
fn refresh_icon(tray: &tray_icon::TrayIcon) {
    let light = light_taskbar();
    if ICON_LIGHT.with(Cell::get) == light {
        return;
    }
    match tray_icon(light).and_then(|icon| tray.set_icon(Some(icon)).map_err(|e| e.to_string())) {
        Ok(()) => ICON_LIGHT.with(|cell| cell.set(light)),
        Err(err) => tracing::warn!(error = %err, "could not redraw the tray icon"),
    }
}

/// Standard message pump, with one thread message of our own. Runs until
/// `WM_QUIT` arrives, which is what the handle's drop posts.
fn pump_messages(tray: &tray_icon::TrayIcon) {
    let mut msg = MSG::default();
    loop {
        // SAFETY: `msg` is a live, correctly aligned MSG for the duration of
        // the call. A null window filter asks for every message belonging to
        // this thread, which is where the icon's messages are delivered.
        let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };

        // Zero means WM_QUIT was received; -1 means the queue broke. Either
        // way this thread is done.
        if result.0 <= 0 {
            break;
        }

        // A thread message has no window to be dispatched to.
        if msg.message == WM_TRAY_THEME {
            refresh_icon(tray);
            continue;
        }

        // SAFETY: `msg` was just filled in by a successful GetMessageW call and
        // stays valid and owned by this thread across both calls.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Installs the process-wide menu and click callbacks.
///
/// These fire on this thread, from inside the pump above, so they do as little
/// as possible: hand the signal over and wake the overlay if one is open.
fn install_handlers(
    signal_tx: Sender<UiSignal>,
    waker: Waker,
    shared: Arc<SharedSettings>,
    hotkey: Arc<HotkeyControl>,
) {
    let menu_tx = signal_tx.clone();
    let menu_waker = waker.clone();
    let menu_shared = Arc::clone(&shared);
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let Some(signal) = signal_for(
            event.id.0.as_str(),
            menu_shared.widget_visible.load(Ordering::Relaxed),
            menu_shared.autostart.load(Ordering::Relaxed),
        ) else {
            tracing::trace!(id = event.id.0.as_str(), "ignoring unknown tray menu item");
            return;
        };

        // The mark is put right straight away, ahead of the loop that records
        // the setting.
        LIVE_ITEMS.with(|items| {
            if let Some(items) = items.borrow().as_ref() {
                match signal {
                    UiSignal::ShowWidget => items.show_widget.set_checked(true),
                    UiSignal::HideWidget => items.show_widget.set_checked(false),
                    UiSignal::SetAutostart(enabled) => items.autostart.set_checked(enabled),
                    _ => {}
                }
            }
        });

        send(&menu_tx, &menu_waker, signal);
    }));

    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        // Every event the icon gets — the pointer entering or moving over it,
        // a click — comes before the menu a right-click opens, so the menu is
        // brought up to date on each; it is a few cheap property writes.
        sync_items(&shared, &hotkey);

        // Only a completed left click toggles; the right button belongs to the
        // context menu, and reacting on button-down would fire twice.
        if let TrayIconEvent::Click {
            button: tray_icon::MouseButton::Left,
            button_state: tray_icon::MouseButtonState::Up,
            ..
        } = event
        {
            send(&signal_tx, &waker, UiSignal::ToggleOverlay);
        }
    }));
}

fn send(signal_tx: &Sender<UiSignal>, waker: &Waker, signal: UiSignal) {
    if signal_tx.send(signal).is_err() {
        tracing::warn!("the interface is no longer listening for tray signals");
        return;
    }

    // Nudges the overlay if one is open. When it is closed there is nothing to
    // repaint: the signal is already queued and the thread waiting on that
    // queue will pick it up.
    wake(waker);
}

impl Drop for Tray {
    fn drop(&mut self) {
        // SAFETY: Posting WM_QUIT to the tray thread's queue. The id was
        // captured on that thread and the thread is still alive because we are
        // about to join it, so the id cannot have been recycled yet.
        let posted = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };

        if posted.is_err() {
            tracing::warn!("could not signal the tray thread to stop");
        }

        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_resonance_never_toggles_the_panel_closed() {
        assert_eq!(
            signal_for(OPEN_ITEM_ID, true, false),
            Some(UiSignal::OpenOverlay)
        );
    }

    #[test]
    fn the_check_items_flip_the_setting_as_it_stands() {
        assert_eq!(
            signal_for(SHOW_WIDGET_ITEM_ID, true, false),
            Some(UiSignal::HideWidget)
        );
        assert_eq!(
            signal_for(SHOW_WIDGET_ITEM_ID, false, false),
            Some(UiSignal::ShowWidget)
        );
        assert_eq!(
            signal_for(AUTOSTART_ITEM_ID, false, true),
            Some(UiSignal::SetAutostart(false))
        );
        assert_eq!(
            signal_for(AUTOSTART_ITEM_ID, false, false),
            Some(UiSignal::SetAutostart(true))
        );
        assert_eq!(signal_for(QUIT_ITEM_ID, false, false), Some(UiSignal::Quit));
        assert_eq!(signal_for("something.else", false, false), None);
    }
}
