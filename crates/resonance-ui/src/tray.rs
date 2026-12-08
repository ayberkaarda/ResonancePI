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
//! with Windows" and "Quit Resonance", in the interface's language. The two
//! settings are check items whose marks, like every label, are brought up to
//! date from the shared settings on every event the icon receives — the
//! pointer moving over it, a click — since the overlay and the widget can
//! change them, and the language, while the menu is closed. The icon itself
//! is drawn from the active theme's table for the taskbar's mode, and redrawn
//! when the taskbar switches between light and dark or the user picks another
//! preset or accent.

use std::cell::{Cell, RefCell};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;

use crossbeam_channel::Sender;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PostThreadMessageW, TranslateMessage, MSG, WM_QUIT,
};

use crate::hotkey::{self, HotkeyControl};
use crate::i18n::{self, Key, Lang};
use crate::icon::tray_icon_rgba;
use crate::theme::Variant;
use crate::{wake, SharedSettings, UiSignal, Waker};

const OPEN_ITEM_ID: &str = "resonance.open-overlay";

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
    quit: MenuItem,
}

/// The icon and what redrawing it needs. It belongs to the tray thread and
/// lives in its thread-local storage, so the listener's window procedure,
/// which runs on that thread, can redraw it.
struct IconState {
    tray: tray_icon::TrayIcon,
    links: Links,
}

thread_local! {
    static LIVE_ITEMS: RefCell<Option<LiveItems>> = const { RefCell::new(None) };
    static ICON: RefCell<Option<IconState>> = const { RefCell::new(None) };
    /// The dot and wave colours the icon was last drawn in.
    static ICON_INKS: Cell<Option<(egui::Color32, egui::Color32)>> = const { Cell::new(None) };
}

/// What the tray's event handlers reach the rest of the interface through.
///
/// The handlers are process-wide and the icon library keeps the first one set
/// for the life of the process — setting `None` later is silently ignored —
/// so they hold only weak references. Once the interface shuts down, the
/// shared settings and the shortcut (with its system registration) go away
/// with it, and the handlers find nothing to act on.
#[derive(Clone)]
struct Links {
    shared: Weak<SharedSettings>,
    hotkey: Weak<HotkeyControl>,
}

impl Links {
    fn new(shared: &Arc<SharedSettings>, hotkey: &Arc<HotkeyControl>) -> Self {
        Self {
            shared: Arc::downgrade(shared),
            hotkey: Arc::downgrade(hotkey),
        }
    }
}

/// The taskbar's mode; dark is the Windows default and the guess when the
/// setting cannot be read.
fn taskbar_variant() -> Variant {
    if crate::theme::taskbar_prefers_light().unwrap_or(false) {
        Variant::Light
    } else {
        Variant::Dark
    }
}

