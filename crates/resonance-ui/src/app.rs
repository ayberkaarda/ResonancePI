//! The overlay window.
//!
//! One of these exists only while the overlay is on screen. It is the root
//! window of the windowing stack, so closing it ends that stack's event loop
//! and hands control back to the waiting loop that started it.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};

use crossbeam_channel::{Receiver, Sender};
use egui::{Color32, ViewportCommand};
use resonance_core::messages::{Snapshot, UiCommand};

use crate::app_icon::IconLoader;
use crate::overlay::{self, OverlayState};
use crate::theme::{self, Palette, Variant};
use crate::{ExitFlags, UiSignal, Waker};

/// Upper bound placed on the font atlas texture's width and height.
///
/// The overlay draws one font family at a handful of sizes, which a row-based
/// glyph packer fits comfortably within this many pixels. Left uncapped, the
/// atlas is sized against the GPU's actual texture limit, which on modern
/// hardware is far larger than this widget will ever need.
const MAX_FONT_ATLAS_SIDE: usize = 2048;

/// Name the interface's one font is registered under.
const FONT_NAME: &str = "interface";

/// The system face the design is drawn in, when Windows ships it (Windows 11).
const SYSTEM_FONT_FILE: &str = "SegUIVar.ttf";

/// Reads Segoe UI Variable from the Windows font folder, if it is there.
///
/// Read from disk rather than embedded: it is a system font, not ours to
/// redistribute, and every machine that has it keeps it in the same place.
fn system_font() -> Option<Vec<u8>> {
    let windows = std::env::var_os("WINDIR")?;
    let path = std::path::Path::new(&windows)
        .join("Fonts")
        .join(SYSTEM_FONT_FILE);
    std::fs::read(path).ok()
}

/// Installs the interface's single font cut: Segoe UI Variable from the system
/// when present, otherwise the embedded Latin face.
///
/// egui's bundled set ships two Latin faces and two emoji faces; this overlay
/// draws a small, fixed set of English strings and paints its icons, so one
/// face is all it needs and all it loads.
pub(crate) fn install_fonts(ctx: &egui::Context) {
    let data = match system_font() {
        Some(bytes) => egui::FontData::from_owned(bytes),
        None => embedded_font(),
    };
    install_font_data(ctx, data);
}

fn embedded_font() -> egui::FontData {
    egui::FontData::from_static(include_bytes!("../assets/Inter-Regular.ttf"))
}

/// Installs the embedded face only, so tests lay text out the same way on
/// every machine whatever fonts it has.
#[cfg(test)]
pub(crate) fn install_embedded_font(ctx: &egui::Context) {
    install_font_data(ctx, embedded_font());
}

fn install_font_data(ctx: &egui::Context, data: egui::FontData) {
    let mut fonts = egui::FontDefinitions::empty();
    fonts.font_data.insert(FONT_NAME.to_owned(), Arc::new(data));

    fonts
        .families
        .insert(egui::FontFamily::Proportional, vec![FONT_NAME.to_owned()]);
    fonts
        .families
        .insert(egui::FontFamily::Monospace, vec![FONT_NAME.to_owned()]);

    ctx.set_fonts(fonts);
}

pub(crate) struct ResonanceApp {
    state: Arc<Mutex<OverlayState>>,
    /// Newest snapshot handed over by the bridge thread, including whatever
    /// arrived while the overlay was closed, so a freshly opened overlay is up
    /// to date immediately. Shared with the corner widget, which reads the
    /// same cell, so the overlay copies from it and never empties it.
    latest_snapshot: Arc<Mutex<Option<Snapshot>>>,
    /// Revision of the snapshot this window last copied.
    applied_revision: Option<u64>,
    /// Shared with the loop that waits while the overlay is closed. Whichever
    /// of the two is listening receives a signal; they are never both
    /// listening at once.
    signal_rx: Receiver<UiSignal>,
    ui_cmd_tx: Sender<UiCommand>,
    waker: Waker,
    exit_flags: ExitFlags,
    /// Application icons for this window's rows. Owned by the window, so the
    /// textures are released with it.
    icons: IconLoader,
    /// The variant and palette the egui style was last built for.
    applied_theme: Option<(Variant, Palette)>,
    /// A close was asked for while a file dialog owned by this window was
    /// open; it happens once the dialog has closed (see `file_dialog`).
    close_waiting: bool,
}

