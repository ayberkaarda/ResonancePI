//! Overlay panel, corner widget and notification-area icon for Resonance.
//!
//! This crate is self-contained: it is handed a command sender and a snapshot
//! receiver and drives the whole interface from those two channels. It holds no
//! reference to the audio backend and knows nothing about how snapshots are
//! produced.
//!
//! # Shape of the interface
//!
//! The tray icon and the keyboard shortcut each own a small thread with its own
//! message pump, and they are the only things that exist at rest. The windowing
//! and rendering stack is *not* started until the user actually asks for the
//! overlay: creating a window brings up a real OpenGL context and the graphics
//! driver behind it, which costs tens of megabytes that a background utility
//! has no business holding while nothing is on screen.
//!
//! So [`run`] sleeps on a channel. Each time the user toggles the overlay it
//! starts the windowing stack, which blocks until the overlay is dismissed, and
//! then tears it right back down and goes to sleep again.
//!
//! [`run`] blocks until the user quits.

mod app;
mod app_icon;
mod file_dialog;
mod hotkey;
mod i18n;
mod icon;
mod layered;
mod overlay;
mod pump;
mod switching;
mod theme;
mod theme_presets;
mod toast;
mod transfer;
mod tray;
mod update;
mod widget;

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crossbeam_channel::{Receiver, Sender};
use resonance_core::messages::{
    AccentId, DeviceHotkey, EndpointId, HotkeyConfig, ImportedSettings, Language, ShortcutAction,
    ShortcutSet, Snapshot, ThemeId, ThemeMode, UiCommand,
};

use app::{lock, ResonanceApp};
use hotkey::HotkeyControl;
use i18n::Lang;
use overlay::{overlay_viewport, OverlayState};
use switching::{Effect, PriorityTracker, Switcher};
use theme::Appearance;
use toast::Toast;

/// Something that asks the interface to change, raised from the tray icon or
/// the keyboard shortcut rather than from the interface itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UiSignal {
    ToggleOverlay,
    /// Show the overlay, or bring it forward if it is already open: the tray
    /// menu's "Open Resonance", which should never close it.
    OpenOverlay,
    /// Put the corner widget back on screen, raised from the tray menu.
    ShowWidget,
    /// Take the corner widget off screen, raised from its own menu or the
    /// tray menu.
    HideWidget,
    /// Turn "start with Windows" on or off, raised from the tray menu.
    SetAutostart(bool),
    Quit,
}

/// The settings saved by the backend that the interface needs before the
/// first snapshot arrives.
#[derive(Debug, Clone)]
pub struct InitialSettings {
    /// The shortcut that shows and hides the panel.
    pub hotkey: HotkeyConfig,
    /// The shortcut that moves to the next output device, if one is set.
    pub cycle_hotkey: Option<HotkeyConfig>,
    /// One shortcut per output device that has one.
    pub device_hotkeys: Vec<DeviceHotkey>,
    /// Whether "start with Windows" is on.
    pub autostart: bool,
    /// Whether the corner widget is on screen.
    pub widget_visible: bool,
    /// Where the corner widget was last dragged to, or `None` to dock it to
    /// its default corner.
    pub widget_position: Option<(f32, f32)>,
    /// Light, dark, or following Windows.
    pub theme_mode: ThemeMode,
    /// The colour preset.
    pub theme_id: ThemeId,
    /// An accent that replaces the preset's own, if the user picked one.
    pub accent_override: Option<AccentId>,
    /// The language the interface is shown in.
    pub language: Language,
    /// Whether the update check is on.
    pub check_for_updates: bool,
    /// When an update check last got an answer, in seconds since the Unix
    /// epoch.
    pub last_update_check: Option<u64>,
    /// The newest release an update check has found.
    pub known_update: Option<String>,
    /// The profile store's own files, which an export never writes over.
    pub protected_files: Vec<std::path::PathBuf>,
}

/// Settings that more than one of the interface's threads reads and changes:
/// the overlay's settings view, the tray menu and the corner widget.
///
/// Each value is the interface's own record of what is in effect; every
/// change is also sent to the backend as a `UiCommand` to be stored.
pub(crate) struct SharedSettings {
    pub(crate) appearance: Appearance,
    pub(crate) autostart: AtomicBool,
    pub(crate) widget_visible: AtomicBool,
    /// The language setting, as its place in [`Language::ALL`].
    language: AtomicU8,
    /// The Windows display language, read once at startup, which the
    /// setting's "same as Windows" stands for.
    system_lang: Lang,
    /// The update check's setting and what it has found.
    pub(crate) updates: update::Updates,
}