/// The colours the icon is drawn in right now: the active preset and accent,
/// in the table that matches the taskbar.
fn icon_inks(shared: &SharedSettings) -> (egui::Color32, egui::Color32) {
    let palette = shared.appearance.palette_for(taskbar_variant());
    (palette.accent, palette.ink_primary)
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
fn open_label(lang: Lang, hotkey: &HotkeyControl) -> String {
    if hotkey.is_registered() {
        let shortcut = hotkey::describe(lang, hotkey.config());
        i18n::fmt(lang, Key::TrayOpenResonanceWithShortcut, &[&shortcut])
    } else {
        i18n::tr(lang, Key::TrayOpenResonance).to_owned()
    }
}

/// Brings the live items up to date with the shared settings, while the
/// interface they belong to still exists.
fn sync_items(links: &Links) {
    let (Some(shared), Some(hotkey)) = (links.shared.upgrade(), links.hotkey.upgrade()) else {
        return;
    };
    let lang = shared.lang();
    LIVE_ITEMS.with(|items| {
        if let Some(items) = items.borrow().as_ref() {
            items.open.set_text(open_label(lang, &hotkey));
            items
                .show_widget
                .set_text(i18n::tr(lang, Key::ShowCornerIcon));
            items
                .autostart
                .set_text(i18n::tr(lang, Key::StartWithWindows));
            items.quit.set_text(i18n::tr(lang, Key::TrayQuitResonance));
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
            let links = Links::new(&shared, &hotkey);

            // The listener comes first and is registered for theme changes
            // before the icon is drawn and before readiness is reported: the
            // icon is drawn from what is in effect now, and every change
            // from then on reaches the listener.
            let listener = theme_listener::create();
            if let Some(listener) = &listener {
                shared.appearance.watch(listener.window());
            }

            // Held for the lifetime of this thread; dropped when the pump
            // ends, which is what removes the icon.
            match build_icon(&shared, &hotkey) {
                Ok(tray) => ICON.with(|icon| {
                    *icon.borrow_mut() = Some(IconState {
                        tray,
                        links: links.clone(),
                    });
                }),
                Err(err) => {
                    release_listener(listener, &links);
                    let _ = ready_tx.send(Err(err));
                    return;
                }
            }
            if ready_tx.send(Ok(thread_id)).is_err() {
                release_listener(listener, &links);
                return;
            }

            install_handlers(signal_tx, waker, links.clone());
            // Only weak links outlive this point in the handlers; these are
            // the thread's own strong references, released when it ends.
            drop(hotkey);
            drop(shared);

            pump_messages();
            release_listener(listener, &links);
            ICON.with(|icon| icon.borrow_mut().take());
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

/// Withdraws the listener from the theme watchers, then destroys it.
fn release_listener(listener: Option<theme_listener::Listener>, links: &Links) {
    let Some(listener) = listener else {
        return;
    };
    if let Some(shared) = links.shared.upgrade() {
        shared.appearance.unwatch(listener.window());
    }
    theme_listener::destroy(listener);
}

fn build_icon(
    shared: &SharedSettings,
    hotkey: &HotkeyControl,
) -> Result<tray_icon::TrayIcon, String> {
    let inks = icon_inks(shared);
    ICON_INKS.with(|cell| cell.set(Some(inks)));
    let icon = tray_icon(inks)?;

    let lang = shared.lang();
    let open = MenuItem::with_id(OPEN_ITEM_ID, open_label(lang, hotkey), true, None);
    // The corner widget hides itself from its own menu, so this is the way
    // back; it is a check item that also hides it.
    let show_widget = CheckMenuItem::with_id(
        SHOW_WIDGET_ITEM_ID,
        i18n::tr(lang, Key::ShowCornerIcon),
        true,
        shared.widget_visible.load(Ordering::Relaxed),
        None,
    );
    let autostart = CheckMenuItem::with_id(
        AUTOSTART_ITEM_ID,
        i18n::tr(lang, Key::StartWithWindows),
        true,
        shared.autostart.load(Ordering::Relaxed),
        None,
    );
    let quit = MenuItem::with_id(
        QUIT_ITEM_ID,
        i18n::tr(lang, Key::TrayQuitResonance),
        true,
        None,
    );
    let separator = PredefinedMenuItem::separator();

    let menu = Menu::with_items(&[&open, &show_widget, &autostart, &separator, &quit])
        .map_err(|e| e.to_string())?;

    LIVE_ITEMS.with(|items| {
        *items.borrow_mut() = Some(LiveItems {
            open,
            show_widget,
            autostart,
            quit,
        });
    });

    TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_icon(icon)
        .with_tooltip("Resonance")
        .build()
        .map_err(|e| e.to_string())
}

fn tray_icon((dot, waves): (egui::Color32, egui::Color32)) -> Result<Icon, String> {
    let (rgba, width, height) = tray_icon_rgba(dot, waves);
    Icon::from_rgba(rgba, width, height).map_err(|e| e.to_string())
}

/// Redraws the icon if the colours it should be drawn in changed since it was
/// last drawn: the taskbar switched mode, or the user picked another preset
/// or accent.
///
/// Returns `false` if the icon is busy — this was reached from inside a
/// redraw already under way — so the caller can try again later.
fn refresh_icon() -> bool {
    ICON.with(|icon| {
        let Ok(icon) = icon.try_borrow() else {
            return false;
        };
        let Some(IconState { tray, links }) = icon.as_ref() else {
            return true;
        };
        let Some(shared) = links.shared.upgrade() else {
            return true;
        };
        let inks = icon_inks(&shared);
        if ICON_INKS.with(Cell::get) == Some(inks) {
            return true;
        }
        match tray_icon(inks).and_then(|icon| tray.set_icon(Some(icon)).map_err(|e| e.to_string()))
        {
            Ok(()) => ICON_INKS.with(|cell| cell.set(Some(inks))),
            Err(err) => tracing::warn!(error = %err, "could not redraw the tray icon"),
        }
        true
    })
}

/// A hidden window on the tray thread that redraws the icon. It hears
/// Windows' settings broadcasts, so the icon follows the taskbar's
/// light/dark mode without depending on any other window of ours existing,
/// and it is the window [`crate::theme::Appearance`] posts to when the user
/// picks another preset, accent or mode. Both arrive as window messages,
/// which a modal loop (the tray menu being open) still dispatches. It is
/// never shown.
mod theme_listener {
    use windows::core::w;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, PostMessageW, RegisterClassExW,
        UnregisterClassW, WM_SETTINGCHANGE, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_POPUP,
    };

    use crate::theme::WM_THEME_CHANGED;

    const CLASS: windows::core::PCWSTR = w!("ResonanceTrayThemeListener");

    pub(super) struct Listener {
        instance: HINSTANCE,
        hwnd: HWND,
    }

    impl Listener {
        /// The raw handle, as theme watchers are registered.
        pub(super) fn window(&self) -> isize {
            self.hwnd.0 as isize
        }
    }

    /// Creates the window, or `None` if the system refuses; the icon then
    /// simply keeps the look it started with.
    pub(super) fn create() -> Option<Listener> {
        // SAFETY: A null module name returns this executable's own handle,
        // which needs no release.
        let instance = HINSTANCE::from(unsafe { GetModuleHandleW(None) }.ok()?);
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: CLASS,
            ..Default::default()
        };
        // SAFETY: `class` is fully initialised and only holds static pointers;
        // the system copies it.
        if unsafe { RegisterClassExW(&class) } == 0 {
            return None;
        }
        // SAFETY: Static class and title, no parent, menu or parameter; a
        // zero-sized popup that is never shown. A top-level window rather than
        // a message-only one, because only top-level windows receive
        // broadcasts.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                CLASS,
                w!("Resonance"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )
        };
        match hwnd {
            Ok(hwnd) => Some(Listener { instance, hwnd }),
            Err(_) => {
                // SAFETY: Releasing the class registered just above.
                let _ = unsafe { UnregisterClassW(CLASS, Some(instance)) };
                None
            }
        }
    }

    pub(super) fn destroy(listener: Listener) {
        // SAFETY: Destroying the window this thread created, then releasing
        // its class, on the same thread.
        unsafe {
            let _ = DestroyWindow(listener.hwnd);
            let _ = UnregisterClassW(CLASS, Some(listener.instance));
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if (msg == WM_SETTINGCHANGE || msg == WM_THEME_CHANGED) && !super::refresh_icon() {
            // The icon is mid-redraw; look again once that has finished.
            // SAFETY: Posting a parameterless message to this live window.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_THEME_CHANGED, WPARAM(0), LPARAM(0)) };
        }
        if msg == WM_THEME_CHANGED {
            return LRESULT(0);
        }
        // SAFETY: Every other message is passed on unchanged, as received.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

/// Standard message pump. Runs until `WM_QUIT` arrives, which is what the
/// handle's drop posts.
fn pump_messages() {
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
fn install_handlers(signal_tx: Sender<UiSignal>, waker: Waker, links: Links) {
    let menu_tx = signal_tx.clone();
    let menu_waker = waker.clone();
    let menu_links = links.clone();
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let Some(menu_shared) = menu_links.shared.upgrade() else {
            return;
        };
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
        sync_items(&links);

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
    fn the_handlers_do_not_keep_the_shortcut_or_settings_alive() {
        let hotkey = HotkeyControl::with_registrar(
            resonance_core::messages::ShortcutSet::default(),
            Box::new(crate::hotkey::FakeRegistrar::default()),
        );
        let shared = Arc::new(SharedSettings::new(
            false,
            true,
            crate::theme::Appearance::new(
                resonance_core::messages::ThemeMode::System,
                crate::theme::ThemeId::Violet,
                None,
            ),
        ));
        let links = Links::new(&shared, &hotkey);

        drop(hotkey);
        drop(shared);

        assert!(links.hotkey.upgrade().is_none());
        assert!(links.shared.upgrade().is_none());
        // And a late event is a no-op rather than a crash.
        sync_items(&links);
    }

    /// A theme change reaches the listener as a message addressed to its
    /// window, which a modal menu loop still dispatches; a thread message
    /// would be dropped there. Withdrawn, the window hears nothing more.
    #[test]
    fn a_theme_change_is_posted_to_the_listener_window() {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, PM_REMOVE};

        use crate::theme::{AccentId, Appearance, ThemeId, WM_THEME_CHANGED};

        let listener = theme_listener::create().expect("a hidden listener window");
        let window = listener.window();
        let hwnd = HWND(window as *mut core::ffi::c_void);
        let appearance = Appearance::new(
            resonance_core::messages::ThemeMode::Dark,
            ThemeId::Violet,
            None,
        );
        let posted = || {
            let mut msg = MSG::default();
            // SAFETY: `msg` is a live MSG; the filter names this thread's own
            // window and the one message being checked for.
            let found = unsafe {
                PeekMessageW(
                    &mut msg,
                    Some(hwnd),
                    WM_THEME_CHANGED,
                    WM_THEME_CHANGED,
                    PM_REMOVE,
                )
            };
            found.as_bool().then_some(msg.hwnd)
        };

        appearance.watch(window);
        appearance.set_accent(Some(AccentId::Mint));
        assert_eq!(posted(), Some(hwnd));

        appearance.unwatch(window);
        appearance.set_theme(ThemeId::Forest);
        assert_eq!(posted(), None);

        theme_listener::destroy(listener);
    }

    /// The menu's labels follow the language setting the next time the
    /// icon hears from the pointer, before a menu can open.
    #[test]
    fn the_menu_follows_the_language_setting() {
        let hotkey = HotkeyControl::with_registrar(
            resonance_core::messages::ShortcutSet::default(),
            Box::new(crate::hotkey::FakeRegistrar::default()),
        );
        let shared = Arc::new(SharedSettings::new(
            false,
            true,
            crate::theme::Appearance::new(
                resonance_core::messages::ThemeMode::System,
                crate::theme::ThemeId::Violet,
                None,
            ),
        ));
        let item = |id: &str| MenuItem::with_id(id, "", true, None);
        let check = |id: &str| CheckMenuItem::with_id(id, "", true, false, None);
        LIVE_ITEMS.with(|items| {
            *items.borrow_mut() = Some(LiveItems {
                open: item(OPEN_ITEM_ID),
                show_widget: check(SHOW_WIDGET_ITEM_ID),
                autostart: check(AUTOSTART_ITEM_ID),
                quit: item(QUIT_ITEM_ID),
            });
        });
        let links = Links::new(&shared, &hotkey);
        let texts = || {
            LIVE_ITEMS.with(|items| {
                let items = items.borrow();
                let items = items.as_ref().expect("live items");
                [
                    items.open.text(),
                    items.show_widget.text(),
                    items.autostart.text(),
                    items.quit.text(),
                ]
            })
        };

        sync_items(&links);
        assert_eq!(
            texts(),
            [
                "Open Resonance",
                "Show corner icon",
                "Start with Windows",
                "Quit Resonance"
            ]
        );

        shared.set_language(resonance_core::messages::Language::Turkish);
        sync_items(&links);
        assert_eq!(
            texts(),
            [
                "Resonance’ı aç",
                "Köşe simgesini göster",
                "Windows ile başlat",
                "Resonance’tan çık"
            ]
        );
        LIVE_ITEMS.with(|items| items.borrow_mut().take());
    }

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