impl ResonanceApp {
    pub(crate) fn new(
        state: Arc<Mutex<OverlayState>>,
        latest_snapshot: Arc<Mutex<Option<Snapshot>>>,
        signal_rx: Receiver<UiSignal>,
        ui_cmd_tx: Sender<UiCommand>,
        waker: Waker,
        exit_flags: ExitFlags,
    ) -> Self {
        let icons = IconLoader::new(waker.clone());
        Self {
            state,
            latest_snapshot,
            signal_rx,
            ui_cmd_tx,
            waker,
            exit_flags,
            icons,
            applied_theme: None,
            applied_revision: None,
            close_waiting: false,
        }
    }

    /// Publishes this window's drawing context so the tray icon, the keyboard
    /// shortcut and the snapshot bridge can ask it to repaint.
    pub(crate) fn attach(self, cc: &eframe::CreationContext<'_>) -> Self {
        install_fonts(&cc.egui_ctx);
        // The file dialogs of the profiles view are owned by this window,
        // which keeps them above the always-on-top panel.
        lock(&self.state).set_owner_window(window_handle(cc));
        // The system's light/dark setting may have changed while the panel
        // was closed; nothing was listening then.
        lock(&self.state).shared().appearance.refresh_system();
        *lock(&self.waker) = Some(cc.egui_ctx.clone());
        self
    }

    /// Rebuilds the egui style when what is drawn has changed: the user
    /// picked another mode, preset or accent, or Windows switched between
    /// light and dark.
    fn apply_theme(&mut self, ctx: &egui::Context) {
        let applied = {
            let state = self.state();
            let appearance = &state.shared().appearance;
            (appearance.variant(), appearance.palette())
        };
        if self.applied_theme != Some(applied) {
            let (variant, palette) = applied;
            theme::apply_style(ctx, &palette, variant);
            self.applied_theme = Some(applied);
        }
    }

    fn state(&self) -> MutexGuard<'_, OverlayState> {
        lock(&self.state)
    }

    /// Closes the window, or, while a file dialog it owns is open, keeps it
    /// until that dialog has closed: the dialog holds the window's handle,
    /// and a handle freed under it could be given to another window. The
    /// dialog's worker asks for a repaint when it finishes, and the close is
    /// tried again then.
    fn close(&mut self, ctx: &egui::Context) {
        if self.state().release_owner_window() {
            self.close_waiting = false;
            ctx.send_viewport_cmd(ViewportCommand::Close);
        } else {
            self.close_waiting = true;
            // Turns down a close Windows asked for this frame.
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        }
    }

    fn quit(&mut self, ctx: &egui::Context) {
        if self.ui_cmd_tx.send(UiCommand::Quit).is_err() {
            tracing::warn!("the backend had already stopped when quit was requested");
        }
        self.exit_flags.quit.store(true, Ordering::Relaxed);
        self.close(ctx);
    }

    fn apply_pending_snapshot(&mut self) {
        let Some(snapshot) = newer_snapshot(&self.latest_snapshot, self.applied_revision) else {
            return;
        };
        self.applied_revision = Some(snapshot.revision);
        self.state().set_snapshot(snapshot);
    }

    fn handle_signals(&mut self, ctx: &egui::Context) {
        while let Ok(signal) = self.signal_rx.try_recv() {
            match signal {
                // The overlay is already open, so toggling means dismiss it.
                UiSignal::ToggleOverlay => self.close(ctx),
                // Already open: bring it forward rather than closing it.
                UiSignal::OpenOverlay => ctx.send_viewport_cmd(ViewportCommand::Focus),
                // The corner widget's window belongs to the loop outside this
                // one, which is blocked for as long as the overlay is up. The
                // setting is recorded now; that loop puts the widget back (or
                // leaves it hidden) according to it when the panel closes.
                UiSignal::ShowWidget => self.state().set_widget_visible(true),
                UiSignal::HideWidget => self.state().set_widget_visible(false),
                UiSignal::SetAutostart(enabled) => self.state().set_autostart(enabled),
                UiSignal::Quit => self.quit(ctx),
            }
        }
    }
}