impl SharedSettings {
    /// Settings that follow the system language, taken here as English, so
    /// whatever builds them reads the same on every machine.
    pub(crate) fn new(autostart: bool, widget_visible: bool, appearance: Appearance) -> Self {
        Self {
            appearance,
            autostart: AtomicBool::new(autostart),
            widget_visible: AtomicBool::new(widget_visible),
            language: AtomicU8::new(0),
            system_lang: Lang::En,
            updates: update::Updates::default(),
        }
    }

    /// The same, with a language setting and the system language it falls
    /// back to.
    pub(crate) fn with_language(mut self, language: Language, system_lang: Lang) -> Self {
        self.set_language(language);
        self.system_lang = system_lang;
        self
    }

    /// The language setting.
    pub(crate) fn language(&self) -> Language {
        Language::ALL
            .get(usize::from(self.language.load(Ordering::Relaxed)))
            .copied()
            .unwrap_or_default()
    }

    /// Changes the language setting. Returns whether it changed.
    pub(crate) fn set_language(&self, language: Language) -> bool {
        let index = Language::ALL
            .iter()
            .position(|choice| *choice == language)
            .unwrap_or(0) as u8;
        self.language.swap(index, Ordering::Relaxed) != index
    }

    /// The language the interface is drawn in now: the setting, or the
    /// system language when the setting follows it.
    pub(crate) fn lang(&self) -> Lang {
        Lang::resolve(self.language(), self.system_lang)
    }

    /// The system language, which "same as Windows" stands for.
    pub(crate) fn system_lang(&self) -> Lang {
        self.system_lang
    }

    /// The same, with the update check's setting and record.
    pub(crate) fn with_updates(mut self, updates: update::Updates) -> Self {
        self.updates = updates;
        self
    }
}

/// A way to nudge the overlay, when there is one.
///
/// The drawing context only exists while the overlay window does, so this holds
/// a context between the moment the overlay opens and the moment it closes, and
/// nothing the rest of the time.
pub(crate) type Waker = Arc<Mutex<Option<egui::Context>>>;

/// Asks the overlay to repaint. Does nothing when the overlay is closed, which
/// is exactly what should happen: there is no window to refresh, and the state
/// to display is picked up when one is next opened.
pub(crate) fn wake(waker: &Waker) {
    if let Some(ctx) = lock(waker).as_ref() {
        ctx.request_repaint();
    }
}

/// Shared flags the overlay sets on its way out, telling the loop below why it
/// closed.
#[derive(Clone, Default)]
pub(crate) struct ExitFlags {
    /// The user quit the application from inside the overlay.
    pub(crate) quit: Arc<AtomicBool>,
    /// The overlay needs to come straight back with a rebuilt window, because
    /// a setting changed that is fixed when the window is created.
    pub(crate) restart: Arc<AtomicBool>,
}

impl ExitFlags {
    fn take(flag: &AtomicBool) -> bool {
        flag.swap(false, Ordering::Relaxed)
    }
}

