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
mod widget;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crossbeam_channel::{Receiver, Sender};
use resonance_core::messages::{
    AccentId, DeviceHotkey, EndpointId, HotkeyConfig, ShortcutAction, ShortcutSet, Snapshot,
    ThemeId, ThemeMode, UiCommand,
};

use app::{lock, ResonanceApp};
use hotkey::HotkeyControl;
use overlay::{overlay_viewport, OverlayState};
use switching::{Effect, Switcher};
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
}

impl SharedSettings {
    pub(crate) fn new(autostart: bool, widget_visible: bool, appearance: Appearance) -> Self {
        Self {
            appearance,
            autostart: AtomicBool::new(autostart),
            widget_visible: AtomicBool::new(widget_visible),
        }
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
    let shared = Arc::new(SharedSettings::new(
        initial.autostart,
        initial.widget_visible,
        Appearance::new(
            initial.theme_mode,
            initial.theme_id,
            initial.accent_override,
        ),
    ));

    // The toast that confirms a device shortcut. Its thread starts the first
    // time one is shown.
    let toast = Toast::new(Arc::clone(&shared));

    let (press_tx, press_rx) = crossbeam_channel::unbounded::<ShortcutAction>();
    spawn_snapshot_bridge(BridgeContext {
        snapshot_rx,
        press_rx,
        shutdown_rx: bridge_shutdown_rx,
        latest_snapshot: Arc::clone(&latest_snapshot),
        waker: waker.clone(),
        toast: Arc::clone(&toast),
        ui_cmd_tx: ui_cmd_tx.clone(),
    });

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

    let state = Arc::new(Mutex::new(OverlayState::new(
        ui_cmd_tx.clone(),
        Arc::clone(&hotkey),
        Arc::clone(&shared),
    )));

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
    } = context;
    let spawned = std::thread::Builder::new()
        .name("resonance-ui-bridge".into())
        .spawn(move || {
            let mut switcher = Switcher::new(latest_snapshot);
            loop {
                let deadline = match switcher.deadline() {
                    Some(at) => crossbeam_channel::at(at),
                    None => crossbeam_channel::never(),
                };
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
                        let effects = switcher.snapshot(newest, Instant::now());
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
pub(crate) mod test_support {
    use resonance_core::messages::RoleDefaults;
    use std::sync::Arc;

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