impl eframe::App for ResonanceApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // The windowing backend reports the GPU's real texture size limit
        // (commonly 16384px on a modern card) on the very first frame, and
        // the font atlas is sized against whatever limit is in effect. This
        // overlay only ever needs one small font at one size, so a limit that
        // large just lets the atlas grow far past what it will ever use. The
        // one-shot input value this overrides is re-applied by egui every
        // frame from the previous frame's state once the backend stops
        // supplying its own, so setting it here is enough to make it stick.
        ctx.input_mut(|i| i.max_texture_side = MAX_FONT_ATLAS_SIDE);

        self.apply_pending_snapshot();
        self.handle_signals(ctx);
        self.apply_theme(ctx);
        self.icons.poll(ctx);
        // The live set only changes with a new snapshot; nothing is copied or
        // rebuilt on the repaints in between.
        let trimmed = self.icons.trimmed_revision();
        let fresh = self.state().live_sessions_since(trimmed);
        if let Some((revision, live)) = fresh {
            self.icons.retain(
                revision,
                live.iter().map(|(pid, instance)| (*pid, instance)),
            );
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        {
            let mut state = lock(&self.state);
            overlay::draw(ui, &mut state, &mut self.icons);
        }

        let (close_requested, restart_requested) = {
            let mut state = self.state();
            (state.take_close_request(), state.take_restart_request())
        };

        if restart_requested {
            // The window has to be rebuilt for the change to reach the surface
            // the system gave us, so ask for a new one on the way out.
            self.exit_flags.restart.store(true, Ordering::Relaxed);
        }

        if close_requested || restart_requested || self.close_waiting {
            self.close(ui.ctx());
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // In opaque mode every pixel of the surface is painted, so the surface
        // is cleared to the same solid colour the panel is filled with, and the
        // two cannot disagree at the edges. Otherwise it is cleared to fully
        // transparent, which is what lets the desktop show through.
        let state = lock(&self.state);
        if state.opaque_mode() {
            state.palette().surface.to_normalized_gamma_f32()
        } else {
            Color32::TRANSPARENT.to_normalized_gamma_f32()
        }
    }
}

impl Drop for ResonanceApp {
    fn drop(&mut self) {
        // The context is about to become invalid; stop handing it out.
        *lock(&self.waker) = None;
        // So is the window that owned the file dialogs.
        self.state().set_owner_window(0);
        // A recorder left listening would keep every shortcut released while
        // the panel is closed.
        self.state().cancel_recording();
    }
}

/// The native handle of the window being created, or zero when the platform
/// does not give one.
fn window_handle(cc: &eframe::CreationContext<'_>) -> isize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match cc.window_handle().map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
        _ => 0,
    }
}

/// A copy of the shared snapshot if it is not the revision already applied.
///
/// The cell is left as it is: the corner widget reads the same one, and
/// emptying it would leave the widget's list blank until the backend happened
/// to publish again. Cloning a snapshot only bumps reference counts.
fn newer_snapshot(cell: &Mutex<Option<Snapshot>>, applied: Option<u64>) -> Option<Snapshot> {
    lock(cell)
        .as_ref()
        .filter(|snapshot| Some(snapshot.revision) != applied)
        .cloned()
}

/// Takes the lock, recovering the value if a previous holder panicked.
///
/// The guarded values are plain presentation state with no invariant that a
/// panic could leave half-applied, so continuing with them is preferable to
/// bringing down the whole interface.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(revision: u64) -> Snapshot {
        Snapshot {
            endpoints: Arc::from(Vec::new()),
            known_endpoints: Arc::from(Vec::new()),
            default_endpoint: None,
            role_defaults: Default::default(),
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
            revision,
        }
    }

    /// The overlay must leave the shared snapshot in place for the widget.
    #[test]
    fn reading_the_snapshot_leaves_it_for_the_widget() {
        let cell = Mutex::new(Some(snapshot(3)));

        let copied = newer_snapshot(&cell, None).expect("a new revision");
        assert_eq!(copied.revision, 3);
        assert!(lock(&cell).is_some(), "the widget's copy is still there");
    }

    #[test]
    fn an_applied_revision_is_not_copied_again() {
        let cell = Mutex::new(Some(snapshot(3)));
        assert!(newer_snapshot(&cell, Some(3)).is_none());

        *lock(&cell) = Some(snapshot(4));
        assert_eq!(newer_snapshot(&cell, Some(3)).map(|s| s.revision), Some(4));

        let empty: Mutex<Option<Snapshot>> = Mutex::new(None);
        assert!(newer_snapshot(&empty, None).is_none());
    }
}