/// Runs the interface until the user quits.
///
/// Sets up the notification-area icon, the corner widget and the system-wide
/// keyboard shortcut, then waits. The overlay window and everything behind it
/// are created the first time the user toggles it and destroyed again each
/// time it is dismissed.
///
/// `ui_cmd_tx` carries everything the user does to the backend. `snapshot_rx`
/// delivers the state to display; only the newest snapshot is ever rendered,
/// and older ones are discarded without being drawn.
///
/// `initial` holds the saved settings the interface needs before any snapshot
/// has arrived. Every later change to them is applied here first and then
/// sent back over `ui_cmd_tx` for the backend to store.
pub fn run(
    ui_cmd_tx: Sender<UiCommand>,
    snapshot_rx: Receiver<Snapshot>,
    initial: InitialSettings,
) -> eframe::Result {
    let (signal_tx, signal_rx) = crossbeam_channel::unbounded::<UiSignal>();
    let (bridge_shutdown_tx, bridge_shutdown_rx) = crossbeam_channel::bounded::<()>(0);

    let waker: Waker = Arc::new(Mutex::new(None));
    let latest_snapshot: Arc<Mutex<Option<Snapshot>>> = Arc::new(Mutex::new(None));
    let exit_flags = ExitFlags::default();
    let shared = Arc::new(
        SharedSettings::new(
            initial.autostart,
            initial.widget_visible,
            Appearance::new(
                initial.theme_mode,
                initial.theme_id,
                initial.accent_override,
            ),
        )
        .with_language(initial.language, i18n::system_lang())
        .with_updates(update::Updates::new(
            initial.check_for_updates,
            initial.last_update_check,
            initial.known_update.clone(),
        )),
    );

    // The toast that confirms a device shortcut. Its thread starts the first
    // time one is shown.
    let toast = Toast::new(Arc::clone(&shared));

    let (press_tx, press_rx) = crossbeam_channel::unbounded::<ShortcutAction>();

    // The shortcuts are shared with the settings view, which re-registers
    // them when the user records or clears one, and with the tray menu and
    // the widget, which name the panel's. They are released once everything
    // holding them has let go.
    let hotkey = HotkeyControl::new(
        ShortcutSet {
            open_panel: initial.hotkey,
            cycle: initial.cycle_hotkey,
            devices: initial.device_hotkeys.clone(),
        },
        shortcut_handler(ShortcutContext {
            signal_tx: signal_tx.clone(),
            waker: waker.clone(),
            press_tx,
        }),
    );

    spawn_snapshot_bridge(BridgeContext {
        snapshot_rx,
        press_rx,
        shutdown_rx: bridge_shutdown_rx,
        latest_snapshot: Arc::clone(&latest_snapshot),
        waker: waker.clone(),
        toast: Arc::clone(&toast),
        ui_cmd_tx: ui_cmd_tx.clone(),
        imported: ImportedContext {
            shared: Arc::clone(&shared),
            hotkey: Arc::clone(&hotkey),
            signal_tx: signal_tx.clone(),
            waker: waker.clone(),
        },
    });

    let refused = hotkey.start();
    if refused.contains(&ShortcutAction::OpenPanel) {
        tracing::info!("the overlay shortcut is unavailable; use the tray icon instead");
    }
    if !refused.is_empty() {
        tracing::info!(
            count = refused.len(),
            "some shortcuts are in use by other applications"
        );
    }

    // Held for its side effect: the icon disappears when it is dropped, at the
    // end of this function.
    let _tray = match tray::spawn(
        signal_tx.clone(),
        waker.clone(),
        Arc::clone(&shared),
        Arc::clone(&hotkey),
    ) {
        Ok(tray) => Some(tray),
        Err(err) => {
            tracing::error!(error = %err, "could not create the tray icon");
            None
        }
    };

    // Held for its side effect too: the widget leaves the screen when it is
    // dropped, at the end of this function. It is created even when the saved
    // setting says hidden, so the tray menu can bring it back without having
    // to build a window first.
    //
    // It reads the same shared snapshot the overlay panel does — that is where
    // the endpoints it lists come from — and sends the two commands it owns
    // (switching an endpoint, recording where it was dragged to) straight to
    // the backend, since neither needs anything from this thread.
    let widget = match widget::spawn(widget::WidgetContext {
        signal_tx: signal_tx.clone(),
        ui_cmd_tx: ui_cmd_tx.clone(),
        waker: waker.clone(),
        snapshot: Arc::clone(&latest_snapshot),
        shared: Arc::clone(&shared),
        hotkey: Arc::clone(&hotkey),
        position: initial.widget_position,
    }) {
        Ok(widget) => Some(widget),
        Err(err) => {
            tracing::error!(error = %err, "could not create the corner widget");
            None
        }
    };

    if let Some(widget) = &widget {
        toast.set_anchor(widget.window());
    }

    // The update check, when it is on and due: a little after startup and
    // then whenever a day has passed; the settings view runs the same one
    // when the user asks.
    let updates = update::Checker::new(
        Arc::clone(&shared),
        ui_cmd_tx.clone(),
        waker.clone(),
        Some(Arc::clone(&toast)),
    );
    updates.start_automatic();

    let mut overlay =
        OverlayState::new(ui_cmd_tx.clone(), Arc::clone(&hotkey), Arc::clone(&shared));
    overlay.set_protected_files(initial.protected_files.clone());
    overlay.set_update_checker(updates);
    let state = Arc::new(Mutex::new(overlay));

    let result = main_loop(MainLoopContext {
        signal_rx: &signal_rx,
        ui_cmd_tx: &ui_cmd_tx,
        state: &state,
        latest_snapshot: &latest_snapshot,
        waker: &waker,
        exit_flags: &exit_flags,
        widget: widget.as_ref(),
        shared: &shared,
    });

    // The widget's window goes away with `widget` below; a toast raised after
    // that must not look for it.
    toast.set_anchor(0);

    // Stops the bridge thread before the channels it holds go away.
    drop(bridge_shutdown_tx);

    result
}

/// What a pressed shortcut needs to act on.
struct ShortcutContext {
    signal_tx: Sender<UiSignal>,
    waker: Waker,
    /// Device and cycle presses, handed to the snapshot bridge.
    press_tx: Sender<ShortcutAction>,
}

/// What a pressed shortcut does, run on the shortcut thread.
///
/// The panel's shortcut toggles the panel, as it always has. A device or
/// cycle press is handed to the snapshot bridge, the one thread that knows
/// the newest snapshot and the switch being followed (see `switching`).
fn shortcut_handler(context: ShortcutContext) -> impl Fn(ShortcutAction) + Send + Sync + 'static {
    move |action| match action {
        ShortcutAction::OpenPanel => {
            if context.signal_tx.send(UiSignal::ToggleOverlay).is_ok() {
                wake(&context.waker);
            }
        }
        other => {
            if context.press_tx.send(other).is_err() {
                tracing::warn!("the snapshot bridge had stopped when a shortcut was pressed");
            }
        }
    }
}

/// Everything [`main_loop`] needs, bundled so the function takes one argument
/// instead of eight.
struct MainLoopContext<'a> {
    signal_rx: &'a Receiver<UiSignal>,
    ui_cmd_tx: &'a Sender<UiCommand>,
    state: &'a Arc<Mutex<OverlayState>>,
    latest_snapshot: &'a Arc<Mutex<Option<Snapshot>>>,
    waker: &'a Waker,
    exit_flags: &'a ExitFlags,
    widget: Option<&'a widget::Widget>,
    /// Holds whether the corner widget is meant to be on screen — the same
    /// thing `Settings.widget_visible` records — so the panel's open/close
    /// handling below can put it back after hiding it for the panel, without
    /// that temporary hide ever touching the saved setting.
    shared: &'a Arc<SharedSettings>,
}

/// Sleeps until something asks for the overlay, shows it, and sleeps again.
fn main_loop(ctx: MainLoopContext<'_>) -> eframe::Result {
    let MainLoopContext {
        signal_rx,
        ui_cmd_tx,
        state,
        latest_snapshot,
        waker,
        exit_flags,
        widget,
        shared,
    } = ctx;

    loop {
        match signal_rx.recv() {
            // Every sender is gone, so nothing can ask for the overlay again.
            Err(_) => return Ok(()),
            // The window is shown or hidden here and the setting is recorded
            // afterwards, in that order: the visible state is what the user
            // asked for, and storing it is bookkeeping that must not decide
            // whether the widget moves.
            Ok(UiSignal::ShowWidget) => set_widget_visible(ui_cmd_tx, shared, widget, true),
            Ok(UiSignal::HideWidget) => set_widget_visible(ui_cmd_tx, shared, widget, false),
            Ok(UiSignal::SetAutostart(enabled)) => {
                shared.autostart.store(enabled, Ordering::Relaxed);
                if ui_cmd_tx.send(UiCommand::SetAutostart(enabled)).is_err() {
                    tracing::warn!("the backend had already stopped when autostart was toggled");
                }
            }
            Ok(UiSignal::Quit) => {
                if ui_cmd_tx.send(UiCommand::Quit).is_err() {
                    tracing::warn!("the backend had already stopped when quit was requested");
                }
                return Ok(());
            }
            Ok(UiSignal::ToggleOverlay | UiSignal::OpenOverlay) => {
                // The widget and the full panel both floating on screen at
                // once is visual clutter the panel already makes redundant —
                // it opens from the same click/shortcut/menu the widget
                // offers. Hidden here only for the panel's lifetime, not
                // recorded as a setting. Afterwards it comes back only if
                // the setting still says so: the settings view and the tray
                // menu can both change it while the panel is up.
                if let Some(widget) = widget {
                    widget.hide();
                }

                show_overlay_until_closed(
                    signal_rx,
                    ui_cmd_tx,
                    state,
                    latest_snapshot,
                    waker,
                    exit_flags,
                )?;

                if shared.widget_visible.load(Ordering::Relaxed) {
                    if let Some(widget) = widget {
                        widget.show();
                    }
                }

                if ExitFlags::take(&exit_flags.quit) {
                    return Ok(());
                }
            }
        }
    }
}

/// Moves the corner widget on or off screen and records the new setting.
fn set_widget_visible(
    ui_cmd_tx: &Sender<UiCommand>,
    shared: &SharedSettings,
    widget: Option<&widget::Widget>,
    show: bool,
) {
    shared.widget_visible.store(show, Ordering::Relaxed);
    if let Some(widget) = widget {
        if show {
            widget.show();
        } else {
            widget.hide();
        }
    }

    if ui_cmd_tx.send(UiCommand::SetWidgetVisible(show)).is_err() {
        tracing::warn!("the backend had already stopped when the widget was toggled");
    }
}

/// Shows the overlay, blocking until it is dismissed.
///
/// Settings that are fixed when a window is created — whether its surface has
/// per-pixel transparency, in particular — cannot be changed on a live window.
/// Changing one asks for a restart instead, and this loop immediately builds a
/// fresh window rather than making the user reopen the overlay by hand.
fn show_overlay_until_closed(
    signal_rx: &Receiver<UiSignal>,
    ui_cmd_tx: &Sender<UiCommand>,
    state: &Arc<Mutex<OverlayState>>,
    latest_snapshot: &Arc<Mutex<Option<Snapshot>>>,
    waker: &Waker,
    exit_flags: &ExitFlags,
) -> eframe::Result {
    loop {
        let options = eframe::NativeOptions {
            viewport: overlay_viewport(&lock(state)),
            // The overlay is drawn from flat, opaque shapes; multisampling
            // would only cost memory and bandwidth, and on a transparent
            // surface it can leave partially covered pixels along the edges.
            multisampling: 0,
            depth_buffer: 0,
            stencil_buffer: 0,
            renderer: eframe::Renderer::Glow,
            // Hand control back here when the overlay closes, instead of
            // ending the process, so the tray icon outlives the window.
            run_and_return: true,
            ..Default::default()
        };

        let app = ResonanceApp::new(
            Arc::clone(state),
            Arc::clone(latest_snapshot),
            signal_rx.clone(),
            ui_cmd_tx.clone(),
            waker.clone(),
            exit_flags.clone(),
        );

        eframe::run_native(
            "Resonance",
            options,
            Box::new(move |cc| Ok(Box::new(app.attach(cc)))),
        )?;

        // The context belonged to the window that just went away.
        *lock(waker) = None;

        if !ExitFlags::take(&exit_flags.restart) {
            return Ok(());
        }
    }
}

/// Moves snapshots off the channel and keeps only the newest one.
///
/// Snapshots are produced whenever the audio state changes, which can be far
/// faster than the interface draws — a slider drag alone produces a burst. The
/// channel is therefore drained to its newest entry and the older ones are
/// dropped undrawn.
///
/// Draining happens on its own thread rather than during a draw because for
/// most of the time there is no draw: the overlay is closed and nothing is
/// consuming the channel, which would otherwise grow without bound. A repaint
/// is requested only when an overlay is actually open, which is what keeps the
/// process from waking up for state nobody is looking at.
///
/// The same thread handles device and cycle shortcut presses and follows the
/// switch each one asks for (see `switching`): owning both the snapshots and
/// the pending switch is what keeps a press, a confirmation and a deadline
/// from ever interleaving.
/// Asks the backend to make `id` the default.
fn switch_to(ui_cmd_tx: &Sender<UiCommand>, id: &EndpointId) {
    if ui_cmd_tx
        .send(UiCommand::SwitchEndpoint(id.clone()))
        .is_err()
    {
        tracing::warn!("the backend had already stopped when a shortcut switched");
    }
}

/// Everything the snapshot bridge works with.
struct BridgeContext {
    snapshot_rx: Receiver<Snapshot>,
    press_rx: Receiver<ShortcutAction>,
    shutdown_rx: Receiver<()>,
    latest_snapshot: Arc<Mutex<Option<Snapshot>>>,
    waker: Waker,
    toast: Arc<Toast>,
    ui_cmd_tx: Sender<UiCommand>,
    imported: ImportedContext,
}

/// What the settings an import brings are applied to.
struct ImportedContext {
    shared: Arc<SharedSettings>,
    hotkey: Arc<HotkeyControl>,
    /// Shows or hides the corner widget, through the loop that owns it.
    signal_tx: Sender<UiSignal>,
    waker: Waker,
}

/// Puts the settings an import stored into effect in the interface, from
/// the snapshot bridge rather than from the panel's drawing, so they apply
/// even when the panel closed before the import was answered. The backend
/// has stored them and set the registry for autostart already, so nothing is
/// sent back for them; the widget is shown or hidden by the loop that owns
/// it, which records the same setting again.
fn apply_imported_settings(context: &ImportedContext, settings: &ImportedSettings) {
    let shared = &context.shared;
    shared
        .autostart
        .store(settings.autostart, Ordering::Relaxed);
    if shared.widget_visible.load(Ordering::Relaxed) != settings.widget_visible {
        let signal = if settings.widget_visible {
            UiSignal::ShowWidget
        } else {
            UiSignal::HideWidget
        };
        if context.signal_tx.send(signal).is_ok() {
            wake(&context.waker);
        }
    }
    shared.appearance.set_mode(settings.theme_mode);
    shared.appearance.set_theme(settings.theme_id);
    shared.appearance.set_accent(settings.accent_override);
    shared.set_language(settings.language);
    shared.updates.set_enabled(settings.check_for_updates);
    context.hotkey.replace(ShortcutSet {
        open_panel: settings.hotkey,
        cycle: settings.cycle_hotkey,
        devices: settings.device_hotkeys.clone(),
    });
}

/// Applies an import's settings once per import, as the snapshots announce
/// it; the first snapshot sets where counting starts.
struct ImportedTracker {
    seen: u64,
}

impl ImportedTracker {
    fn snapshot(&mut self, context: &ImportedContext, snapshot: &Snapshot) {
        if snapshot.settings_sequence <= self.seen {
            return;
        }
        self.seen = snapshot.settings_sequence;
        if let Some(settings) = &snapshot.imported_settings {
            apply_imported_settings(context, settings);
        }
    }
}

fn spawn_snapshot_bridge(context: BridgeContext) {
    let BridgeContext {
        snapshot_rx,
        mut press_rx,
        shutdown_rx,
        latest_snapshot,
        waker,
        toast,
        ui_cmd_tx,
        imported,
    } = context;
    let spawned = std::thread::Builder::new()
        .name("resonance-ui-bridge".into())
        .spawn(move || {
            let mut switcher = Switcher::new(latest_snapshot);
            let shared = Arc::clone(&imported.shared);
            let mut settings = ImportedTracker { seen: 0 };
            let mut priority = PriorityTracker::default();
            loop {
                let deadline = match switcher.deadline() {
                    Some(at) => crossbeam_channel::at(at),
                    None => crossbeam_channel::never(),
                };
                // Toasts are worded in the language in effect when they are
                // raised.
                let lang = shared.lang();
                switcher.set_lang(lang);
                let effects = crossbeam_channel::select! {
                    recv(snapshot_rx) -> msg => {
                        let Ok(snapshot) = msg else { break };
                        // Keep only the newest: anything still queued has
                        // already been superseded, so it is dropped without
                        // ever being drawn.
                        let mut newest = snapshot;
                        while let Ok(later) = snapshot_rx.try_recv() {
                            newest = later;
                        }
                        settings.snapshot(&imported, &newest);
                        // A switch a priority rule made is confirmed with
                        // the same toast a shortcut's is, worded for it.
                        let ruled = priority.snapshot(&newest, lang).map(Effect::Toast);
                        let mut effects = switcher.snapshot(newest, Instant::now());
                        effects.extend(ruled);
                        wake(&waker);
                        effects
                    },
                    recv(press_rx) -> msg => match msg {
                        Ok(action) => switcher.press(&action, Instant::now()),
                        Err(_) => {
                            // The shortcuts are gone; stop listening for
                            // them rather than wake on the closed channel.
                            press_rx = crossbeam_channel::never();
                            Vec::new()
                        }
                    },
                    recv(deadline) -> _ => switcher.tick(Instant::now()),
                    // The sending half lives in `run`; it is dropped on
                    // shutdown, and the resulting disconnect is the signal to
                    // stop.
                    recv(shutdown_rx) -> _ => break,
                };

                for effect in effects {
                    match effect {
                        Effect::Switch(id) => switch_to(&ui_cmd_tx, &id),
                        Effect::Toast(content) => toast.show(content),
                    }
                }
            }
        });

    if spawned.is_err() {
        tracing::error!("could not start the snapshot bridge; the overlay will not update");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkey::FakeRegistrar;

    fn combo(key: u32) -> HotkeyConfig {
        HotkeyConfig {
            ctrl: true,
            alt: false,
            shift: true,
            win: false,
            key,
        }
    }

    /// The settings an import brings take effect from the snapshot, panel
    /// open or not, once per import.
    #[test]
    fn imported_settings_are_applied_once_from_the_snapshot() {
        let (signal_tx, signal_rx) = crossbeam_channel::unbounded();
        let context = ImportedContext {
            shared: Arc::new(SharedSettings::new(
                false,
                true,
                Appearance::new(ThemeMode::Dark, ThemeId::Violet, None),
            )),
            hotkey: HotkeyControl::with_registrar(
                ShortcutSet::default(),
                Box::new(FakeRegistrar::default()),
            ),
            signal_tx,
            waker: Arc::new(Mutex::new(None)),
        };
        let settings = ImportedSettings {
            hotkey: combo(0x50),
            cycle_hotkey: Some(combo(0x4E)),
            device_hotkeys: Vec::new(),
            autostart: true,
            widget_visible: false,
            theme_mode: ThemeMode::Light,
            theme_id: ThemeId::Forest,
            accent_override: Some(AccentId::Gold),
            language: Language::Turkish,
            check_for_updates: true,
        };
        let mut snapshot = test_support::empty_snapshot();
        let mut tracker = ImportedTracker { seen: 0 };
        tracker.snapshot(&context, &snapshot);
        assert_eq!(
            context.hotkey.config(),
            HotkeyConfig::default(),
            "nothing yet"
        );

        snapshot.imported_settings = Some(Arc::new(settings));
        snapshot.settings_sequence = 1;
        tracker.snapshot(&context, &snapshot);

        assert_eq!(context.shared.appearance.theme(), ThemeId::Forest);
        assert_eq!(context.shared.appearance.accent(), Some(AccentId::Gold));
        assert_eq!(context.shared.language(), Language::Turkish);
        assert_eq!(context.shared.lang(), Lang::Tr);
        assert!(context.shared.autostart.load(Ordering::Relaxed));
        assert!(context.shared.updates.enabled());
        assert_eq!(context.hotkey.config(), combo(0x50));
        assert_eq!(context.hotkey.shortcuts().cycle, Some(combo(0x4E)));
        assert_eq!(
            signal_rx.try_iter().collect::<Vec<_>>(),
            [UiSignal::HideWidget]
        );

        // The same import is not applied again by a later snapshot.
        context.shared.appearance.set_theme(ThemeId::Ember);
        tracker.snapshot(&context, &snapshot);
        assert_eq!(context.shared.appearance.theme(), ThemeId::Ember);
    }

    /// The language setting is shared by every part of the interface, and
    /// "same as Windows" reads as the system language it was given.
    #[test]
    fn the_language_setting_resolves_against_the_system_language() {
        let appearance = || Appearance::new(ThemeMode::Dark, ThemeId::Violet, None);
        let shared = SharedSettings::new(false, true, appearance());
        assert_eq!(shared.language(), Language::System);
        assert_eq!(shared.lang(), Lang::En, "tests read as English");

        let shared = SharedSettings::new(false, true, appearance())
            .with_language(Language::System, Lang::De);
        assert_eq!(shared.lang(), Lang::De);
        assert!(shared.set_language(Language::Spanish));
        assert!(!shared.set_language(Language::Spanish), "no change");
        assert_eq!(shared.language(), Language::Spanish);
        assert_eq!(shared.lang(), Lang::Es);
        assert!(shared.set_language(Language::System));
        assert_eq!(shared.lang(), Lang::De);
        for language in Language::ALL {
            shared.set_language(language);
            assert_eq!(shared.language(), language);
        }
    }

    /// The interface's code, without its tests. A checkout may use either
    /// line ending, so the markers are matched with LF and with CRLF.
    fn production_code(source: &str) -> &str {
        ["mod tests {", "pub(crate) mod "]
            .iter()
            .flat_map(|module| {
                [
                    format!("\n#[cfg(test)]\n{module}"),
                    format!("\r\n#[cfg(test)]\r\n{module}"),
                ]
            })
            .filter_map(|marker| source.find(&marker))
            .min()
            .map_or(source, |end| &source[..end])
    }

    #[test]
    fn production_code_ends_before_tests_with_either_line_ending() {
        let lf = "fn real() {}\n#[cfg(test)]\nmod tests {\n    \"Test\"\n}\n";
        let crlf = lf.replace('\n', "\r\n");
        assert_eq!(production_code(lf), "fn real() {}");
        assert_eq!(production_code(&crlf), "fn real() {}");
    }

    /// The string literals in `code`, outside comments.
    fn string_literals(code: &str) -> Vec<String> {
        let mut literals = Vec::new();
        for line in code.lines() {
            let line = line.trim_start();
            if line.starts_with("//") {
                continue;
            }
            // A double quote in a character literal opens no string.
            let line = line.replace("'\"'", "'q'");
            let mut chars = line.chars();
            while let Some(c) = chars.next() {
                if c != '"' {
                    continue;
                }
                let mut literal = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => {
                            literal.push(c);
                            literal.extend(chars.next());
                        }
                        '"' => break,
                        c => literal.push(c),
                    }
                }
                literals.push(literal);
            }
        }
        literals
    }

    /// Every word the user reads comes from the catalog in `i18n`. In this
    /// crate the user's words are written in sentence case and its own
    /// (identifiers, log lines, internal errors) are not, so a capitalised
    /// string literal in the interface's code is a word that skipped the
    /// catalog, unless it is one of the few names below that are the same in
    /// every language or never shown.
    #[test]
    fn user_facing_words_live_only_in_the_catalog() {
        const SOURCES: &[(&str, &str)] = &[
            ("app.rs", include_str!("app.rs")),
            ("app_icon.rs", include_str!("app_icon.rs")),
            ("file_dialog.rs", include_str!("file_dialog.rs")),
            ("hotkey.rs", include_str!("hotkey.rs")),
            ("icon.rs", include_str!("icon.rs")),
            ("layered.rs", include_str!("layered.rs")),
            ("lib.rs", include_str!("lib.rs")),
            ("overlay.rs", include_str!("overlay.rs")),
            ("pump.rs", include_str!("pump.rs")),
            ("switching.rs", include_str!("switching.rs")),
            ("theme.rs", include_str!("theme.rs")),
            ("theme_presets.rs", include_str!("theme_presets.rs")),
            ("toast.rs", include_str!("toast.rs")),
            ("transfer.rs", include_str!("transfer.rs")),
            ("tray.rs", include_str!("tray.rs")),
            ("update.rs", include_str!("update.rs")),
            ("widget.rs", include_str!("widget.rs")),
        ];
        const ALLOWED: &[&str] = &[
            // The product's name, the same in every language.
            "Resonance",
            // Where the system font is looked for.
            "WINDIR",
            "Fonts",
            "SegUIVar.ttf",
            // Window classes and a font face: never shown as text.
            "ResonanceCornerWidget",
            "ResonanceToast",
            "ResonanceTrayThemeListener",
            "Segoe UI Variable Text",
            "Segoe UI",
            // Errors that only reach the log.
            "COM could not be initialised: {}",
            // What the update check calls itself and the headers it sends,
            // the same in every language and never shown.
            "Resonance/",
            r"Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28",
            // Where Windows keeps its light/dark preference.
            // (as written in the source, escapes and all)
            r"Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize",
            "AppsUseLightTheme",
            "SystemUsesLightTheme",
            // Packaged application ids in the icon loader's test fixtures.
            "Vendor.MusicApp_abc!App",
            "Vendor.VideoApp_abc!App",
        ];
        let mut found = Vec::new();
        for (file, source) in SOURCES {
            for literal in string_literals(production_code(source)) {
                let mut chars = literal.chars();
                let capitalised = chars.next().is_some_and(|c| c.is_ascii_uppercase())
                    && chars.next().is_some_and(char::is_lowercase);
                if capitalised && !ALLOWED.contains(&literal.as_str()) {
                    found.push(format!("{file}: {literal:?}"));
                }
            }
        }
        assert!(
            found.is_empty(),
            "words for the user belong in i18n.rs:\n{}",
            found.join("\n")
        );
    }

    /// The guard above notices a word that skipped the catalog.
    #[test]
    fn the_catalog_guard_finds_a_stray_word() {
        let source = "fn f() {\n    // \"Commented out\"\n    label(\"Back to apps\", '\"');\n}\n";
        let literals = string_literals(production_code(source));
        assert_eq!(literals, ["Back to apps"]);
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use resonance_core::messages::RoleDefaults;
    use std::sync::Arc;

    /// A snapshot with nothing in it.
    pub(crate) fn empty_snapshot() -> resonance_core::messages::Snapshot {
        resonance_core::messages::Snapshot {
            endpoints: Arc::from(Vec::new()),
            known_endpoints: Arc::from(Vec::new()),
            default_endpoint: None,
            role_defaults: RoleDefaults::default(),
            capture_endpoints: Arc::from(Vec::new()),
            capture_default: None,
            capture_role_defaults: Default::default(),
            role_sequence: 0,
            switch_roles: resonance_core::messages::RoleSet::all(),
            live_sessions: Arc::from(Vec::new()),
            saved: Arc::from(Vec::new()),
            switching_available: false,
            routes: Arc::from(Vec::new()),
            routing_available: false,
            prune_after_days: 90,
            stored_entries: Arc::from(Vec::new()),
            stored_devices: 0,
            imported_settings: None,
            settings_sequence: 0,
            priority: Default::default(),
            revision: 1,
        }
    }

    /// Every role on `default`, the way Windows reports a device that was
    /// made the default for all of them.
    pub(crate) fn all_roles(default: Option<&str>) -> RoleDefaults {
        let id = default.map(Arc::from);
        RoleDefaults {
            console: id.clone(),
            multimedia: id.clone(),
            communications: id,
        }
    }
}
