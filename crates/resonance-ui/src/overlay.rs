//! The overlay window: its session-scoped state and its drawing code.
//!
//! The overlay is a borderless, per-pixel transparent, always-on-top window.
//! It owns no application state of its own beyond presentation preferences —
//! everything it shows comes from the latest `Snapshot`, and every change the
//! user makes leaves as a `UiCommand`.
//!
//! # Shape of the thing
//!
//! One fixed-size pane with four views. The apps view carries a title bar
//! with an Output/Input switch, a row of device tabs for the chosen flow, a
//! line naming the selected device and whether it is the Windows default,
//! one row per application playing on it (or recording from it), and a
//! footer.
//! The settings view replaces it behind a back arrow rather than stacking
//! under the list, and the appearance view (theme presets, accent, light or
//! dark), the shortcuts view (the panel's shortcut, "next device", and one
//! per device), the profiles view (export, import and cleanup of the saved
//! levels), the device priority view (an ordered list of outputs and one
//! of inputs, each switched to automatically) and the language view replace
//! the settings view the same way; an import's preview
//! replaces the profiles view until it is confirmed or cancelled. Every colour comes from
//! the active [`Palette`] and every size from [`metrics`]; layout is done
//! with explicit rectangles so the pane keeps the designed geometry whichever
//! font ends up drawing it. Every word comes from [`i18n`], in the language
//! in effect when the frame is drawn, so a change of language shows on the
//! next frame.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use egui::text::{LayoutJob, TextFormat, TextWrapping};
use egui::{
    pos2, vec2, Color32, CornerRadius, FontId, Galley, Painter, PointerButton, Pos2, Rect,
    Response, Sense, Shape, Stroke, StrokeKind, Ui, UiBuilder, Vec2, ViewportBuilder,
    ViewportCommand, WidgetInfo, WidgetType,
};
use resonance_core::messages::{
    DataFlow, EndpointId, EndpointState, EndpointView, HotkeyConfig, ImportMode, Language,
    PriorityDevice, PriorityStatus, PriorityView, ProcessKey, SavedEntryView, SessionInstanceId,
    SessionState, SessionView, ShortcutAction, Snapshot, ThemeMode, UiCommand,
};

use crate::app_icon::IconLoader;
use crate::file_dialog::{NativeDialogs, OwnerWindow};
use crate::hotkey::{self, AssignError, HotkeyControl, Status};
use crate::i18n::{self, Key, Lang};
use crate::theme::{self, metrics, AccentId, Palette, ThemeId, Variant};
use crate::transfer::{self, Busy, Transfer};
use crate::update::{self, Checker, Failure};
use crate::SharedSettings;

/// Transparent border left around the panel in transparent mode, for its
/// shadow to fall into. Nothing can be drawn outside the window.
pub(crate) const PANEL_MARGIN: f32 = 8.0;

/// Lowest backdrop opacity the user can dial in. Below this the controls
/// become genuinely hard to hit against a busy desktop.
pub(crate) const MIN_OPACITY: f32 = 0.25;

/// Default backdrop opacity for a fresh session.
pub(crate) const DEFAULT_OPACITY: f32 = 0.88;

/// How long the recorder listens before it gives up and takes the shortcuts
/// back.
const RECORDING_TIMEOUT: Duration = Duration::from_secs(10);

/// The window's inner size. In transparent mode it carries a margin around
/// the panel for the shadow; in opaque mode the panel fills it.
pub(crate) fn window_size(opaque: bool) -> Vec2 {
    let panel = vec2(metrics::PANEL_WIDTH, metrics::PANEL_HEIGHT);
    if opaque {
        panel
    } else {
        panel + Vec2::splat(PANEL_MARGIN * 2.0)
    }
}

/// Which view fills the panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Apps,
    Settings,
    /// The theme picker, reached from the settings view.
    Appearance,
    /// Every global shortcut, reached from the settings view.
    Shortcuts,
    /// Export, import and cleanup of the saved levels, reached from the
    /// settings view.
    Profiles,
    /// What an import would do, shown before it is confirmed. Reached from
    /// the profiles view once a file has been read.
    ImportPreview,
    /// The device priority lists, reached from the settings view while
    /// switching is available.
    Priority,
    /// The interface language, reached from the settings view.
    Language,
}

/// A control on a row of the device priority view, which keeps keyboard
/// focus when its row moves, leaves, or a device is added.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PriorityControl {
    Up,
    Down,
    Remove,
    Add,
}

/// A rule's switch and its devices in order: what a `SetDevicePriority`
/// carries.
type PriorityList = (bool, Vec<EndpointId>);

/// The priority lists of one flow sent to the backend and not yet carried
/// by a snapshot. The newest is shown, so an edit right after another
/// builds on it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PrioritySent {
    /// Oldest first; never empty.
    sent: Vec<PriorityList>,
    /// The list as the snapshot had it before the oldest was sent.
    before: PriorityList,
}

impl PrioritySent {
    /// Follows a snapshot showing `now`. Returns whether anything is still
    /// waiting: the backend has not got to the newest list yet. A snapshot
    /// that shows a list sent earlier drops it and those before it; one that
    /// shows something neither sent nor the list before has had the change
    /// made of it something else, and nothing is shown over it.
    fn carried(&mut self, now: &PriorityList) -> bool {
        if self.sent.last() == Some(now) {
            return false;
        }
        if *now == self.before {
            return true;
        }
        match self.sent.iter().position(|list| list == now) {
            Some(at) => {
                self.sent.drain(..=at);
                self.before = now.clone();
                true
            }
            None => false,
        }
    }
}

/// Where a flow's state sits in a pair kept per flow.
fn flow_slot(flow: DataFlow) -> usize {
    match flow {
        DataFlow::Render => 0,
        DataFlow::Capture => 1,
    }
}

/// One line of feedback about the shortcut being recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Notice {
    action: ShortcutAction,
    text: NoticeText,
}

/// What a notice says. Kept as what happened and worded as it is drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
enum NoticeText {
    /// One of the fixed lines:
    /// - [`Key::ShortcutKeyNotSupported`]: the key cannot be stored in a
    ///   shortcut;
    /// - [`Key::ShortcutModifierRequired`]: a bare key, which would be taken
    ///   from every other application on the desktop;
    /// - [`Key::ShortcutInUseByApp`]: the system refused the combination;
    /// - [`Key::ShortcutNothingReceived`]: the recorder heard nothing for
    ///   [`RECORDING_TIMEOUT`], as with a combination another application
    ///   registered, which never reaches this window;
    /// - [`Key::ShortcutUpdateFailed`]: the shortcut thread could not be
    ///   reached.
    Fixed(Key),
    /// The combination already belongs to this other shortcut.
    UsedFor(ShortcutAction),
}

/// A row that can show its rules: a live session, keyed by its own instance
/// so two sessions of one program open their own cards, or a saved level of
/// an application that is not playing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum RulesRow {
    Session(SessionInstanceId),
    Saved {
        endpoint: EndpointId,
        process: ProcessKey,
    },
}

/// Presentation state that survives the overlay window being destroyed and
/// recreated, but not a process restart.
pub(crate) struct OverlayState {
    tx: Sender<UiCommand>,
    /// Every shortcut in effect, shared with the loop that waits while the
    /// overlay is closed. Recording a new combination registers it here, so the
    /// change takes hold immediately rather than on the next start.
    hotkey: Arc<HotkeyControl>,
    /// Settings shared with the tray icon and the corner widget.
    shared: Arc<SharedSettings>,
    snapshot: Option<Snapshot>,
    /// Whether the apps view lists the playback devices or the recording
    /// ones.
    flow: DataFlow,
    /// The playback device whose sessions are listed while the flow is
    /// `Render`.
    selected_endpoint: Option<EndpointId>,
    /// The recording device whose sessions are listed while the flow is
    /// `Capture`.
    selected_input: Option<EndpointId>,
    opacity: f32,
    opaque_mode: bool,
    view: View,
    /// The shortcut the shortcuts view is listening for a combination for.
    recording: Option<ShortcutAction>,
    /// When the recorder started listening, for [`RECORDING_TIMEOUT`].
    recording_since: Option<Instant>,
    /// Feedback about the recording, shown under its row.
    notice: Option<Notice>,
    /// Last known top-left corner of the overlay window.
    position: Option<Pos2>,
    close_requested: bool,
    /// Set when a setting changed that only takes effect on a freshly created
    /// window, asking for the overlay to be rebuilt immediately.
    restart_requested: bool,
    /// Set when Escape leaves the appearance view, so the keyboard lands back
    /// on the settings row that opened it rather than at the top.
    focus_theme_row: bool,
    /// The same, for the shortcuts view and its row.
    focus_shortcuts_row: bool,
    /// The row whose rules are open. One at a time.
    rules_open: Option<RulesRow>,
    /// Whether the open rules show the list of outputs to play on.
    output_list_open: bool,
    /// The same as `focus_theme_row`, for the profiles view and its row.
    focus_profiles_row: bool,
    /// Export and import in progress, and what they last did.
    transfer: Transfer,
    /// The overlay's window, which owns the Save and Open dialogs; zero
    /// while there is none. Shared with the dialog workers, which read it
    /// right before showing a dialog.
    owner_window: OwnerWindow,
    /// A cleanup age waiting for the user to confirm the entries it removes.
    cleanup_confirm: Option<u32>,
    /// The cleanup age last sent, shown until a snapshot carries it.
    prune_days_sent: Option<u32>,
    /// Which list the device priority view shows.
    priority_flow: DataFlow,
    /// The priority list last sent, shown until a snapshot carries it.
    /// Per flow (see [`flow_slot`]).
    priority_sent: [Option<PrioritySent>; 2],
    /// The same as `focus_theme_row`, for the device priority view's row.
    focus_priority_row: bool,
    /// The same, for the language view's row.
    focus_language_row: bool,
    /// The control of a priority row to give keyboard focus to next frame.
    priority_focus: Option<(EndpointId, PriorityControl)>,
    /// Runs the update check when the user asks; none until the interface
    /// hands one over.
    update_checker: Option<Checker>,
    /// Opens a release page in the browser.
    open_page: fn(&str),
}

impl OverlayState {
    pub(crate) fn new(
        tx: Sender<UiCommand>,
        hotkey: Arc<HotkeyControl>,
        shared: Arc<SharedSettings>,
    ) -> Self {
        Self {
            tx,
            hotkey,
            shared,
            snapshot: None,
            flow: DataFlow::Render,
            selected_endpoint: None,
            selected_input: None,
            opacity: DEFAULT_OPACITY,
            opaque_mode: false,
            view: View::Apps,
            recording: None,
            recording_since: None,
            notice: None,
            position: None,
            close_requested: false,
            restart_requested: false,
            focus_theme_row: false,
            focus_shortcuts_row: false,
            rules_open: None,
            output_list_open: false,
            focus_profiles_row: false,
            transfer: Transfer::new(Arc::new(NativeDialogs)),
            owner_window: OwnerWindow::default(),
            cleanup_confirm: None,
            prune_days_sent: None,
            priority_flow: DataFlow::Render,
            priority_sent: [None, None],
            focus_priority_row: false,
            focus_language_row: false,
            priority_focus: None,
            update_checker: None,
            open_page: update::open_release_page,
        }
    }

    /// Takes a new snapshot. A recording for a device that is no longer
    /// listed ends, and the shortcuts are taken back: its row is gone, so
    /// nothing on screen would say the recorder is still listening.
    pub(crate) fn set_snapshot(&mut self, snapshot: Snapshot) {
        let vanished = match &self.recording {
            Some(ShortcutAction::SwitchTo(id)) => !snapshot
                .known_endpoints
                .iter()
                .any(|endpoint| &endpoint.id == id),
            _ => false,
        };
        if self.prune_days_sent == Some(snapshot.prune_after_days) {
            self.prune_days_sent = None;
        }
        for flow in [DataFlow::Render, DataFlow::Capture] {
            let slot = &mut self.priority_sent[flow_slot(flow)];
            let now = list_of(snapshot.priority.view(flow));
            if slot.as_mut().is_some_and(|sent| !sent.carried(&now)) {
                *slot = None;
            }
        }
        self.snapshot = Some(snapshot);
        if vanished {
            self.cancel_recording();
        }
    }

    /// Records the overlay's window, the owner of the file dialogs.
    pub(crate) fn set_owner_window(&mut self, window: isize) {
        self.owner_window.publish(window);
    }

    /// Whether the panel may take `exit` now. Never while a file dialog
    /// its window owns is open; a quit also waits for an export or import
    /// in flight, so the backend is not stopped before it has answered and
    /// a file the user chose is never silently left unwritten.
    pub(crate) fn may_exit(&self, exit: crate::app::Exit) -> bool {
        if self.owner_window.is_pinned() {
            return false;
        }
        exit != crate::app::Exit::Quit || self.transfer.busy.is_none()
    }

    /// Lets the window go before it closes; `false` while a file dialog it
    /// owns is open, and the window must stay until that dialog closes.
    pub(crate) fn release_owner_window(&mut self) -> bool {
        self.owner_window.release()
    }

    /// Hands over what runs the update check when the user asks.
    pub(crate) fn set_update_checker(&mut self, checker: Checker) {
        self.update_checker = Some(checker);
    }

    /// Turns the automatic update check on or off and asks the backend to
    /// keep it.
    fn set_check_for_updates(&self, enabled: bool) {
        if self.shared.updates.set_enabled(enabled) {
            self.send(UiCommand::SetCheckForUpdates(enabled));
        }
    }

    /// Checks for updates now, on the checker's own thread.
    fn check_for_updates_now(&self) {
        if let Some(checker) = &self.update_checker {
            checker.check_now();
        }
    }

    /// Opens a release page in the browser and closes the panel, which
    /// would otherwise stay above it.
    fn open_release_page(&mut self, page: &str) {
        (self.open_page)(page);
        self.close_requested = true;
    }

    /// Names the profile store's own files, which an export never writes
    /// over.
    pub(crate) fn set_protected_files(&mut self, files: Vec<std::path::PathBuf>) {
        self.transfer.set_protected(files);
    }

    /// The cleanup age in effect, as far as this panel knows.
    fn prune_after_days(&self) -> u32 {
        self.prune_days_sent
            .or_else(|| self.snapshot.as_ref().map(|s| s.prune_after_days))
            .unwrap_or(90)
    }

    /// How many saved entries a cleanup at `days` would remove now.
    fn stale_entries(&self, days: u32) -> usize {
        self.snapshot.as_ref().map_or(0, |snapshot| {
            transfer::stale_entries(&snapshot.stored_entries, transfer::unix_now(), days)
        })
    }

    /// Moves to a new cleanup age. One that would remove entries waits for
    /// the user to confirm; one that removes nothing is applied at once.
    fn choose_cleanup_age(&mut self, days: u32) {
        if self.stale_entries(days) > 0 {
            self.cleanup_confirm = Some(days);
        } else {
            self.cleanup_confirm = None;
            self.apply_cleanup_age(days);
        }
    }

    /// Sends a cleanup age; the backend stores it and prunes at once.
    fn apply_cleanup_age(&mut self, days: u32) {
        self.prune_days_sent = Some(days);
        self.send(UiCommand::SetPruneAfterDays(days));
    }

    pub(crate) fn opaque_mode(&self) -> bool {
        self.opaque_mode
    }

    pub(crate) fn shared(&self) -> &Arc<SharedSettings> {
        &self.shared
    }

    /// The language the panel is drawn in now.
    fn lang(&self) -> Lang {
        self.shared.lang()
    }

    /// Changes the interface language everywhere at once and asks the
    /// backend to keep it. Picking the one in effect sends nothing.
    fn set_language(&self, language: Language) {
        if self.shared.set_language(language) {
            self.send(UiCommand::SetLanguage(language));
        }
    }

    pub(crate) fn take_close_request(&mut self) -> bool {
        std::mem::take(&mut self.close_requested)
    }

    pub(crate) fn take_restart_request(&mut self) -> bool {
        std::mem::take(&mut self.restart_requested)
    }

    /// Clamps into the range the slider offers, so a value can never make the
    /// window unusable.
    pub(crate) fn set_opacity(&mut self, opacity: f32) {
        self.opacity = opacity.clamp(MIN_OPACITY, 1.0);
    }

    /// Alpha actually painted behind the controls.
    ///
    /// In opaque mode the backdrop is fully solid: on some GPU drivers a
    /// per-pixel transparent window composites as solid black instead of
    /// blending, and a solid fill keeps the overlay readable regardless.
    pub(crate) fn backdrop_alpha(&self) -> u8 {
        if self.opaque_mode {
            255
        } else {
            (self.opacity.clamp(MIN_OPACITY, 1.0) * 255.0).round() as u8
        }
    }

    /// The latest snapshot's revision and its sessions, by process id and
    /// session instance, for trimming the icon cache. `None` when the
    /// revision is the one already given.
    pub(crate) fn live_sessions_since(
        &self,
        seen: Option<u64>,
    ) -> Option<(u64, Vec<(u32, SessionInstanceId)>)> {
        let snapshot = self.snapshot.as_ref()?;
        if seen == Some(snapshot.revision) {
            return None;
        }
        let live = snapshot
            .live_sessions
            .iter()
            .map(|session| (session.pid, session.instance.clone()))
            .collect();
        Some((snapshot.revision, live))
    }

    pub(crate) fn palette(&self) -> Palette {
        self.shared.appearance.palette()
    }

    fn backdrop_color(&self) -> Color32 {
        self.palette().surface_at(self.backdrop_alpha())
    }

    /// The endpoint whose sessions are listed, resolved against the current
    /// snapshot for the flow on show: an explicit selection while that
    /// endpoint still exists, else the system default, else the first
    /// endpoint.
    fn resolved_selection(&self, snapshot: &Snapshot) -> Option<EndpointId> {
        let devices = snapshot.devices(self.flow);
        let selected = match self.flow {
            DataFlow::Render => &self.selected_endpoint,
            DataFlow::Capture => &self.selected_input,
        };
        if let Some(selected) = selected {
            if devices.iter().any(|e| &e.id == selected) {
                return Some(selected.clone());
            }
        }

        if let Some(default) = snapshot.default_holder(self.flow) {
            if devices.iter().any(|e| &e.id == default) {
                return Some(default.clone());
            }
        }

        devices.first().map(|e| e.id.clone())
    }

    /// Lists `id`'s sessions: a device of the flow on show.
    fn select(&mut self, id: EndpointId) {
        match self.flow {
            DataFlow::Render => self.selected_endpoint = Some(id),
            DataFlow::Capture => self.selected_input = Some(id),
        }
    }

    /// Shows the outputs or the inputs. Each keeps its own selected device;
    /// a rules card open on the other side is closed, since its row is gone.
    fn set_flow(&mut self, flow: DataFlow) {
        if self.flow != flow {
            self.flow = flow;
            self.rules_open = None;
            self.output_list_open = false;
        }
    }

    /// Starts listening for a combination for `action`.
    ///
    /// Every shortcut is released while the recorder listens, so a
    /// combination this application already uses reaches it — and is
    /// reported as taken — instead of firing.
    ///
    /// If the shortcuts cannot be released, nothing is recorded and the row
    /// says so.
    fn start_recording(&mut self, action: ShortcutAction) {
        self.cancel_recording();
        if !self.hotkey.pause() {
            self.notice = Some(Notice {
                action,
                text: NoticeText::Fixed(Key::ShortcutUpdateFailed),
            });
            return;
        }
        self.recording = Some(action);
        self.recording_since = Some(Instant::now());
    }

    /// Stops listening, if the recorder was, and takes the shortcuts back.
    pub(crate) fn cancel_recording(&mut self) {
        self.notice = None;
        self.recording_since = None;
        if self.recording.take().is_some() {
            self.hotkey.resume();
        }
    }

    /// Gives up on a recording that has heard nothing for
    /// [`RECORDING_TIMEOUT`] by `now`: the shortcuts are taken back and the
    /// row says what probably happened. Returns how long is left otherwise.
    fn expire_recording(&mut self, now: Instant) -> Option<Duration> {
        let since = self.recording_since?;
        let elapsed = now.saturating_duration_since(since);
        if elapsed < RECORDING_TIMEOUT {
            return Some(RECORDING_TIMEOUT - elapsed);
        }
        let action = self.recording.clone();
        // Feedback the recorder already gave — a conflict, a bare key — is
        // about what was actually pressed, and outranks a guess.
        let heard = self.notice.take();
        self.cancel_recording();
        if let Some(action) = action {
            let text = match heard {
                Some(notice) if notice.action == action => notice.text,
                _ => NoticeText::Fixed(Key::ShortcutNothingReceived),
            };
            self.notice = Some(Notice { action, text });
        }
        None
    }

    fn is_recording(&self, action: &ShortcutAction) -> bool {
        self.recording.as_ref() == Some(action)
    }

    /// Puts a recorded combination into effect and asks the backend to keep it.
    ///
    /// The command is only sent once the system has accepted the combination,
    /// so a shortcut that does not work is never saved. A refusal — a bare
    /// key, a combination another shortcut has, or one another application
    /// owns — leaves the recorder listening and says why.
    fn store_recorded(&mut self, config: HotkeyConfig) {
        let Some(action) = self.recording.clone() else {
            return;
        };
        let refuse = |state: &mut Self, text: NoticeText| {
            state.notice = Some(Notice {
                action: action.clone(),
                text,
            });
        };

        if !hotkey::has_modifier(config) {
            refuse(self, NoticeText::Fixed(Key::ShortcutModifierRequired));
            return;
        }

        match self.hotkey.assign(&action, Some(config)) {
            Ok(changed) => {
                self.recording = None;
                self.notice = None;
                if changed {
                    self.send(shortcut_command(&action, Some(config)));
                }
            }
            Err(AssignError::Conflict(other)) => refuse(self, NoticeText::UsedFor(other)),
            Err(AssignError::Unavailable) => {
                refuse(self, NoticeText::Fixed(Key::ShortcutInUseByApp));
            }
            Err(AssignError::NoModifier) => {
                refuse(self, NoticeText::Fixed(Key::ShortcutModifierRequired));
            }
            Err(AssignError::Failed) => refuse(self, NoticeText::Fixed(Key::ShortcutUpdateFailed)),
        }
    }

    /// Removes the shortcut for `action` and asks the backend to forget it.
    /// A recording in progress on any row ends first, so the shortcuts are
    /// never taken back while a recorder still listens.
    fn clear_shortcut(&mut self, action: &ShortcutAction) {
        self.cancel_recording();
        if let Ok(true) = self.hotkey.assign(action, None) {
            self.send(shortcut_command(action, None));
        }
    }

    /// The line shown under a shortcut's row, if there is one. While the
    /// recorder listens for that row, its own feedback; otherwise, a
    /// combination the system refused.
    fn notice_for(&self, action: &ShortcutAction) -> Option<String> {
        let lang = self.lang();
        if let Some(notice) = self
            .notice
            .as_ref()
            .filter(|notice| &notice.action == action)
        {
            return Some(match &notice.text {
                NoticeText::Fixed(key) => i18n::tr(lang, *key).to_owned(),
                NoticeText::UsedFor(other) => i18n::fmt(
                    lang,
                    Key::ShortcutAlreadyUsedFor,
                    &[&self.shortcut_name(other)],
                ),
            });
        }
        if self.is_recording(action) {
            return None;
        }
        (self.hotkey.status(action) == Status::Refused)
            .then(|| i18n::tr(lang, Key::ShortcutInUseByApp).to_owned())
    }

    /// What a shortcut is called in a message about it.
    fn shortcut_name(&self, action: &ShortcutAction) -> String {
        let lang = self.lang();
        match action {
            ShortcutAction::OpenPanel => i18n::tr(lang, Key::ShortcutPanelTarget).to_owned(),
            ShortcutAction::CycleDevice => i18n::tr(lang, Key::NextDevice).to_owned(),
            ShortcutAction::SwitchTo(id) => self
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.endpoint_name(id))
                .map_or_else(
                    || i18n::tr(lang, Key::ShortcutOtherDeviceTarget).to_owned(),
                    |name| base_name(&name).to_owned(),
                ),
        }
    }

    /// Records the "start with Windows" choice, made here or from the tray.
    pub(crate) fn set_autostart(&self, enabled: bool) {
        self.shared.autostart.store(enabled, Ordering::Relaxed);
        self.send(UiCommand::SetAutostart(enabled));
    }

    /// Records the corner widget's visibility. The widget itself is off screen
    /// while the panel is open; the loop that closes the panel puts it back
    /// according to this.
    pub(crate) fn set_widget_visible(&self, visible: bool) {
        self.shared.widget_visible.store(visible, Ordering::Relaxed);
        self.send(UiCommand::SetWidgetVisible(visible));
    }

    /// Picking the choice already in effect — the theme setters below too —
    /// sends nothing, so it neither dirties the store nor wakes the widget
    /// and the tray.
    fn set_theme_mode(&self, mode: ThemeMode) {
        if self.shared.appearance.set_mode(mode) {
            self.send(UiCommand::SetThemeMode(mode));
        }
    }

    /// Puts a preset into effect everywhere at once and asks the backend to
    /// keep it.
    fn set_theme(&self, theme: ThemeId) {
        if self.shared.appearance.set_theme(theme) {
            self.send(UiCommand::SetTheme(theme));
        }
    }

    /// Replaces the preset's accent, or with `None` returns to it.
    fn set_accent(&self, accent: Option<AccentId>) {
        if self.shared.appearance.set_accent(accent) {
            self.send(UiCommand::SetAccent(accent));
        }
    }

    /// Opens one row's rules, or closes them if they are the ones open.
    fn toggle_rules(&mut self, row: RulesRow) {
        let open = self.rules_open.as_ref() == Some(&row);
        self.rules_open = (!open).then_some(row);
        self.output_list_open = false;
    }

    fn rules_are_open(&self, row: &RulesRow) -> bool {
        self.rules_open.as_ref() == Some(row)
    }

    /// Closes the rules card if its row is no longer on screen: the session
    /// ended, the saved level went or started playing, or another device's
    /// tab is showing. Otherwise Escape would close a card nobody can see.
    fn prune_rules(&mut self) {
        let Some(row) = &self.rules_open else {
            return;
        };
        let shown = self.snapshot.as_ref().is_some_and(|snapshot| {
            let Some(selected) = self.resolved_selection(snapshot) else {
                return false;
            };
            match row {
                RulesRow::Session(instance) => snapshot.live_sessions.iter().any(|s| {
                    &s.instance == instance && s.endpoint == selected && has_stable_name(&s.process)
                }),
                RulesRow::Saved { endpoint, process } => {
                    *endpoint == selected
                        && is_saved(snapshot, endpoint, process)
                        && !snapshot
                            .live_sessions
                            .iter()
                            .any(|s| &s.endpoint == endpoint && &s.process == process)
                }
            }
        });
        if !shown {
            self.rules_open = None;
            self.output_list_open = false;
        }
    }

    /// `flow`'s priority rule as this panel should show it: the snapshot's,
    /// with a list sent since laid over it.
    fn priority_view(&self, flow: DataFlow) -> Option<PriorityView> {
        let snapshot = self.snapshot.as_ref()?;
        let view = snapshot.priority.view(flow);
        let Some((enabled, sent)) = self.priority_sent[flow_slot(flow)]
            .as_ref()
            .and_then(|sent| sent.sent.last())
        else {
            return Some(view.clone());
        };
        let known: Vec<&PriorityDevice> = view.devices.iter().chain(&view.others).collect();
        let devices: Vec<PriorityDevice> = sent
            .iter()
            .filter_map(|id| known.iter().find(|device| &device.id == id))
            .map(|device| (*device).clone())
            .collect();
        let mut others: Vec<PriorityDevice> = known
            .into_iter()
            .filter(|device| !sent.contains(&device.id))
            .cloned()
            .collect();
        others.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        Some(PriorityView {
            enabled: *enabled,
            devices,
            others,
            status: view.status.clone(),
        })
    }

    /// Sends `flow`'s whole rule, and shows it until a snapshot carries it.
    /// The rule sent is built from the one shown, so it includes every edit
    /// still waiting for the backend.
    fn send_priority(&mut self, flow: DataFlow, enabled: bool, devices: Vec<EndpointId>) {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        let list = (enabled, devices.clone());
        match &mut self.priority_sent[flow_slot(flow)] {
            Some(waiting) => waiting.sent.push(list),
            slot @ None => {
                *slot = Some(PrioritySent {
                    sent: vec![list],
                    before: list_of(snapshot.priority.view(flow)),
                });
            }
        }
        self.send(UiCommand::SetDevicePriority {
            flow,
            enabled,
            devices,
        });
    }

    /// Turns `flow`'s rule on or off.
    fn toggle_priority(&mut self, flow: DataFlow) {
        if let Some(view) = self.priority_view(flow) {
            let (enabled, devices) = list_of(&view);
            self.send_priority(flow, !enabled, devices);
        }
    }

    /// Moves `id` one place up (`-1`) or down (`1`) in `flow`'s list. Focus
    /// stays with the button that moved it, or goes to the other arrow when
    /// the row reaches the end it was moving to.
    fn move_priority(&mut self, flow: DataFlow, id: &EndpointId, step: isize) {
        let Some(view) = self.priority_view(flow) else {
            return;
        };
        let (enabled, mut devices) = list_of(&view);
        let Some(from) = devices.iter().position(|device| device == id) else {
            return;
        };
        let to = from as isize + step;
        if to < 0 || to as usize >= devices.len() {
            return;
        }
        let to = to as usize;
        devices.swap(from, to);
        let control = match (step < 0, to == 0, to + 1 == devices.len()) {
            (true, true, _) => PriorityControl::Down,
            (true, false, _) => PriorityControl::Up,
            (false, _, true) => PriorityControl::Up,
            (false, _, false) => PriorityControl::Down,
        };
        self.priority_focus = Some((id.clone(), control));
        self.send_priority(flow, enabled, devices);
    }

    /// Takes `id` off `flow`'s list. Focus goes to the next row's remove
    /// button, or the one before when it was the last.
    fn remove_priority(&mut self, flow: DataFlow, id: &EndpointId) {
        let Some(view) = self.priority_view(flow) else {
            return;
        };
        let (enabled, mut devices) = list_of(&view);
        let Some(at) = devices.iter().position(|device| device == id) else {
            return;
        };
        devices.remove(at);
        self.priority_focus = devices
            .get(at)
            .or_else(|| at.checked_sub(1).and_then(|before| devices.get(before)))
            .map(|next| (next.clone(), PriorityControl::Remove));
        self.send_priority(flow, enabled, devices);
    }

    /// Puts `id` at the end of `flow`'s list. Focus goes to the next device
    /// that can be added, so several can be added in a row.
    fn add_priority(&mut self, flow: DataFlow, id: &EndpointId) {
        let Some(view) = self.priority_view(flow) else {
            return;
        };
        let (enabled, mut devices) = list_of(&view);
        if devices.contains(id) {
            return;
        }
        let at = view.others.iter().position(|device| &device.id == id);
        let rest: Vec<&PriorityDevice> = view.others.iter().filter(|d| &d.id != id).collect();
        self.priority_focus = at
            .and_then(|at| rest.get(at).or_else(|| rest.last()))
            .map(|next| (next.id.clone(), PriorityControl::Add));
        devices.push(id.clone());
        self.send_priority(flow, enabled, devices);
    }

    fn send(&self, command: UiCommand) {
        if self.tx.send(command).is_err() {
            tracing::warn!("the backend is no longer accepting commands");
        }
    }
}

/// A rule's switch and its devices in order: what a `SetDevicePriority`
/// carries.
fn list_of(view: &PriorityView) -> PriorityList {
    (
        view.enabled,
        view.devices
            .iter()
            .map(|device| device.id.clone())
            .collect(),
    )
}

/// The command that stores `action`'s new combination.
fn shortcut_command(action: &ShortcutAction, combo: Option<HotkeyConfig>) -> UiCommand {
    match (action, combo) {
        (ShortcutAction::OpenPanel, combo) => UiCommand::SetHotkey(combo.unwrap_or_default()),
        (ShortcutAction::CycleDevice, combo) => UiCommand::SetCycleHotkey(combo),
        (ShortcutAction::SwitchTo(id), hotkey) => UiCommand::SetDeviceHotkey {
            endpoint: id.clone(),
            hotkey,
        },
    }
}

// ------------------------------------------------------------ read model

/// Sessions belonging to one endpoint, in snapshot order.
fn sessions_for<'a>(snapshot: &'a Snapshot, endpoint: &EndpointId) -> Vec<&'a SessionView> {
    snapshot
        .live_sessions
        .iter()
        .filter(|s| &s.endpoint == endpoint)
        .collect()
}

/// Whether a process has a saved entry on an endpoint.
fn is_saved(snapshot: &Snapshot, endpoint: &EndpointId, process: &ProcessKey) -> bool {
    snapshot
        .saved
        .iter()
        .any(|e| &e.endpoint == endpoint && &e.process == process)
}

/// Whether a process key names a program rather than standing in for one
/// with its pid: only a named program can be saved.
fn has_stable_name(process: &str) -> bool {
    !process.starts_with("pid:")
}

/// How an application is named in a row: `spotify.exe` becomes `Spotify`,
/// and a pid placeholder becomes `Process 1234`.
fn display_name(lang: Lang, process: &str) -> String {
    if let Some(pid) = process.strip_prefix("pid:") {
        return i18n::fmt(lang, Key::ProcessWithPid, &[pid]);
    }

    let stem = match process.len().checked_sub(4) {
        Some(at) if process.is_char_boundary(at) && process[at..].eq_ignore_ascii_case(".exe") => {
            &process[..at]
        }
        _ => process,
    };

    let mut chars = stem.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => process.to_owned(),
    }
}

/// The first letter of a display name, for the tile shown when there is no
/// icon.
fn initial(name: &str) -> String {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "?".to_owned())
}

/// The part of a device's friendly name before its parenthesised driver or
/// hardware name: `Speakers (Realtek(R) Audio)` becomes `Speakers`.
fn base_name(name: &str) -> &str {
    name.find(" (").map_or(name, |at| &name[..at]).trim()
}

/// The parenthesised tail of a friendly name, without its parentheses.
fn qualifier(name: &str) -> Option<&str> {
    let at = name.find(" (")?;
    let inner = name[at + 2..].trim_end();
    let inner = inner.strip_suffix(')').unwrap_or(inner);
    (!inner.is_empty()).then_some(inner)
}

/// The label a device's tab carries: its base name — `Speakers`, `Headset`.
/// When several devices share a base name, the first one in the list keeps it
/// and each later one is named by its qualifier instead (`THX Spatial`), so
/// no two tabs read the same; the full name is the last resort.
fn tab_label(endpoint: &EndpointView, all: &[EndpointView]) -> String {
    let name = endpoint.friendly_name.as_ref();
    let base = base_name(name);

    let first_with_base = all
        .iter()
        .find(|other| base_name(&other.friendly_name) == base)
        .map(|other| &other.id);
    if first_with_base == Some(&endpoint.id) {
        return base.to_owned();
    }

    let taken = |label: &str| {
        all.iter()
            .any(|other| other.id != endpoint.id && base_name(&other.friendly_name) == label)
    };
    match qualifier(name) {
        Some(q) if !taken(q) => q.to_owned(),
        _ => name.to_owned(),
    }
}

/// Which tabs fit on the row, given each tab's width, the row's width, the gap
/// between tabs and the width of the overflow button. The selected tab is
/// always among them, taking the last visible place if it would not otherwise
/// fit.
fn visible_tabs(
    widths: &[f32],
    selected: Option<usize>,
    available: f32,
    gap: f32,
    overflow_width: f32,
) -> Vec<usize> {
    let fits = |indices: &[usize], overflow: bool| {
        let tabs: f32 = indices.iter().map(|i| widths[*i]).sum::<f32>()
            + gap * indices.len().saturating_sub(1) as f32;
        let extra = if overflow { gap + overflow_width } else { 0.0 };
        tabs + extra <= available
    };

    let all: Vec<usize> = (0..widths.len()).collect();
    if fits(&all, false) {
        return all;
    }

    let mut shown: Vec<usize> = Vec::new();
    for index in 0..widths.len() {
        shown.push(index);
        if !fits(&shown, true) {
            shown.pop();
            break;
        }
    }

    if let Some(selected) = selected {
        if !shown.contains(&selected) {
            shown.push(selected);
            while shown.len() > 1 && !fits(&shown, true) {
                let drop_at = shown.len() - 2;
                shown.remove(drop_at);
            }
        }
    }

    shown
}

/// The footer's left-hand line for the apps view.
fn footer_summary(
    lang: Lang,
    (live, live_saved, saved_total): (usize, usize, usize),
    device: &str,
) -> String {
    if live > 0 {
        let keys = (Key::LiveLevelsSavedOnOne, Key::LiveLevelsSavedOnMany);
        i18n::count_in(lang, keys, live_saved, &[&live.to_string(), device])
    } else if saved_total > 0 {
        let keys = (Key::SavedLevelsOnOne, Key::SavedLevelsOnMany);
        i18n::count_in(lang, keys, saved_total, &[device])
    } else {
        i18n::fmt(lang, Key::NothingSavedOn, &[device])
    }
}

/// The footer's left-hand line for the inputs, which save nothing.
fn recording_summary(lang: Lang, live: usize, device: &str) -> String {
    match live {
        // The empty state already says it.
        0 => String::new(),
        n => {
            let key = if n == 1 {
                Key::AppsOnDeviceOne
            } else {
                Key::AppsOnDeviceMany
            };
            i18n::fmt(lang, key, &[&n.to_string(), device])
        }
    }
}

/// Describes the overlay window. Whether a window has a per-pixel alpha
/// surface is fixed when it is created, which is why switching to opaque mode
/// rebuilds the window.
pub(crate) fn overlay_viewport(state: &OverlayState) -> ViewportBuilder {
    let mut builder = ViewportBuilder::default()
        .with_title("Resonance")
        .with_inner_size(window_size(state.opaque_mode))
        .with_decorations(false)
        .with_resizable(false)
        .with_transparent(!state.opaque_mode)
        .with_taskbar(false)
        .with_always_on_top()
        .with_drag_and_drop(false);

    if let Some(position) = state.position {
        builder = builder.with_position(position);
    }

    builder
}

// ---------------------------------------------------------------- drawing

/// Draws the whole overlay. Called by egui whenever the window repaints.
pub(crate) fn draw(ui: &mut Ui, state: &mut OverlayState, icons: &mut IconLoader) {
    remember_position(ui, state);

    if ui.ctx().input(|i| i.viewport().close_requested()) {
        state.close_requested = true;
    }

    // The file dialogs open in the language the panel is drawn in.
    state.transfer.lang = state.lang();
    state.transfer.poll();
    follow_import(state);
    if state.transfer.busy == Some(Busy::Importing) {
        // The answer comes on a channel nobody wakes the window for.
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }

    handle_escape(ui, state);

    let palette = state.palette();
    let panel = paint_panel(ui, state, &palette);

    match state.view {
        View::Apps => draw_apps_view(ui, state, icons, &palette, panel),
        View::Settings => draw_settings_view(ui, state, &palette, panel),
        View::Appearance => draw_appearance_view(ui, state, &palette, panel),
        View::Shortcuts => draw_shortcuts_view(ui, state, &palette, panel),
        View::Profiles => draw_profiles_view(ui, state, &palette, panel),
        View::ImportPreview => draw_import_view(ui, state, &palette, panel),
        View::Priority => draw_priority_view(ui, state, &palette, panel),
        View::Language => draw_language_view(ui, state, &palette, panel),
    }
}

/// Shows an import's preview once the file has been read, and the profiles
/// view again once it is imported or dropped.
fn follow_import(state: &mut OverlayState) {
    match (state.view, state.transfer.pending.is_some()) {
        (View::Profiles, true) => state.view = View::ImportPreview,
        (View::ImportPreview, false) => state.view = View::Profiles,
        _ => {}
    }
}

/// Escape steps back: out of appearance or shortcuts, out of settings, then
/// closed. While the recorder is listening, Escape belongs to it.
fn handle_escape(ui: &Ui, state: &mut OverlayState) {
    if state.recording.is_some() || !ui.ctx().input(|i| i.key_pressed(egui::Key::Escape)) {
        return;
    }

    state.prune_rules();
    match state.view {
        // A confirmation is the innermost thing open.
        View::Profiles if state.cleanup_confirm.is_some() => state.cleanup_confirm = None,
        View::Profiles => {
            state.view = View::Settings;
            state.focus_profiles_row = true;
        }
        View::ImportPreview => {
            state.transfer.cancel_import();
            follow_import(state);
        }
        View::Appearance => {
            state.view = View::Settings;
            state.focus_theme_row = true;
        }
        View::Shortcuts => {
            state.view = View::Settings;
            state.focus_shortcuts_row = true;
        }
        View::Priority => {
            state.view = View::Settings;
            state.focus_priority_row = true;
        }
        View::Language => {
            state.view = View::Settings;
            state.focus_language_row = true;
        }
        View::Settings => state.view = View::Apps,
        // Escape closes the innermost thing open: the list of outputs, then
        // the row's rules, then the panel.
        View::Apps if state.output_list_open => state.output_list_open = false,
        View::Apps if state.rules_open.is_some() => state.rules_open = None,
        View::Apps => state.close_requested = true,
    }
}

/// Paints the pane everything else is drawn on and returns its rect.
///
/// In opaque mode the pane covers every pixel of the window with square
/// corners and no shadow: both rely on the surface outside them staying
/// transparent, which is exactly what a driver with broken transparency paints
/// black.
fn paint_panel(ui: &Ui, state: &OverlayState, palette: &Palette) -> Rect {
    let full = ui.max_rect();

    if state.opaque_mode {
        ui.painter()
            .rect_filled(full, CornerRadius::ZERO, state.backdrop_color());
        return full;
    }

    let panel = full.shrink(PANEL_MARGIN);
    let radius = CornerRadius::same(metrics::RADIUS_PANEL);
    let shadow = egui::Shadow {
        offset: [0, 2],
        blur: 12,
        spread: 0,
        color: Color32::from_black_alpha(match state.shared.appearance.variant() {
            theme::Variant::Light => 26,
            theme::Variant::Dark => 60,
        }),
    };

    ui.painter().add(shadow.as_shape(panel, radius));
    ui.painter().rect(
        panel,
        radius,
        state.backdrop_color(),
        Stroke::new(1.0, palette.hairline),
        StrokeKind::Inside,
    );

    panel
}

fn remember_position(ui: &Ui, state: &mut OverlayState) {
    if let Some(rect) = ui.ctx().input(|i| i.viewport().outer_rect) {
        state.position = Some(rect.min);
    }
}

// ------------------------------------------------------------ primitives

/// Lays out one line of text, truncated with an ellipsis past `max_width`.
fn line(ui: &Ui, text: &str, size: f32, color: Color32, max_width: f32) -> Arc<Galley> {
    let format = TextFormat::simple(FontId::proportional(size), color);
    let mut job = LayoutJob::single_section(text.to_owned(), format);
    job.wrap = TextWrapping::truncate_at_width(max_width.max(1.0));
    let galley = ui.painter().layout_job(job);
    #[cfg(test)]
    if galley.elided {
        CUT_SHORT.with(|cut| cut.borrow_mut().push(text.to_owned()));
    }
    galley
}

#[cfg(test)]
thread_local! {
    /// Every line [`line`] had to cut short with an ellipsis, for the tests
    /// that check each language's words fit their controls.
    static CUT_SHORT: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Lays out text wrapped within `width` on at most `max_rows` lines, the
/// last cut short with an ellipsis only if even that is not enough.
fn lines(
    ui: &Ui,
    text: &str,
    (size, color): (f32, Color32),
    width: f32,
    max_rows: usize,
) -> Arc<Galley> {
    let format = TextFormat::simple(FontId::proportional(size), color);
    let mut job = LayoutJob::single_section(text.to_owned(), format);
    job.wrap = TextWrapping {
        max_width: width.max(1.0),
        max_rows,
        break_anywhere: false,
        overflow_character: Some('…'),
    };
    let galley = ui.painter().layout_job(job);
    #[cfg(test)]
    if galley.elided {
        CUT_SHORT.with(|cut| cut.borrow_mut().push(text.to_owned()));
    }
    galley
}

/// Lays out wrapped text within `width`.
fn paragraph(ui: &Ui, text: &str, size: f32, color: Color32, width: f32) -> Arc<Galley> {
    let format = TextFormat::simple(FontId::proportional(size), color);
    let mut job = LayoutJob::single_section(text.to_owned(), format);
    job.wrap = TextWrapping::wrap_at_width(width.max(1.0));
    ui.painter().layout_job(job)
}

/// Draws a galley with its left edge at `x`, vertically centred on `center_y`.
fn draw_left(painter: &Painter, galley: Arc<Galley>, x: f32, center_y: f32) -> Rect {
    let rect = Rect::from_min_size(pos2(x, center_y - galley.size().y / 2.0), galley.size());
    painter.galley(rect.min, galley, Color32::PLACEHOLDER);
    rect
}

/// Draws a galley with its right edge at `x`, vertically centred on `center_y`.
fn draw_right(painter: &Painter, galley: Arc<Galley>, x: f32, center_y: f32) -> Rect {
    let size = galley.size();
    let rect = Rect::from_min_size(pos2(x - size.x, center_y - size.y / 2.0), size);
    painter.galley(rect.min, galley, Color32::PLACEHOLDER);
    rect
}

fn draw_centered(painter: &Painter, galley: Arc<Galley>, center: Pos2) -> Rect {
    let rect = Rect::from_center_size(center, galley.size());
    painter.galley(rect.min, galley, Color32::PLACEHOLDER);
    rect
}

fn hline(painter: &Painter, palette: &Palette, left: f32, right: f32, y: f32) {
    painter.hline(left..=right, y, Stroke::new(1.0, palette.hairline));
}

/// Tags a painted control for screen readers.
fn describe(response: &Response, kind: WidgetType, label: &str) {
    let enabled = response.enabled();
    response.widget_info(|| WidgetInfo::labeled(kind, enabled, label));
}

/// The keyboard focus ring around a painted control.
fn focus_ring(ui: &Ui, palette: &Palette, response: &Response, radius: CornerRadius) {
    if response.has_focus() {
        ui.painter().rect_stroke(
            response.rect.expand(1.0),
            radius,
            Stroke::new(1.5, palette.accent),
            StrokeKind::Outside,
        );
    }
}

fn control_radius() -> CornerRadius {
    CornerRadius::same(metrics::RADIUS_CONTROL)
}

fn square(center: Pos2, side: f32) -> Rect {
    Rect::from_center_size(center, Vec2::splat(side))
}

// ---------------------------------------------------------------- glyphs

/// Maps a point in the design's 20-unit icon grid into `rect`.
fn grid(rect: Rect, x: f32, y: f32) -> Pos2 {
    rect.min + vec2(x, y) * (rect.width() / 20.0)
}

fn grid_stroke(rect: Rect, width: f32, color: Color32) -> Stroke {
    Stroke::new(width * rect.width() / 20.0, color)
}

/// Points along a circular arc, angles in radians from the positive x axis.
fn arc(center: Pos2, radius: f32, from: f32, to: f32) -> Vec<Pos2> {
    let steps = 12;
    (0..=steps)
        .map(|i| center + Vec2::angled(from + (to - from) * i as f32 / steps as f32) * radius)
        .collect()
}

/// The two sound waves of the brand mark.
fn paint_waves(painter: &Painter, rect: Rect, stroke: Stroke) {
    let scale = rect.width() / 20.0;
    let quarter = std::f32::consts::FRAC_PI_4;
    painter.add(Shape::line(
        arc(grid(rect, 6.6, 10.0), 4.8 * scale, -quarter, quarter),
        stroke,
    ));
    painter.add(Shape::line(
        arc(grid(rect, 6.9, 10.0), 8.6 * scale, -quarter, quarter),
        stroke,
    ));
}

/// The brand mark: a dot and two sound waves.
fn paint_brand(painter: &Painter, rect: Rect, dot: Color32, waves: Color32, weight: f32) {
    painter.circle_filled(grid(rect, 6.0, 10.0), 2.4 * rect.width() / 20.0, dot);
    paint_waves(painter, rect, grid_stroke(rect, weight, waves));
}

/// The brand mark drawn as an outline, for the empty state.
fn paint_brand_outline(painter: &Painter, rect: Rect, dot: Color32, waves: Color32) {
    painter.circle_stroke(
        grid(rect, 6.0, 10.0),
        2.4 * rect.width() / 20.0,
        grid_stroke(rect, 1.4, dot),
    );
    paint_waves(painter, rect, grid_stroke(rect, 1.4, waves));
}

fn paint_close(painter: &Painter, rect: Rect, color: Color32) {
    let stroke = grid_stroke(rect, 1.5, color);
    painter.line_segment([grid(rect, 5.0, 5.0), grid(rect, 15.0, 15.0)], stroke);
    painter.line_segment([grid(rect, 15.0, 5.0), grid(rect, 5.0, 15.0)], stroke);
}

fn paint_back(painter: &Painter, rect: Rect, color: Color32) {
    painter.add(Shape::line(
        vec![
            grid(rect, 12.5, 4.5),
            grid(rect, 7.0, 10.0),
            grid(rect, 12.5, 15.5),
        ],
        grid_stroke(rect, 1.6, color),
    ));
}

fn paint_forward(painter: &Painter, rect: Rect, color: Color32) {
    painter.add(Shape::line(
        vec![
            grid(rect, 7.5, 4.5),
            grid(rect, 13.0, 10.0),
            grid(rect, 7.5, 15.5),
        ],
        grid_stroke(rect, 1.6, color),
    ));
}

/// A hub and a ring of teeth.
fn paint_gear(painter: &Painter, rect: Rect, color: Color32) {
    let scale = rect.width() / 20.0;
    let center = grid(rect, 10.0, 10.0);
    painter.circle_stroke(center, 2.6 * scale, grid_stroke(rect, 1.5, color));
    let teeth = 8;
    let span = 2.6 / 6.6;
    for i in 0..teeth {
        let middle = i as f32 * std::f32::consts::TAU / teeth as f32;
        painter.add(Shape::line(
            arc(
                center,
                6.6 * scale,
                middle - span / 2.0,
                middle + span / 2.0,
            ),
            grid_stroke(rect, 2.6, color),
        ));
    }
}

fn paint_speaker(painter: &Painter, rect: Rect, color: Color32, muted: bool) {
    let stroke = grid_stroke(rect, 1.5, color);
    painter.add(Shape::closed_line(
        vec![
            grid(rect, 3.0, 8.0),
            grid(rect, 6.0, 8.0),
            grid(rect, 10.0, 4.5),
            grid(rect, 10.0, 15.5),
            grid(rect, 6.0, 12.0),
            grid(rect, 3.0, 12.0),
        ],
        stroke,
    ));

    if muted {
        painter.line_segment([grid(rect, 13.5, 8.0), grid(rect, 17.5, 12.0)], stroke);
        painter.line_segment([grid(rect, 17.5, 8.0), grid(rect, 13.5, 12.0)], stroke);
    } else {
        let scale = rect.width() / 20.0;
        let center = grid(rect, 10.4, 10.0);
        painter.add(Shape::line(arc(center, 3.6 * scale, -0.77, 0.77), stroke));
        painter.add(Shape::line(arc(center, 7.0 * scale, -0.76, 0.76), stroke));
    }
}

/// A microphone on its stand; struck through when muted.
fn paint_mic(painter: &Painter, rect: Rect, color: Color32, muted: bool) {
    let scale = rect.width() / 20.0;
    let stroke = grid_stroke(rect, 1.5, color);
    painter.rect_stroke(
        Rect::from_min_max(grid(rect, 7.5, 2.5), grid(rect, 12.5, 11.5)),
        CornerRadius::same((2.5 * scale).round() as u8),
        stroke,
        StrokeKind::Middle,
    );
    painter.add(Shape::line(
        arc(
            grid(rect, 10.0, 9.0),
            4.8 * scale,
            0.0,
            std::f32::consts::PI,
        ),
        stroke,
    ));
    painter.line_segment([grid(rect, 10.0, 13.8), grid(rect, 10.0, 17.0)], stroke);
    painter.line_segment([grid(rect, 7.0, 17.0), grid(rect, 13.0, 17.0)], stroke);
    if muted {
        painter.line_segment([grid(rect, 3.5, 3.0), grid(rect, 16.5, 17.0)], stroke);
    }
}

fn paint_trash(painter: &Painter, rect: Rect, color: Color32) {
    let stroke = grid_stroke(rect, 1.5, color);
    painter.line_segment([grid(rect, 4.5, 6.0), grid(rect, 15.5, 6.0)], stroke);
    painter.add(Shape::line(
        vec![
            grid(rect, 8.0, 6.0),
            grid(rect, 8.0, 4.2),
            grid(rect, 12.0, 4.2),
            grid(rect, 12.0, 6.0),
        ],
        stroke,
    ));
    painter.add(Shape::line(
        vec![
            grid(rect, 6.2, 6.0),
            grid(rect, 7.0, 16.0),
            grid(rect, 13.0, 16.0),
            grid(rect, 13.8, 6.0),
        ],
        stroke,
    ));
}

/// Two rails with a knob each: an application's rules.
fn paint_rules(painter: &Painter, rect: Rect, color: Color32) {
    let stroke = grid_stroke(rect, 1.5, color);
    let scale = rect.width() / 20.0;
    for (y, knob) in [(6.5, 12.5), (13.5, 7.5)] {
        painter.line_segment([grid(rect, 3.0, y), grid(rect, knob - 2.3, y)], stroke);
        painter.line_segment([grid(rect, knob + 2.3, y), grid(rect, 17.0, y)], stroke);
        painter.circle_stroke(grid(rect, knob, y), 2.3 * scale, stroke);
    }
}

/// A padlock: a level that is held.
fn paint_lock(painter: &Painter, rect: Rect, color: Color32) {
    let scale = rect.width() / 20.0;
    let stroke = grid_stroke(rect, 1.7, color);
    painter.add(Shape::line(
        arc(
            grid(rect, 10.0, 8.5),
            4.0 * scale,
            std::f32::consts::PI,
            std::f32::consts::TAU,
        ),
        stroke,
    ));
    painter.line_segment([grid(rect, 6.0, 8.5), grid(rect, 6.0, 9.5)], stroke);
    painter.line_segment([grid(rect, 14.0, 8.5), grid(rect, 14.0, 9.5)], stroke);
    painter.rect_filled(
        Rect::from_min_max(grid(rect, 4.0, 9.5), grid(rect, 16.0, 18.0)),
        CornerRadius::same((2.0 * scale).round() as u8),
        color,
    );
}

/// A chevron pointing down, for a control that opens a list.
fn paint_chevron_down(painter: &Painter, rect: Rect, color: Color32) {
    painter.add(Shape::line(
        vec![
            grid(rect, 5.0, 7.5),
            grid(rect, 10.0, 12.5),
            grid(rect, 15.0, 7.5),
        ],
        grid_stroke(rect, 1.6, color),
    ));
}

/// A chevron pointing up: a row that moves up a list.
fn paint_chevron_up(painter: &Painter, rect: Rect, color: Color32) {
    painter.add(Shape::line(
        vec![
            grid(rect, 5.0, 12.5),
            grid(rect, 10.0, 7.5),
            grid(rect, 15.0, 12.5),
        ],
        grid_stroke(rect, 1.6, color),
    ));
}

/// A tick, for the chosen entry of a list.
fn paint_check(painter: &Painter, rect: Rect, color: Color32) {
    painter.add(Shape::line(
        vec![
            grid(rect, 4.0, 10.5),
            grid(rect, 8.0, 14.5),
            grid(rect, 16.0, 6.0),
        ],
        grid_stroke(rect, 1.8, color),
    ));
}

/// A ringed mark: an "i" for information, or an "!" for a problem.
fn paint_ringed_mark(painter: &Painter, rect: Rect, color: Color32, alert: bool) {
    let scale = rect.width() / 20.0;
    painter.circle_stroke(
        grid(rect, 10.0, 10.0),
        7.2 * scale,
        grid_stroke(rect, 1.5, color),
    );
    let (stem, dot) = if alert {
        ((6.0, 11.0), 13.8)
    } else {
        ((9.0, 14.0), 6.4)
    };
    painter.line_segment(
        [grid(rect, 10.0, stem.0), grid(rect, 10.0, stem.1)],
        grid_stroke(rect, 1.5, color),
    );
    painter.circle_filled(grid(rect, 10.0, dot), 0.95 * scale, color);
}

// -------------------------------------------------------------- controls

/// A square, frameless button that paints its own icon. A face appears only
/// under the pointer.
fn icon_button(
    ui: &mut Ui,
    palette: &Palette,
    rect: Rect,
    id: impl std::hash::Hash + std::fmt::Debug,
    label: &str,
    paint: impl FnOnce(&Painter, Rect, Color32),
) -> Response {
    let response = ui.interact(rect, ui.id().with(id), Sense::click());
    describe(&response, WidgetType::Button, label);

    let fill = if response.is_pointer_button_down_on() {
        palette.fill_pressed
    } else if response.hovered() {
        palette.fill_hover
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, control_radius(), fill);

    let color = if response.hovered() {
        palette.ink_primary
    } else {
        palette.ink_secondary
    };
    paint(ui.painter(), square(rect.center(), 14.0), color);
    focus_ring(ui, palette, &response, control_radius());

    response.on_hover_text(label)
}

/// A text button on a quiet face, 26 tall, laid out leftwards from `right`.
/// `name` is what a screen reader announces, when the visible label alone
/// would not say which row the button belongs to.
fn text_button(
    ui: &mut Ui,
    palette: &Palette,
    (right, center_y): (f32, f32),
    id: impl std::hash::Hash + std::fmt::Debug,
    label: &str,
    name: &str,
) -> Response {
    let galley = line(ui, label, metrics::TYPE_LABEL, palette.ink_primary, 200.0);
    let size = vec2(galley.size().x + 20.0, 26.0);
    let rect = Rect::from_min_size(pos2(right - size.x, center_y - size.y / 2.0), size);
    let response = ui.interact(rect, ui.id().with(id), Sense::click());
    describe(&response, WidgetType::Button, name);

    let fill = if response.is_pointer_button_down_on() || response.hovered() {
        palette.fill_pressed
    } else {
        palette.fill_hover
    };
    ui.painter().rect_filled(rect, control_radius(), fill);
    draw_centered(ui.painter(), galley, rect.center());
    focus_ring(ui, palette, &response, control_radius());
    response
}

/// A pill-shaped on/off switch.
fn switch(
    ui: &mut Ui,
    palette: &Palette,
    rect: Rect,
    id: impl std::hash::Hash + std::fmt::Debug,
    label: &str,
    on: bool,
) -> Response {
    let response = ui.interact(rect, ui.id().with(id), Sense::click());
    response.widget_info(|| WidgetInfo::selected(WidgetType::Checkbox, true, on, label));

    let how_on = ui.ctx().animate_bool_responsive(response.id, on);
    let off = if response.hovered() {
        palette.ink_disabled
    } else {
        palette.track
    };
    let track = off.lerp_to_gamma(palette.accent, how_on);
    let radius = CornerRadius::same((rect.height() / 2.0) as u8);
    ui.painter().rect_filled(rect, radius, track);

    let knob = (rect.height() - 4.0) / 2.0;
    let travel = (rect.left() + 2.0 + knob)..=(rect.right() - 2.0 - knob);
    let center = pos2(egui::lerp(travel, how_on), rect.center().y);
    let face = theme::KNOB.lerp_to_gamma(palette.on_accent, how_on);
    ui.painter().circle_filled(center, knob, face);
    focus_ring(ui, palette, &response, radius);

    response
}

/// What a slider shows and how it may be changed.
struct SliderSpec<'a> {
    label: &'a str,
    value: f32,
    range: std::ops::RangeInclusive<f32>,
    fill: Color32,
    enabled: bool,
}

/// A rail with a round knob. Returns the new value while the user is changing
/// it, by pointer or by the arrow keys once it has focus.
fn slider(
    ui: &mut Ui,
    palette: &Palette,
    rect: Rect,
    id: impl std::hash::Hash + std::fmt::Debug,
    spec: SliderSpec<'_>,
) -> Option<f32> {
    let SliderSpec {
        label,
        value,
        range,
        fill,
        enabled,
    } = spec;
    let sense = if enabled {
        Sense::click_and_drag()
    } else {
        Sense::hover()
    };
    let response = ui.interact(rect, ui.id().with(id), sense);
    response.widget_info(|| WidgetInfo::slider(enabled, f64::from(value), label));

    let (min, max) = (*range.start(), *range.end());
    let knob = metrics::SLIDER_KNOB / 2.0;
    let left = rect.left() + knob;
    let span = (rect.right() - knob - left).max(1.0);

    let mut changed = None;
    if enabled {
        if let Some(pointer) = response.interact_pointer_pos() {
            if response.dragged() || response.clicked() || response.is_pointer_button_down_on() {
                let t = ((pointer.x - left) / span).clamp(0.0, 1.0);
                changed = Some(min + t * (max - min));
            }
        }

        if response.has_focus() {
            // Left and Right belong to the slider while it has focus; Up,
            // Down and Tab keep moving focus between controls, so a key meant
            // to leave the slider never changes another application's level.
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    response.id,
                    egui::EventFilter {
                        horizontal_arrows: true,
                        ..Default::default()
                    },
                );
            });
            let step = ui.ctx().input(|i| {
                let size = if i.modifiers.shift { 0.1 } else { 0.01 };
                let up = i.key_pressed(egui::Key::ArrowRight);
                let down = i.key_pressed(egui::Key::ArrowLeft);
                (f32::from(u8::from(up)) - f32::from(u8::from(down))) * size
            });
            if step != 0.0 {
                changed = Some((value + step * (max - min)).clamp(min, max));
            }
        }
    }

    let shown = changed.unwrap_or(value).clamp(min, max);
    let t = if max > min {
        (shown - min) / (max - min)
    } else {
        0.0
    };
    let x = left + t * span;
    let y = rect.center().y;
    let half = metrics::SLIDER_TRACK / 2.0;
    let track = Rect::from_min_max(pos2(rect.left(), y - half), pos2(rect.right(), y + half));
    let radius = CornerRadius::same(2);
    ui.painter().rect_filled(track, radius, palette.track);
    ui.painter().rect_filled(
        Rect::from_min_max(track.min, pos2(x.max(track.left() + 4.0), track.max.y)),
        radius,
        if enabled { fill } else { palette.ink_disabled },
    );

    let knob_center = pos2(x, y);
    ui.painter().circle_filled(
        knob_center + vec2(0.0, 1.0),
        knob + 0.5,
        Color32::from_black_alpha(36),
    );
    let ring = if response.has_focus() {
        Stroke::new(2.0, palette.accent)
    } else if response.hovered() || response.dragged() {
        Stroke::new(1.0, Color32::from_black_alpha(70))
    } else {
        Stroke::new(1.0, Color32::from_black_alpha(46))
    };
    ui.painter().circle(knob_center, knob, theme::KNOB, ring);

    changed.filter(|new| (new - value).abs() > f32::EPSILON)
}

// ----------------------------------------------------------- title bars

/// The drag handle across the top of the panel. Registered first, so the
/// buttons added over it afterwards keep priority for their own clicks.
fn title_drag_area(ui: &mut Ui, rect: Rect) {
    let response = ui.interact(rect, ui.id().with("title-bar"), Sense::click_and_drag());
    if response.drag_started_by(PointerButton::Primary) {
        ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
    }
}

/// The square slot for a title-bar button, `index` places in from the right.
fn title_button_rect(bar: Rect, index: usize) -> Rect {
    let size = metrics::ICON_BUTTON;
    let right = bar.right() - 6.0 - index as f32 * (size + 2.0);
    Rect::from_min_size(
        pos2(right - size, bar.center().y - size / 2.0),
        Vec2::splat(size),
    )
}

fn close_button(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, bar: Rect) {
    let rect = title_button_rect(bar, 0);
    let label = i18n::tr(state.lang(), Key::Close);
    if icon_button(ui, palette, rect, "close", label, paint_close).clicked() {
        state.close_requested = true;
    }
}

fn draw_apps_title(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, bar: Rect) {
    title_drag_area(ui, bar);
    let lang = state.lang();

    let mark = Rect::from_min_size(
        pos2(bar.left() + 14.0, bar.center().y - 8.0),
        Vec2::splat(16.0),
    );
    paint_brand(ui.painter(), mark, palette.accent, palette.ink_primary, 1.6);
    let title = line(
        ui,
        "Resonance",
        metrics::TYPE_BODY,
        palette.ink_primary,
        200.0,
    );
    draw_left(ui.painter(), title, mark.right() + 8.0, bar.center().y);

    close_button(ui, state, palette, bar);
    let gear = title_button_rect(bar, 1);
    // A newer release is hinted at on the way into the settings, which say
    // more.
    let update = matches!(state.shared.updates.status(), update::Status::Available(_));
    let settings = i18n::tr(
        lang,
        if update {
            Key::SettingsUpdateAvailable
        } else {
            Key::SettingsTitle
        },
    );
    if icon_button(ui, palette, gear, "settings", settings, paint_gear).clicked() {
        state.view = View::Settings;
    }
    if update {
        let dot = gear.center() + vec2(5.5, -5.5);
        ui.painter()
            .circle_filled(dot, 3.5, state.palette().surface);
        ui.painter().circle_filled(dot, 2.5, palette.accent);
    }

    // Which devices the view lists: the outputs or the inputs.
    let flows = [
        (
            i18n::tr(lang, Key::FlowOutput),
            state.flow == DataFlow::Render,
        ),
        (
            i18n::tr(lang, Key::FlowInput),
            state.flow == DataFlow::Capture,
        ),
    ];
    let picked = segmented(
        ui,
        palette,
        gear.left() - 6.0,
        bar.center().y,
        "flow",
        &flows,
        true,
    );
    match picked {
        Some(0) => state.set_flow(DataFlow::Render),
        Some(_) => state.set_flow(DataFlow::Capture),
        None => {}
    }
}

/// A title bar with a back arrow: the settings view's, which returns to the
/// apps, and the appearance view's, which returns to the settings.
fn draw_back_title(
    ui: &mut Ui,
    state: &mut OverlayState,
    palette: &Palette,
    bar: Rect,
    title: &str,
    back_to: View,
) {
    let right = title_button_rect(bar, 0).left() - 6.0;
    draw_back_title_until(ui, state, palette, (bar, right), title, back_to);
}

/// The same, with the title cut short at `right`, for a bar that carries a
/// control of its own between the title and the close button.
fn draw_back_title_until(
    ui: &mut Ui,
    state: &mut OverlayState,
    palette: &Palette,
    (bar, right): (Rect, f32),
    title: &str,
    back_to: View,
) {
    title_drag_area(ui, bar);
    let lang = state.lang();

    let back = Rect::from_min_size(
        pos2(
            bar.left() + 6.0,
            bar.center().y - metrics::ICON_BUTTON / 2.0,
        ),
        Vec2::splat(metrics::ICON_BUTTON),
    );
    let label = i18n::tr(
        lang,
        match back_to {
            View::Apps => Key::BackToApps,
            View::Profiles => Key::BackToProfiles,
            _ => Key::BackToSettings,
        },
    );
    if icon_button(ui, palette, back, "back", label, paint_back).clicked() {
        state.cancel_recording();
        match state.view {
            View::Shortcuts => state.focus_shortcuts_row = true,
            View::Priority => state.focus_priority_row = true,
            View::Language => state.focus_language_row = true,
            View::Profiles => {
                state.focus_profiles_row = true;
                state.cleanup_confirm = None;
            }
            View::ImportPreview => state.transfer.cancel_import(),
            _ => {}
        }
        state.view = back_to;
    }
    let left = back.right() + 6.0;
    let title = line(
        ui,
        title,
        metrics::TYPE_BODY,
        palette.ink_primary,
        right - 8.0 - left,
    );
    draw_left(ui.painter(), title, left, bar.center().y);

    close_button(ui, state, palette, bar);
}

// ------------------------------------------------------------- apps view

fn draw_apps_view(
    ui: &mut Ui,
    state: &mut OverlayState,
    icons: &mut IconLoader,
    palette: &Palette,
    panel: Rect,
) {
    let bar = Rect::from_min_size(panel.min, vec2(panel.width(), metrics::TITLE_BAR));
    draw_apps_title(ui, state, palette, bar);
    let lang = state.lang();

    let footer = Rect::from_min_max(
        pos2(panel.left(), panel.bottom() - metrics::FOOTER),
        panel.max,
    );
    let hotkey_text = if state.hotkey.is_registered() {
        hotkey::describe(lang, state.hotkey.config())
    } else {
        String::new()
    };

    let Some(snapshot) = state.snapshot.clone() else {
        draw_message(
            ui,
            palette,
            panel,
            bar.bottom(),
            i18n::tr(lang, Key::Starting),
            i18n::tr(lang, Key::WaitingForAudioCore),
        );
        return;
    };

    let flow = state.flow;
    let devices = snapshot.devices(flow);
    if devices.is_empty() {
        let (title, body) = match flow {
            DataFlow::Render => (Key::NoPlaybackDevices, Key::ConnectPlaybackDevice),
            DataFlow::Capture => (Key::NoRecordingDevices, Key::ConnectRecordingDevice),
        };
        let (title, body) = (i18n::tr(lang, title), i18n::tr(lang, body));
        draw_message(ui, palette, panel, bar.bottom(), title, body);
        return;
    }

    let mut y = bar.bottom();
    if !snapshot.switching_available {
        y = draw_profile_only_strip(ui, lang, palette, panel, y);
    }

    let Some(selected) = state.resolved_selection(&snapshot) else {
        return;
    };
    let Some(endpoint) = devices.iter().find(|e| e.id == selected).cloned() else {
        return;
    };
    let label = tab_label(&endpoint, devices);

    draw_device_tabs(ui, state, palette, &snapshot, &selected, panel, y);
    y += metrics::DEVICE_TAB;
    state.prune_rules();

    let device_line = Rect::from_min_size(
        pos2(panel.left(), y),
        vec2(panel.width(), metrics::DEVICE_LINE),
    );
    draw_device_line(ui, state, palette, &snapshot, &endpoint, device_line);

    let sessions = sessions_for(&snapshot, &selected);
    let mut list_top = device_line.bottom();
    // Said where there are levels to move; an idle microphone has none.
    if flow == DataFlow::Capture && !sessions.is_empty() {
        list_top = draw_note_strip(
            ui,
            palette,
            panel,
            list_top,
            i18n::tr(lang, Key::MicNoteHeading),
            i18n::tr(lang, Key::MicNote),
        ) - 4.0;
    }
    let list = Rect::from_min_max(
        pos2(panel.left() + 8.0, list_top),
        pos2(panel.right() - 8.0, footer.top()),
    );
    let saved_here: Vec<&SavedEntryView> = snapshot
        .saved
        .iter()
        .filter(|entry| entry.endpoint == selected)
        .collect();

    if sessions.is_empty() {
        draw_empty_state(ui, state, palette, &snapshot, list, (&label, &saved_here));
    } else {
        let offline = offline_saved(&snapshot, &selected, &sessions);
        let rows = SessionRows {
            snapshot: &snapshot,
            endpoint: &selected,
            sessions: &sessions,
            offline: &offline,
        };
        draw_session_list(ui, state, icons, palette, &rows, list);
    }

    let live_saved = sessions
        .iter()
        .filter(|s| is_saved(&snapshot, &selected, &s.process))
        .count();
    let summary = match flow {
        DataFlow::Render => {
            footer_summary(lang, (sessions.len(), live_saved, saved_here.len()), &label)
        }
        DataFlow::Capture => recording_summary(lang, sessions.len(), &label),
    };
    draw_footer(ui, palette, footer, &summary, &hotkey_text, true);
}

/// A centred heading and caption in place of the content.
fn draw_message(ui: &Ui, palette: &Palette, panel: Rect, top: f32, title: &str, body: &str) {
    let center_x = panel.center().x;
    let title = line(
        ui,
        title,
        metrics::TYPE_TITLE,
        palette.ink_primary,
        panel.width() - 36.0,
    );
    let rect = draw_centered(ui.painter(), title, pos2(center_x, top + 60.0));
    let body = paragraph(
        ui,
        body,
        metrics::TYPE_LABEL,
        palette.ink_secondary,
        panel.width() - 48.0,
    );
    let size = body.size();
    ui.painter().galley(
        pos2(center_x - size.x / 2.0, rect.bottom() + 6.0),
        body,
        Color32::PLACEHOLDER,
    );
}

/// The neutral note shown in profile-only mode. Returns the y below it.
fn draw_profile_only_strip(ui: &Ui, lang: Lang, palette: &Palette, panel: Rect, top: f32) -> f32 {
    draw_note_strip(
        ui,
        palette,
        panel,
        top,
        i18n::tr(lang, Key::ProfileOnlyMode),
        i18n::tr(lang, Key::ProfileOnlyDeviceHelp),
    )
}

/// A quiet card with a mark, a heading and a caption, across the panel.
/// Returns the y below it.
fn draw_note_strip(
    ui: &Ui,
    palette: &Palette,
    panel: Rect,
    top: f32,
    heading: &str,
    caption: &str,
) -> f32 {
    let left = panel.left() + 10.0;
    let right = panel.right() - 10.0;
    let text_left = left + 10.0 + 16.0 + 10.0;
    let caption = paragraph(
        ui,
        caption,
        metrics::TYPE_CAPTION,
        palette.ink_secondary,
        right - 10.0 - text_left,
    );
    let heading = line(
        ui,
        heading,
        metrics::TYPE_LABEL,
        palette.ink_primary,
        right - text_left,
    );

    let heading_height = heading.size().y;
    let height = 8.0 + heading_height + 2.0 + caption.size().y + 8.0;
    let rect = Rect::from_min_max(pos2(left, top), pos2(right, top + height));
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(metrics::RADIUS_CARD),
        palette.fill_hover,
        Stroke::new(1.0, palette.hairline),
        StrokeKind::Inside,
    );
    paint_ringed_mark(
        painter,
        Rect::from_min_size(pos2(left + 10.0, top + 9.0), Vec2::splat(16.0)),
        palette.ink_secondary,
        false,
    );
    painter.galley(pos2(text_left, top + 8.0), heading, Color32::PLACEHOLDER);
    painter.galley(
        pos2(text_left, top + 8.0 + heading_height + 2.0),
        caption,
        Color32::PLACEHOLDER,
    );

    rect.bottom() + 10.0
}

/// One tab per device; the Windows default carries the brand mark in the
/// accent. Devices that do not fit go behind a "+N" menu.
fn draw_device_tabs(
    ui: &mut Ui,
    state: &mut OverlayState,
    palette: &Palette,
    snapshot: &Snapshot,
    selected: &EndpointId,
    panel: Rect,
    top: f32,
) {
    const GAP: f32 = 4.0;
    const MARK: f32 = 12.0;
    const MAX_LABEL: f32 = 130.0;

    let left = panel.left() + 10.0;
    let available = panel.width() - 20.0;
    let flow = state.flow;
    let lang = state.lang();
    let devices = snapshot.devices(flow);
    // The device holding the roles a switch changes, so the mark and the
    // device line always name the same device.
    let is_default = |endpoint: &EndpointView| snapshot.default_holder(flow) == Some(&endpoint.id);

    let labels: Vec<String> = devices.iter().map(|e| tab_label(e, devices)).collect();
    let widths: Vec<f32> = devices
        .iter()
        .zip(&labels)
        .map(|(endpoint, label)| {
            let text = line(
                ui,
                label,
                metrics::TYPE_LABEL,
                palette.ink_primary,
                MAX_LABEL,
            );
            let mark = if is_default(endpoint) {
                MARK + 6.0
            } else {
                0.0
            };
            20.0 + mark + text.size().x
        })
        .collect();
    let overflow_width = |count: usize| {
        let text = line(
            ui,
            &format!("+{count}"),
            metrics::TYPE_LABEL,
            palette.ink_secondary,
            60.0,
        );
        text.size().x + 16.0
    };
    let selected_index = devices.iter().position(|e| &e.id == selected);
    let shown = visible_tabs(&widths, selected_index, available, GAP, overflow_width(9));

    let mut x = left;
    for &index in &shown {
        let endpoint = &devices[index];
        let is_selected = &endpoint.id == selected;
        let rect = Rect::from_min_size(pos2(x, top), vec2(widths[index], metrics::DEVICE_TAB));
        x = rect.right() + GAP;

        let response = ui.interact(
            rect,
            ui.id().with(("tab", endpoint.id.as_ref())),
            Sense::click(),
        );
        response.widget_info(|| {
            WidgetInfo::selected(
                WidgetType::SelectableLabel,
                true,
                is_selected,
                &labels[index],
            )
        });

        if is_selected {
            ui.painter().rect(
                rect,
                control_radius(),
                palette.surface_raised,
                Stroke::new(1.0, palette.hairline),
                StrokeKind::Inside,
            );
        } else if response.hovered() {
            ui.painter()
                .rect_filled(rect, control_radius(), palette.fill_hover);
        }

        let ink = if endpoint.state != EndpointState::Active {
            palette.ink_disabled
        } else if is_selected || response.hovered() {
            palette.ink_primary
        } else {
            palette.ink_secondary
        };

        let mut text_left = rect.left() + 10.0;
        if is_default(endpoint) {
            let mark = Rect::from_min_size(
                pos2(text_left, rect.center().y - MARK / 2.0),
                Vec2::splat(MARK),
            );
            paint_brand(ui.painter(), mark, palette.accent, palette.accent, 1.8);
            text_left = mark.right() + 6.0;
        }
        let text = line(ui, &labels[index], metrics::TYPE_LABEL, ink, MAX_LABEL);
        draw_left(ui.painter(), text, text_left, rect.center().y);
        focus_ring(ui, palette, &response, control_radius());

        let hint = if is_default(endpoint) {
            i18n::fmt(lang, Key::DeviceDefaultName, &[&endpoint.friendly_name])
        } else {
            endpoint.friendly_name.to_string()
        };
        if response.on_hover_text(hint).clicked() {
            state.select(endpoint.id.clone());
        }
    }

    let hidden: Vec<usize> = (0..devices.len()).filter(|i| !shown.contains(i)).collect();
    if hidden.is_empty() {
        return;
    }

    let rect = Rect::from_min_size(
        pos2(x, top),
        vec2(overflow_width(hidden.len()), metrics::DEVICE_TAB),
    );
    let response = ui.interact(rect, ui.id().with("more-devices"), Sense::click());
    describe(
        &response,
        WidgetType::Button,
        i18n::tr(lang, Key::MoreDevices),
    );
    if response.hovered() {
        ui.painter()
            .rect_filled(rect, control_radius(), palette.fill_hover);
    }
    let more = line(
        ui,
        &format!("+{}", hidden.len()),
        metrics::TYPE_LABEL,
        palette.ink_secondary,
        60.0,
    );
    draw_centered(ui.painter(), more, rect.center());

    egui::Popup::menu(&response).width(220.0).show(|ui| {
        // The panel is a fixed size; a long list scrolls inside it.
        egui::ScrollArea::vertical()
            .max_height(220.0)
            .show(ui, |ui| {
                for index in hidden {
                    let endpoint = &devices[index];
                    let text = if is_default(endpoint) {
                        i18n::fmt(lang, Key::DeviceDefaultName, &[&endpoint.friendly_name])
                    } else {
                        endpoint.friendly_name.to_string()
                    };
                    let button =
                        egui::Button::new(egui::RichText::new(text).size(metrics::TYPE_LABEL))
                            .frame(false);
                    if ui.add(button).clicked() {
                        state.select(endpoint.id.clone());
                    }
                }
            });
    });
}

/// The selected device's full name, and either its default status or the
/// action that makes it the default.
fn draw_device_line(
    ui: &mut Ui,
    state: &mut OverlayState,
    palette: &Palette,
    snapshot: &Snapshot,
    endpoint: &EndpointView,
    rect: Rect,
) {
    let flow = state.flow;
    let lang = state.lang();
    // With switching, a device is "the default" only once it holds every
    // role a switch changes: one that is the multimedia default while calls
    // go elsewhere still offers the switch that moves them. Without it,
    // Windows' own default is all there is to say.
    let is_default = if snapshot.switching_available {
        snapshot.holds_roles(flow, &endpoint.id)
    } else {
        snapshot.default_holder(flow) == Some(&endpoint.id)
    };
    let y = rect.center().y;

    let mut right = rect.right() - 14.0;
    if is_default {
        let status = match (snapshot.switching_available, flow) {
            (false, _) => Key::WindowsDefault,
            (true, DataFlow::Render) => Key::DefaultOutput,
            (true, DataFlow::Capture) => Key::DefaultInput,
        };
        let text = line(
            ui,
            i18n::tr(lang, status),
            metrics::TYPE_CAPTION,
            palette.ink_secondary,
            160.0,
        );
        right = draw_right(ui.painter(), text, right, y).left() - 8.0;
    } else if endpoint.state != EndpointState::Active {
        let text = line(
            ui,
            endpoint_state_text(lang, endpoint.state),
            metrics::TYPE_CAPTION,
            palette.ink_disabled,
            120.0,
        );
        right = draw_right(ui.painter(), text, right, y).left() - 8.0;
    } else if snapshot.switching_available && endpoint.is_active_for(flow) {
        let make_default = i18n::tr(lang, Key::MakeDefault);
        let text = line(ui, make_default, metrics::TYPE_LABEL, palette.accent, 160.0);
        let size = vec2(text.size().x + 16.0, 24.0);
        let button = Rect::from_min_size(pos2(rect.right() - 8.0 - size.x, y - size.y / 2.0), size);
        let response = ui.interact(button, ui.id().with("make-default"), Sense::click());
        describe(&response, WidgetType::Button, make_default);
        let fill = if response.hovered() || response.is_pointer_button_down_on() {
            theme::with_alpha(
                palette.accent,
                f32::from(palette.accent_tint.a()) / 255.0 * 1.6,
            )
        } else {
            palette.accent_tint
        };
        ui.painter().rect_filled(button, control_radius(), fill);
        draw_centered(ui.painter(), text, button.center());
        focus_ring(ui, palette, &response, control_radius());
        let hint = match flow {
            DataFlow::Render => Key::MakeDefaultOutputHint,
            DataFlow::Capture => Key::MakeDefaultInputHint,
        };
        if response.on_hover_text(i18n::tr(lang, hint)).clicked() {
            state.send(UiCommand::SwitchEndpoint(endpoint.id.clone()));
        }
        right = button.left() - 8.0;
    }

    let name_left = rect.left() + 14.0;
    let name = line(
        ui,
        &endpoint.friendly_name,
        metrics::TYPE_CAPTION,
        palette.ink_secondary,
        right - name_left,
    );
    draw_left(ui.painter(), name, name_left, y);
}

fn endpoint_state_text(lang: Lang, state: EndpointState) -> &'static str {
    i18n::tr(
        lang,
        match state {
            EndpointState::Active => Key::DeviceActive,
            EndpointState::Disabled => Key::DeviceDisabled,
            EndpointState::NotPresent => Key::DeviceNotPresent,
            EndpointState::Unplugged => Key::DeviceUnplugged,
        },
    )
}

/// The sessions to list and what they are read against.
struct SessionRows<'a> {
    snapshot: &'a Snapshot,
    endpoint: &'a EndpointId,
    sessions: &'a [&'a SessionView],
    /// Saved levels on this device for applications not playing now.
    offline: &'a [&'a SavedEntryView],
}

/// Saved levels on `endpoint` for applications with no live session there,
/// so they can still be read and forgotten while other applications play.
fn offline_saved<'a>(
    snapshot: &'a Snapshot,
    endpoint: &EndpointId,
    sessions: &[&SessionView],
) -> Vec<&'a SavedEntryView> {
    snapshot
        .saved
        .iter()
        .filter(|entry| &entry.endpoint == endpoint)
        .filter(|entry| !sessions.iter().any(|s| s.process == entry.process))
        .collect()
}

fn draw_session_list(
    ui: &mut Ui,
    state: &mut OverlayState,
    icons: &mut IconLoader,
    palette: &Palette,
    rows: &SessionRows<'_>,
    list: Rect,
) {
    ui.scope_builder(UiBuilder::new().max_rect(list), |ui| {
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .max_height(list.height())
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                for session in rows.sessions {
                    let saved = is_saved(rows.snapshot, rows.endpoint, &session.process);
                    let row = RowContext {
                        snapshot: rows.snapshot,
                        endpoint: rows.endpoint,
                        flow: state.flow,
                    };
                    draw_session_row(ui, state, icons, palette, &row, session, saved);
                }

                if !rows.offline.is_empty() {
                    ui.add_space(6.0);
                    let (rect, _) =
                        ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
                    let heading = match state.flow {
                        DataFlow::Render => Key::SavedNotPlaying,
                        DataFlow::Capture => Key::SavedNotRecording,
                    };
                    let heading = line(
                        ui,
                        i18n::tr(state.lang(), heading),
                        metrics::TYPE_CAPTION,
                        palette.ink_secondary,
                        rect.width() - 20.0,
                    );
                    draw_left(ui.painter(), heading, rect.left() + 14.0, rect.center().y);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for entry in rows.offline {
                        draw_saved_row(ui, state, palette, rows.snapshot, entry);
                    }
                }
            });
    });
}

/// What the small mark after an application's name says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SavedMark {
    Saved,
    Unsaved,
    NoStableName,
}

fn saved_mark(process: &str, saved: bool) -> SavedMark {
    if !has_stable_name(process) {
        SavedMark::NoStableName
    } else if saved {
        SavedMark::Saved
    } else {
        SavedMark::Unsaved
    }
}

fn paint_saved_mark(painter: &Painter, palette: &Palette, center: Pos2, mark: SavedMark) {
    match mark {
        SavedMark::Saved => {
            painter.circle_filled(center, 3.5, palette.accent);
        }
        SavedMark::Unsaved => {
            painter.circle_stroke(center, 2.75, Stroke::new(1.5, palette.ink_secondary));
        }
        SavedMark::NoStableName => {
            painter.rect_filled(
                Rect::from_center_size(center, vec2(7.0, 1.5)),
                CornerRadius::same(1),
                palette.ink_disabled,
            );
        }
    }
}

/// An application's icon, or its initial on a tile.
fn paint_app_icon(
    ui: &Ui,
    palette: &Palette,
    rect: Rect,
    texture: Option<egui::TextureId>,
    name: &str,
) {
    if let Some(texture) = texture {
        let uv = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
        ui.painter().image(texture, rect, uv, Color32::WHITE);
        return;
    }

    ui.painter().rect(
        rect,
        CornerRadius::same(metrics::RADIUS_TILE),
        palette.surface_raised,
        Stroke::new(1.0, palette.hairline),
        StrokeKind::Inside,
    );
    let letter = line(
        ui,
        &initial(name),
        (rect.height() * 0.55).round(),
        palette.ink_secondary,
        rect.width(),
    );
    draw_centered(ui.painter(), letter, rect.center());
}

/// What a session row is read against.
struct RowContext<'a> {
    snapshot: &'a Snapshot,
    endpoint: &'a EndpointId,
    /// Whether the row plays or records: a recording row has no output to
    /// choose.
    flow: DataFlow,
}

/// One application: icon, name, saved mark, lock and output, level, forget,
/// rules and mute on the first line; the level slider on the second; and,
/// while they are open, its rules on a card below.
fn draw_session_row(
    ui: &mut Ui,
    state: &mut OverlayState,
    icons: &mut IconLoader,
    palette: &Palette,
    row: &RowContext<'_>,
    session: &SessionView,
    saved: bool,
) {
    let endpoint = row.endpoint;
    let mark = saved_mark(&session.process, saved);
    // A recording row saves nothing (its level is the microphone's own), so
    // it carries no saved mark and no rules.
    let recording = row.flow == DataFlow::Capture;
    // Only a named program gets rules: a pid is not an identity.
    let has_rules = mark != SavedMark::NoStableName && !recording;
    let row_key = RulesRow::Session(session.instance.clone());
    let rules_open = has_rules && state.rules_are_open(&row_key);
    let card_height = if rules_open {
        rules_card_height(row.snapshot, state.output_list_open, row.flow) + RULES_CARD_GAP
    } else {
        0.0
    };

    let (full, _) = ui.allocate_exact_size(
        vec2(ui.available_width(), metrics::APP_ROW + card_height),
        Sense::hover(),
    );
    if !ui.is_rect_visible(full) {
        return;
    }
    let rect = Rect::from_min_size(full.min, vec2(full.width(), metrics::APP_ROW));

    let hovered = ui.rect_contains_pointer(full);
    if hovered || rules_open {
        ui.painter().rect_filled(
            full,
            CornerRadius::same(metrics::RADIUS_CARD),
            palette.fill_hover,
        );
    }

    let id = ("session", session.instance.as_ref());
    let lang = state.lang();
    let name = display_name(lang, &session.process);
    let locked = has_rules && row.snapshot.is_locked(endpoint, &session.process);
    // Where the application plays is said on its playback rows only.
    let route = (row.flow == DataFlow::Render)
        .then(|| row.snapshot.route_for(&session.process))
        .flatten()
        .and_then(|target| row.snapshot.endpoints.iter().find(|e| &e.id == target))
        .map(|target| tab_label(target, &row.snapshot.endpoints));
    let line_y = rect.top() + 8.0 + 12.0;

    // Icon.
    let icon_rect = Rect::from_min_size(
        pos2(rect.left() + 10.0, line_y - metrics::APP_ICON / 2.0),
        Vec2::splat(metrics::APP_ICON),
    );
    let texture = icons.icon(
        session.pid,
        &session.instance,
        ui.ctx().pixels_per_point(),
        metrics::APP_ICON,
    );
    paint_app_icon(ui, palette, icon_rect, texture, &name);

    // Right-hand controls, from the edge inwards.
    let button = |right: f32| {
        Rect::from_min_size(
            pos2(
                right - metrics::ROW_BUTTON,
                line_y - metrics::ROW_BUTTON / 2.0,
            ),
            Vec2::splat(metrics::ROW_BUTTON),
        )
    };
    let mute_rect = button(rect.right() - 6.0);
    let mut right = mute_rect.left() - metrics::SPACE_ICON_GAP;
    if mute_button(
        ui,
        (lang, palette),
        mute_rect,
        (id, "mute"),
        session.muted,
        row.flow,
    )
    .clicked()
    {
        state.send(UiCommand::SetSessionMute {
            endpoint: endpoint.clone(),
            process: session.process.clone(),
            muted: !session.muted,
        });
    }

    if has_rules {
        let rules_rect = button(right);
        right = rules_rect.left() - metrics::SPACE_ICON_GAP;
        let label = i18n::fmt(lang, Key::RulesForApp, &[&name]);
        let rules = rules_button(
            ui,
            (lang, palette),
            rules_rect,
            (id, "rules"),
            &label,
            rules_open,
        );
        if rules.clicked() {
            state.toggle_rules(row_key.clone());
        }
    }

    if mark == SavedMark::Saved {
        // Registered on every saved row, so the keyboard can reach it; shown
        // under the pointer, as the design asks, or while it has focus. It is
        // only ever under the pointer when the row is too, so it is never an
        // invisible target.
        let forget_rect = button(right);
        let response = forget_interact(ui, lang, forget_rect, (id, "forget"));
        if hovered || response.has_focus() {
            right = forget_rect.left() - metrics::SPACE_ICON_GAP;
            paint_forget(ui, palette, &response, true);
        }
        if response
            .on_hover_text(i18n::tr(lang, Key::ForgetSavedLevelHint))
            .clicked()
        {
            state.send(UiCommand::ForgetProfileEntry {
                endpoint: endpoint.clone(),
                process: session.process.clone(),
            });
        }
    }

    // Readout.
    let readout = level_readout(ui, (lang, palette), session.volume, session.muted);
    let readout_rect = draw_right(ui.painter(), readout, right - 4.0, line_y);

    // Name and its mark.
    let name_left = icon_rect.right() + 8.0;
    let name_ink = if mark == SavedMark::NoStableName || session.state != SessionState::Active {
        palette.ink_secondary
    } else {
        palette.ink_primary
    };
    // The output caption takes what the name leaves, but never squeezes the
    // name below a readable width.
    let route_text = route
        .as_ref()
        .map(|label| i18n::fmt(lang, Key::RoutedToDevice, &[label]));
    let route_galley = route_text.as_ref().map(|text| {
        line(
            ui,
            text,
            metrics::TYPE_CAPTION,
            palette.ink_secondary,
            ROUTE_CAPTION_MAX,
        )
    });
    let reserve = 8.0
        + 7.0
        + if locked { LOCK_GLYPH + 6.0 } else { 0.0 }
        + route_galley
            .as_ref()
            .map_or(0.0, |galley| galley.size().x + 8.0);
    let name_max = (readout_rect.left() - 8.0 - reserve - name_left).max(NAME_MIN_WIDTH);
    let text = line(ui, &name, metrics::TYPE_BODY, name_ink, name_max);
    let name_rect = draw_left(ui.painter(), text, name_left, line_y);
    let mark_center = pos2(name_rect.right() + 8.0 + 3.5, line_y);
    let mut after = name_rect.right();
    if !recording {
        paint_saved_mark(ui.painter(), palette, mark_center, mark);
        after = mark_center.x + 3.5;
    }
    if locked {
        let glyph = square(pos2(after + 6.0 + LOCK_GLYPH / 2.0, line_y), LOCK_GLYPH);
        paint_lock(ui.painter(), glyph, palette.ink_secondary);
        ui.interact(glyph, ui.id().with((id, "locked")), Sense::hover())
            .on_hover_text(i18n::tr(lang, Key::LockedLevelHint));
        after = glyph.right();
    }
    if let Some(text) = &route_text {
        let room = readout_rect.left() - 8.0 - (after + 8.0);
        if room >= 24.0 {
            let galley = line(ui, text, metrics::TYPE_CAPTION, palette.ink_secondary, room);
            let caption = draw_left(ui.painter(), galley, after + 8.0, line_y + 0.5);
            ui.interact(caption, ui.id().with((id, "route")), Sense::hover())
                .on_hover_text(i18n::tr(lang, Key::RoutedToDeviceHint));
        }
    }

    if !recording {
        let mark_text = i18n::tr(
            lang,
            match mark {
                SavedMark::Saved => Key::SavedForDevice,
                SavedMark::Unsaved => Key::PlayingNotSavedYet,
                SavedMark::NoStableName => Key::NoStableAppName,
            },
        );
        ui.interact(
            square(mark_center, 12.0),
            ui.id().with((id, "mark")),
            Sense::hover(),
        )
        .on_hover_text(mark_text);
    }
    if session.state != SessionState::Active {
        let idle = match row.flow {
            DataFlow::Render => Key::SessionNotPlaying,
            DataFlow::Capture => Key::SessionNotRecording,
        };
        ui.interact(name_rect, ui.id().with((id, "name")), Sense::hover())
            .on_hover_text(i18n::tr(lang, idle));
    }

    // Slider.
    let slider_top = line_y + 12.0 + 6.0;
    let slider_rect = Rect::from_min_max(
        pos2(name_left, slider_top),
        pos2(rect.right() - 12.0, slider_top + metrics::SLIDER_KNOB),
    );
    let fill = if session.muted {
        palette.ink_disabled
    } else {
        palette.accent
    };
    let label = i18n::fmt(
        lang,
        if recording {
            Key::AppMicLevel
        } else {
            Key::AppVolume
        },
        &[&name],
    );
    let spec = SliderSpec {
        label: &label,
        value: session.volume,
        range: 0.0..=1.0,
        fill,
        enabled: true,
    };
    if let Some(volume) = slider(ui, palette, slider_rect, (id, "volume"), spec) {
        state.send(UiCommand::SetSessionVolume {
            endpoint: endpoint.clone(),
            process: session.process.clone(),
            volume,
        });
    }

    if rules_open {
        let card = Rect::from_min_max(
            pos2(name_left - 8.0, rect.bottom()),
            pos2(rect.right() - 8.0, full.bottom() - RULES_CARD_GAP),
        );
        let rules = RulesCard {
            snapshot: row.snapshot,
            endpoint,
            process: &session.process,
            locked,
            flow: row.flow,
            salt: ui.id().with(("rules", &row_key)),
        };
        draw_rules_card(ui, state, palette, &rules, card);
    }
}

/// Space between the open rules card and the bottom of its row.
const RULES_CARD_GAP: f32 = 8.0;
/// Height of one line of the rules card.
const RULES_LINE: f32 = 34.0;
/// Height of one entry in the list of outputs.
const OUTPUT_ENTRY: f32 = 28.0;
/// Height of the line explaining that outputs cannot be chosen.
const RULES_NOTE: f32 = 22.0;
/// Side of the lock glyph after an application's name.
const LOCK_GLYPH: f32 = 11.0;
/// Widest the "on <device>" caption after a name may get.
const ROUTE_CAPTION_MAX: f32 = 96.0;
/// Narrowest a name is squeezed to make room for its marks.
const NAME_MIN_WIDTH: f32 = 48.0;

/// The outputs an application can be sent to: the present playback devices,
/// in tab order, by their tab labels.
fn output_choices(snapshot: &Snapshot) -> Vec<(EndpointId, String)> {
    snapshot
        .endpoints
        .iter()
        .filter(|endpoint| endpoint.can_play())
        .map(|endpoint| {
            (
                endpoint.id.clone(),
                tab_label(endpoint, &snapshot.endpoints),
            )
        })
        .collect()
}

/// Height of the open rules card: the lock line and the output line, the
/// note when outputs cannot be chosen, or the list when it is open. A
/// recording row's card has the lock line alone.
fn rules_card_height(snapshot: &Snapshot, list_open: bool, flow: DataFlow) -> f32 {
    if flow == DataFlow::Capture {
        return RULES_LINE;
    }
    let lines = 2.0 * RULES_LINE + 1.0;
    let extra = if !snapshot.routing_available {
        RULES_NOTE + 4.0
    } else if list_open {
        1.0 + 4.0 + OUTPUT_ENTRY * (1 + output_choices(snapshot).len()) as f32 + 4.0
    } else {
        0.0
    };
    lines + extra
}

/// What the rules card is about.
struct RulesCard<'a> {
    snapshot: &'a Snapshot,
    endpoint: &'a EndpointId,
    process: &'a ProcessKey,
    locked: bool,
    /// A recording row's card holds the lock only: an application's output
    /// is chosen on its playback rows.
    flow: DataFlow,
    /// Unique to the row, so two cards never share a control's id.
    salt: egui::Id,
}

/// The rules of one application on one device: "Lock volume", and on a
/// playback row "Play on" with the device it plays on, opening a list of the
/// present outputs.
fn draw_rules_card(
    ui: &mut Ui,
    state: &mut OverlayState,
    palette: &Palette,
    rules: &RulesCard<'_>,
    card: Rect,
) {
    let painter = ui.painter();
    painter.rect(
        card,
        CornerRadius::same(metrics::RADIUS_CARD),
        palette.surface_raised,
        Stroke::new(1.0, palette.hairline),
        StrokeKind::Inside,
    );
    let left = card.left() + metrics::SPACE_CARD_PAD;
    let right = card.right() - 10.0;
    let id = rules.salt;
    let lang = state.lang();

    // Lock volume.
    let lock_y = card.top() + RULES_LINE / 2.0;
    let lock_volume = i18n::tr(lang, Key::LockVolume);
    let label = line(
        ui,
        lock_volume,
        metrics::TYPE_LABEL,
        palette.ink_primary,
        right - left - metrics::SWITCH_WIDTH - 8.0,
    );
    draw_left(ui.painter(), label, left, lock_y);
    let switch_rect = Rect::from_min_size(
        pos2(
            right - metrics::SWITCH_WIDTH,
            lock_y - metrics::SWITCH_HEIGHT / 2.0,
        ),
        vec2(metrics::SWITCH_WIDTH, metrics::SWITCH_HEIGHT),
    );
    if switch(
        ui,
        palette,
        switch_rect,
        (id, "lock"),
        lock_volume,
        rules.locked,
    )
    .on_hover_text(i18n::tr(lang, Key::LockVolumeHint))
    .clicked()
    {
        state.send(UiCommand::SetVolumeLock {
            endpoint: rules.endpoint.clone(),
            process: rules.process.clone(),
            locked: !rules.locked,
        });
    }
    if rules.flow == DataFlow::Capture {
        return;
    }
    let rule_y = card.top() + RULES_LINE + 0.5;
    hline(ui.painter(), palette, left, card.right() - 10.0, rule_y);

    // Play on.
    let available = rules.snapshot.routing_available;
    let play_y = card.top() + RULES_LINE + 1.0 + RULES_LINE / 2.0;
    let current = rules.snapshot.route_for(rules.process).cloned();
    let choices = output_choices(rules.snapshot);
    // A preferred device that is unplugged keeps its name here, so the
    // choice does not read as "Default" while it waits for the device.
    let default = i18n::tr(lang, Key::Default);
    let current_label = current.as_ref().map_or_else(
        || default.to_owned(),
        |id| {
            choices
                .iter()
                .find(|(choice, _)| choice == id)
                .map(|(_, label)| label.clone())
                .or_else(|| {
                    rules
                        .snapshot
                        .endpoint_name(id)
                        .map(|name| base_name(&name).to_owned())
                })
                .unwrap_or_else(|| default.to_owned())
        },
    );
    // While routing is unavailable the choice is not "Default": Windows may
    // still hold an output chosen earlier, and this application cannot tell.
    let shown = if available {
        current_label.as_str()
    } else {
        i18n::tr(lang, Key::RoutingUnknown)
    };
    let label_ink = if available {
        palette.ink_primary
    } else {
        palette.ink_secondary
    };
    let play_on = i18n::tr(lang, Key::PlayOn);
    let label = line(ui, play_on, metrics::TYPE_LABEL, label_ink, 80.0);
    let label_rect = draw_left(ui.painter(), label, left, play_y);
    let picker = DropdownSpec {
        text: shown,
        name: play_on,
        enabled: available,
        open: state.output_list_open,
        max_width: right - label_rect.right() - 12.0,
    };
    let response = dropdown(ui, palette, (right, play_y), (id, "play-on"), picker);
    if !available {
        let unavailable = i18n::tr(lang, Key::RoutingUnavailable);
        response.on_hover_text(unavailable);
        let note = line(
            ui,
            unavailable,
            metrics::TYPE_CAPTION,
            palette.ink_secondary,
            right - left,
        );
        let note_y = card.top() + 2.0 * RULES_LINE + 1.0 + RULES_NOTE / 2.0;
        draw_left(ui.painter(), note, left, note_y);
        return;
    }
    if response.clicked() {
        state.output_list_open = !state.output_list_open;
    }
    if !state.output_list_open {
        return;
    }

    // The outputs: following the default first, then every present device.
    let list_top = card.top() + 2.0 * RULES_LINE + 1.0;
    hline(
        ui.painter(),
        palette,
        left,
        card.right() - 10.0,
        list_top + 0.5,
    );
    let entries = std::iter::once((None, default.to_owned()))
        .chain(choices.into_iter().map(|(id, label)| (Some(id), label)));
    for (index, (target, label)) in entries.enumerate() {
        let top = list_top + 1.0 + 4.0 + index as f32 * OUTPUT_ENTRY;
        let entry = Rect::from_min_max(
            pos2(card.left() + 4.0, top),
            pos2(card.right() - 4.0, top + OUTPUT_ENTRY),
        );
        let chosen = target == current;
        if output_entry(ui, palette, entry, (id, "output", index), &label, chosen).clicked() {
            state.output_list_open = false;
            if !chosen {
                state.send(UiCommand::SetPreferredEndpoint {
                    process: rules.process.clone(),
                    endpoint: target,
                });
            }
        }
    }
}

/// What a dropdown shows.
struct DropdownSpec<'a> {
    text: &'a str,
    /// What a screen reader announces before the value.
    name: &'a str,
    enabled: bool,
    open: bool,
    max_width: f32,
}

/// A quiet face with the current value and a chevron, laid out leftwards from
/// `right`. Disabled, it is drawn in the disabled ink and cannot be focused.
fn dropdown(
    ui: &mut Ui,
    palette: &Palette,
    (right, center_y): (f32, f32),
    id: impl std::hash::Hash + std::fmt::Debug,
    spec: DropdownSpec<'_>,
) -> Response {
    let ink = if spec.enabled {
        palette.ink_primary
    } else {
        palette.ink_disabled
    };
    let galley = line(
        ui,
        spec.text,
        metrics::TYPE_LABEL,
        ink,
        (spec.max_width - 34.0).max(30.0),
    );
    let size = vec2(galley.size().x + 10.0 + 14.0 + 10.0, 26.0);
    let rect = Rect::from_min_size(pos2(right - size.x, center_y - size.y / 2.0), size);
    let sense = if spec.enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let response = ui.interact(rect, ui.id().with(id), sense);
    let label = format!("{}, {}", spec.name, spec.text);
    response.widget_info(|| WidgetInfo::labeled(WidgetType::ComboBox, spec.enabled, &label));

    let fill = if !spec.enabled {
        Color32::TRANSPARENT
    } else if spec.open || response.is_pointer_button_down_on() || response.hovered() {
        palette.fill_pressed
    } else {
        palette.fill_hover
    };
    let stroke = if spec.enabled {
        Stroke::NONE
    } else {
        Stroke::new(1.0, palette.hairline)
    };
    ui.painter()
        .rect(rect, control_radius(), fill, stroke, StrokeKind::Inside);
    draw_left(ui.painter(), galley, rect.left() + 10.0, center_y);
    let chevron = square(pos2(rect.right() - 10.0 - 6.0, center_y), 12.0);
    paint_chevron_down(
        ui.painter(),
        chevron,
        if spec.enabled {
            palette.ink_secondary
        } else {
            palette.ink_disabled
        },
    );
    focus_ring(ui, palette, &response, control_radius());
    response
}

/// One entry of the list of outputs: the chosen one carries a tick in the
/// accent.
fn output_entry(
    ui: &mut Ui,
    palette: &Palette,
    rect: Rect,
    id: impl std::hash::Hash + std::fmt::Debug,
    label: &str,
    chosen: bool,
) -> Response {
    let response = ui.interact(rect, ui.id().with(id), Sense::click());
    response.widget_info(|| WidgetInfo::selected(WidgetType::RadioButton, true, chosen, label));
    if response.is_pointer_button_down_on() {
        ui.painter()
            .rect_filled(rect, control_radius(), palette.fill_pressed);
    } else if response.hovered() {
        ui.painter()
            .rect_filled(rect, control_radius(), palette.fill_hover);
    }
    let y = rect.center().y;
    if chosen {
        paint_check(
            ui.painter(),
            square(pos2(rect.left() + 8.0 + 6.0, y), 12.0),
            palette.accent,
        );
    }
    let ink = if chosen {
        palette.ink_primary
    } else {
        palette.ink_secondary
    };
    let text = line(ui, label, metrics::TYPE_LABEL, ink, rect.width() - 40.0);
    draw_left(ui.painter(), text, rect.left() + 8.0 + 12.0 + 8.0, y);
    focus_ring(ui, palette, &response, control_radius());
    response
}

/// The button that opens and closes a row's rules. Open, it sits on the
/// accent tint with the accent ink, like a selected control.
fn rules_button(
    ui: &mut Ui,
    (lang, palette): (Lang, &Palette),
    rect: Rect,
    id: impl std::hash::Hash + std::fmt::Debug,
    label: &str,
    open: bool,
) -> Response {
    let response = ui.interact(rect, ui.id().with(id), Sense::click());
    response.widget_info(|| WidgetInfo::selected(WidgetType::Button, true, open, label));

    let fill = if open {
        palette.accent_tint
    } else if response.is_pointer_button_down_on() {
        palette.fill_pressed
    } else if response.hovered() {
        palette.fill_hover
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, control_radius(), fill);
    let ink = if open {
        palette.accent
    } else if response.hovered() {
        palette.ink_primary
    } else {
        palette.ink_secondary
    };
    paint_rules(ui.painter(), square(rect.center(), 14.0), ink);
    focus_ring(ui, palette, &response, control_radius());
    response.on_hover_text(i18n::tr(lang, Key::RulesHint))
}

/// "64%", or "Muted" in the muted colour.
fn level_readout(
    ui: &Ui,
    (lang, palette): (Lang, &Palette),
    volume: f32,
    muted: bool,
) -> Arc<Galley> {
    if muted {
        let muted = i18n::tr(lang, Key::Muted);
        line(ui, muted, metrics::TYPE_LABEL, palette.danger, 60.0)
    } else {
        line(
            ui,
            &i18n::percent(lang, volume),
            metrics::TYPE_LABEL,
            palette.ink_secondary,
            60.0,
        )
    }
}

fn mute_button(
    ui: &mut Ui,
    (lang, palette): (Lang, &Palette),
    rect: Rect,
    id: impl std::hash::Hash + std::fmt::Debug,
    muted: bool,
    flow: DataFlow,
) -> Response {
    let label = i18n::tr(lang, if muted { Key::Unmute } else { Key::Mute });
    let response = ui.interact(rect, ui.id().with(id), Sense::click());
    describe(&response, WidgetType::Button, label);

    let fill = if muted {
        palette.danger_tint()
    } else if response.is_pointer_button_down_on() {
        palette.fill_pressed
    } else if response.hovered() {
        palette.fill_hover
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, control_radius(), fill);

    let ink = if muted {
        palette.danger
    } else if response.hovered() {
        palette.ink_primary
    } else {
        palette.ink_secondary
    };
    let glyph = square(rect.center(), 14.0);
    match flow {
        DataFlow::Render => paint_speaker(ui.painter(), glyph, ink, muted),
        DataFlow::Capture => paint_mic(ui.painter(), glyph, ink, muted),
    }
    focus_ring(ui, palette, &response, control_radius());
    response.on_hover_text(label)
}

/// The control that drops a saved level. `raised` gives it a face at rest,
/// for rows where it only appears under the pointer anyway.
fn forget_button(
    ui: &mut Ui,
    (lang, palette): (Lang, &Palette),
    rect: Rect,
    id: impl std::hash::Hash + std::fmt::Debug,
    raised: bool,
) -> Response {
    let response = forget_interact(ui, lang, rect, id);
    paint_forget(ui, palette, &response, raised);
    response.on_hover_text(i18n::tr(lang, Key::ForgetSavedLevelHint))
}

fn forget_interact(
    ui: &mut Ui,
    lang: Lang,
    rect: Rect,
    id: impl std::hash::Hash + std::fmt::Debug,
) -> Response {
    let response = ui.interact(rect, ui.id().with(id), Sense::click());
    describe(
        &response,
        WidgetType::Button,
        i18n::tr(lang, Key::ForgetSavedLevel),
    );
    response
}

/// Paints the control that drops a saved level. `raised` gives it a face at
/// rest, for rows where it only appears under the pointer anyway.
fn paint_forget(ui: &Ui, palette: &Palette, response: &Response, raised: bool) {
    let rect = response.rect;
    let (fill, ink) = if response.hovered() {
        (palette.danger_tint(), palette.danger)
    } else if raised {
        (palette.fill_hover, palette.ink_secondary)
    } else {
        (Color32::TRANSPARENT, palette.ink_disabled)
    };
    ui.painter().rect_filled(rect, control_radius(), fill);
    paint_trash(ui.painter(), square(rect.center(), 13.0), ink);
    focus_ring(ui, palette, response, control_radius());
}

/// Nothing is playing on the device: say so, and list the saved levels that
/// will apply when those applications start.
fn draw_empty_state(
    ui: &mut Ui,
    state: &mut OverlayState,
    palette: &Palette,
    snapshot: &Snapshot,
    list: Rect,
    (device, saved): (&str, &[&SavedEntryView]),
) {
    let center_x = list.center().x;
    let circle_center = pos2(center_x, list.top() + 22.0 + 26.0);
    ui.painter()
        .circle_filled(circle_center, 26.0, palette.fill_hover);
    paint_brand_outline(
        ui.painter(),
        square(circle_center, 24.0),
        palette.ink_secondary,
        palette.ink_disabled,
    );

    let lang = state.lang();
    let (title, caption) = match state.flow {
        DataFlow::Render => (Key::NothingPlayingOn, Key::AppsAppearWhenPlaying),
        DataFlow::Capture => (Key::NothingRecordingFrom, Key::AppsAppearWhenRecording),
    };
    let (title, caption) = (i18n::fmt(lang, title, &[device]), i18n::tr(lang, caption));
    // A long device name takes the title onto a second line.
    let title = {
        let format = TextFormat::simple(
            FontId::proportional(metrics::TYPE_TITLE),
            palette.ink_primary,
        );
        let mut job = LayoutJob::single_section(title, format);
        job.halign = egui::Align::Center;
        job.wrap = TextWrapping {
            max_width: list.width() - 20.0,
            max_rows: 2,
            break_anywhere: false,
            overflow_character: Some('…'),
        };
        let galley = ui.painter().layout_job(job);
        #[cfg(test)]
        if galley.elided {
            CUT_SHORT.with(|cut| cut.borrow_mut().push(galley.text().to_owned()));
        }
        galley
    };
    // Centred lines are laid out around the galley's own x of zero.
    let title_top = circle_center.y + 26.0 + 14.0;
    let title_rect = Rect::from_min_size(
        pos2(center_x - title.size().x / 2.0, title_top),
        title.size(),
    );
    ui.painter()
        .galley(pos2(center_x, title_top), title, Color32::PLACEHOLDER);
    let caption = paragraph(
        ui,
        caption,
        metrics::TYPE_LABEL,
        palette.ink_secondary,
        list.width() - 28.0,
    );
    let caption_size = caption.size();
    ui.painter().galley(
        pos2(center_x - caption_size.x / 2.0, title_rect.bottom() + 4.0),
        caption,
        Color32::PLACEHOLDER,
    );

    if saved.is_empty() {
        return;
    }

    let top = title_rect.bottom() + 4.0 + caption_size.y + 22.0;
    let left = list.left() + 10.0;
    let right = list.right() - 10.0;
    let heading = line(
        ui,
        i18n::tr(lang, Key::SavedLevelsApplyOnStart),
        metrics::TYPE_CAPTION,
        palette.ink_secondary,
        right - left - 8.0,
    );
    let heading_rect = draw_left(ui.painter(), heading, left + 4.0, top + 8.0);

    let rows = Rect::from_min_max(
        pos2(left, heading_rect.bottom() + 6.0),
        pos2(right, list.bottom()),
    );
    if rows.height() < 30.0 {
        return;
    }

    ui.scope_builder(UiBuilder::new().max_rect(rows), |ui| {
        egui::ScrollArea::vertical()
            .id_salt("saved-levels")
            .auto_shrink([false, false])
            .max_height(rows.height())
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                for entry in saved {
                    draw_saved_row(ui, state, palette, snapshot, entry);
                }
            });
    });
}

/// A saved level of an application that is not playing on the device: its
/// name, lock, level, rules and forget; and its rules card while it is open,
/// so a lock or an output can be changed before the application plays again.
fn draw_saved_row(
    ui: &mut Ui,
    state: &mut OverlayState,
    palette: &Palette,
    snapshot: &Snapshot,
    entry: &SavedEntryView,
) {
    let row_key = RulesRow::Saved {
        endpoint: entry.endpoint.clone(),
        process: entry.process.clone(),
    };
    let rules_open = state.rules_are_open(&row_key);
    let card_height = if rules_open {
        rules_card_height(snapshot, state.output_list_open, state.flow) + RULES_CARD_GAP
    } else {
        0.0
    };
    let (full, _) = ui.allocate_exact_size(
        vec2(ui.available_width(), SAVED_ROW + card_height),
        Sense::hover(),
    );
    if !ui.is_rect_visible(full) {
        return;
    }
    let rect = Rect::from_min_size(full.min, vec2(full.width(), SAVED_ROW));
    if rules_open {
        ui.painter().rect_filled(
            full,
            CornerRadius::same(metrics::RADIUS_CARD),
            palette.fill_hover,
        );
    }
    let y = rect.center().y;
    let lang = state.lang();
    let name = display_name(lang, &entry.process);
    let id = ("saved", entry.endpoint.as_ref(), entry.process.as_ref());

    let tile = Rect::from_min_size(pos2(rect.left() + 4.0, y - 8.0), Vec2::splat(16.0));
    paint_app_icon(ui, palette, tile, None, &name);

    let button = |right: f32| {
        Rect::from_min_size(
            pos2(right - metrics::ROW_BUTTON, y - metrics::ROW_BUTTON / 2.0),
            Vec2::splat(metrics::ROW_BUTTON),
        )
    };
    let forget = button(rect.right() - 4.0);
    if forget_button(ui, (lang, palette), forget, (id, "forget"), false).clicked() {
        state.send(UiCommand::ForgetProfileEntry {
            endpoint: entry.endpoint.clone(),
            process: entry.process.clone(),
        });
    }
    let rules_rect = button(forget.left() - metrics::SPACE_ICON_GAP);
    let label = i18n::fmt(lang, Key::RulesForApp, &[&name]);
    let rules = rules_button(
        ui,
        (lang, palette),
        rules_rect,
        (id, "rules"),
        &label,
        rules_open,
    );
    if rules.clicked() {
        state.toggle_rules(row_key.clone());
    }

    let readout = level_readout(ui, (lang, palette), entry.volume, entry.muted);
    let mut readout_rect = draw_right(ui.painter(), readout, rules_rect.left() - 8.0, y);
    if entry.locked {
        let glyph = square(
            pos2(readout_rect.left() - 6.0 - LOCK_GLYPH / 2.0, y),
            LOCK_GLYPH,
        );
        paint_lock(ui.painter(), glyph, palette.ink_secondary);
        ui.interact(glyph, ui.id().with((id, "locked")), Sense::hover())
            .on_hover_text(i18n::tr(lang, Key::LockedLevelHint));
        readout_rect = readout_rect.union(glyph);
    }

    let name_left = tile.right() + 8.0;
    let room = readout_rect.left() - 8.0 - name_left;
    // When the application was last seen, after its name, as long as the
    // name keeps a readable width.
    let seen = entry
        .seen_at
        .map(|seen| {
            line(
                ui,
                &transfer::seen_caption(lang, seen, transfer::unix_now()),
                metrics::TYPE_CAPTION,
                palette.ink_secondary,
                room,
            )
        })
        .filter(|caption| room - caption.size().x - SEEN_GAP >= NAME_MIN_WIDTH);
    let name_room = seen
        .as_ref()
        .map_or(room, |caption| room - caption.size().x - SEEN_GAP);
    let text = line(
        ui,
        &name,
        metrics::TYPE_BODY,
        palette.ink_secondary,
        name_room,
    );
    let name_rect = draw_left(ui.painter(), text, name_left, y);
    if let Some(caption) = seen {
        draw_left(ui.painter(), caption, name_rect.right() + SEEN_GAP, y + 0.5);
    }

    if rules_open {
        let card = Rect::from_min_max(
            pos2(name_left - 8.0, rect.bottom()),
            pos2(rect.right() - 4.0, full.bottom() - RULES_CARD_GAP),
        );
        let rules = RulesCard {
            snapshot,
            endpoint: &entry.endpoint,
            process: &entry.process,
            locked: entry.locked,
            flow: state.flow,
            salt: ui.id().with(("rules", &row_key)),
        };
        draw_rules_card(ui, state, palette, &rules, card);
    }
}

/// Height of a saved level's row, without its rules.
const SAVED_ROW: f32 = 30.0;

/// Space between a saved row's name and when it was last seen.
const SEEN_GAP: f32 = 8.0;

fn draw_footer(ui: &Ui, palette: &Palette, rect: Rect, left: &str, right: &str, rule: bool) {
    let painter = ui.painter();
    if rule {
        hline(
            painter,
            palette,
            rect.left(),
            rect.right(),
            rect.top() + 0.5,
        );
    }
    let y = rect.center().y;
    let mut limit = rect.right() - 14.0;
    if !right.is_empty() {
        let text = line(
            ui,
            right,
            metrics::TYPE_CAPTION,
            palette.ink_secondary,
            120.0,
        );
        limit = draw_right(painter, text, limit, y).left() - 12.0;
    }
    let text = line(
        ui,
        left,
        metrics::TYPE_CAPTION,
        palette.ink_secondary,
        limit - (rect.left() + 14.0),
    );
    draw_left(painter, text, rect.left() + 14.0, y);
}

// --------------------------------------------------------- settings view

/// The settings: shortcuts, profiles and (while switching is available)
/// device priority, then startup and appearance. The cards scroll when they
/// are taller than the panel.
fn draw_settings_view(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, panel: Rect) {
    let bar = Rect::from_min_size(panel.min, vec2(panel.width(), metrics::TITLE_BAR));
    let title = i18n::tr(state.lang(), Key::SettingsTitle);
    draw_back_title(ui, state, palette, bar, title, View::Apps);

    // The cards stop short of the panel's edge when they scroll, rather
    // than running into its border.
    let body = Rect::from_min_max(
        pos2(panel.left(), bar.bottom()),
        pos2(panel.right(), panel.bottom() - 6.0),
    );
    ui.scope_builder(UiBuilder::new().max_rect(body), |ui| {
        egui::ScrollArea::vertical()
            .id_salt("settings-scroll")
            .auto_shrink([false, false])
            .max_height(body.height())
            .show(ui, |ui| {
                let top = ui.cursor().min.y;
                let bottom =
                    draw_settings_cards(ui, state, palette, body.left(), body.right(), top);
                let width = ui.available_width();
                ui.allocate_exact_size(vec2(width, bottom + 10.0 - top), Sense::hover());
            });
    });
}

/// The settings view's cards, from `top`. Returns the bottom of the last.
/// The first card leads to the views of their own: shortcuts, profiles,
/// device priority (while switching is available) and language.
fn draw_settings_cards(
    ui: &mut Ui,
    state: &mut OverlayState,
    palette: &Palette,
    panel_left: f32,
    panel_right: f32,
    top: f32,
) -> f32 {
    let left = panel_left + 10.0;
    let right = panel_right - 10.0;
    let lang = state.lang();
    let priority = state
        .snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.switching_available);

    // Shortcuts, the saved profiles, device priority and the language, each
    // a view of its own. Device priority switches devices, so it is not
    // offered when switching is unavailable.
    let general = i18n::tr(lang, Key::GeneralSection);
    let y = section_label(ui, palette, left, top, general);
    let count = if priority { 4 } else { 3 };
    let card = Rect::from_min_max(pos2(left, y), pos2(right, y + 40.0 * count as f32));
    paint_card(ui, palette, state, card, count);
    let rows = card_rows(card, count);
    if shortcuts_nav_row(ui, state, palette, rows[0]) {
        state.view = View::Shortcuts;
    }
    if profiles_nav_row(ui, state, palette, rows[1]) {
        state.view = View::Profiles;
    }
    if priority && priority_nav_row(ui, state, palette, rows[2]) {
        state.view = View::Priority;
    }
    if language_nav_row(ui, state, palette, rows[count - 1]) {
        state.view = View::Language;
    }

    // Startup.
    let startup = i18n::tr(lang, Key::StartupSection);
    let y = section_label(ui, palette, left, card.bottom() + 12.0, startup);
    let card = Rect::from_min_max(pos2(left, y), pos2(right, y + 80.0));
    paint_card(ui, palette, state, card, 2);
    let rows = card_rows(card, 2);
    let autostart = state.shared.autostart.load(Ordering::Relaxed);
    if setting_switch(
        ui,
        palette,
        rows[0],
        "autostart",
        i18n::tr(lang, Key::StartWithWindows),
        autostart,
    ) {
        state.set_autostart(!autostart);
    }
    let widget_visible = state.shared.widget_visible.load(Ordering::Relaxed);
    if setting_switch(
        ui,
        palette,
        rows[1],
        "corner-icon",
        i18n::tr(lang, Key::ShowCornerIcon),
        widget_visible,
    ) {
        state.set_widget_visible(!widget_visible);
    }

    // Appearance.
    let appearance = i18n::tr(lang, Key::AppearanceTitle);
    let y = section_label(ui, palette, left, card.bottom() + 12.0, appearance);
    let card = Rect::from_min_max(pos2(left, y), pos2(right, y + 120.0));
    paint_card(ui, palette, state, card, 3);
    let rows = card_rows(card, 3);
    if theme_nav_row(ui, state, palette, rows[0]) {
        state.view = View::Appearance;
    }
    draw_opacity_row(ui, state, palette, rows[1]);
    let opaque = state.opaque_mode;
    let opaque_mode = i18n::tr(lang, Key::OpaqueMode);
    if setting_switch(ui, palette, rows[2], "opaque", opaque_mode, opaque) {
        state.opaque_mode = !opaque;
        // Per-pixel transparency is decided when the window is created.
        state.restart_requested = true;
    }

    draw_updates(ui, state, palette, (left, right), card.bottom() + 12.0)
}

/// The updates card: the automatic check's switch, what the last check
/// found with a button to check now, and — when a newer release exists — a
/// link to its page; then what the check sends. Returns the bottom of what
/// it drew.
fn draw_updates(
    ui: &mut Ui,
    state: &mut OverlayState,
    palette: &Palette,
    (left, right): (f32, f32),
    top: f32,
) -> f32 {
    let lang = state.lang();
    let status = state.shared.updates.status();
    let release = match &status {
        update::Status::Available(release) => Some(release.clone()),
        _ => None,
    };

    let title = i18n::tr(lang, Key::UpdatesSection);
    let y = section_label(ui, palette, left, top, title);
    let count = if release.is_some() { 3 } else { 2 };
    let card = Rect::from_min_max(pos2(left, y), pos2(right, y + 40.0 * count as f32));
    paint_card(ui, palette, state, card, count);
    let rows = card_rows(card, count);

    let enabled = state.shared.updates.enabled();
    let label = i18n::tr(lang, Key::CheckForUpdates);
    if setting_switch(ui, palette, rows[0], "check-for-updates", label, enabled) {
        state.set_check_for_updates(!enabled);
    }

    // What the last check found, beside the button that checks again.
    let row = rows[1];
    let checking = status == update::Status::Checking;
    let button = action_button(
        ui,
        palette,
        (row.right() - metrics::SPACE_CARD_PAD, row.center().y),
        "check-now",
        (
            i18n::tr(lang, Key::CheckNow),
            i18n::tr(lang, Key::CheckForUpdatesNow),
        ),
        Tone::Quiet,
        !checking,
    );
    if button.gained_focus() {
        button.scroll_to_me(None);
    }
    if button.clicked() {
        state.check_for_updates_now();
    }
    let installed = update::Version::current().to_string();
    let (text, ink) = match &status {
        update::Status::Idle => (
            i18n::fmt(lang, Key::UpdateInstalledVersion, &[&installed]),
            palette.ink_secondary,
        ),
        update::Status::Checking => (
            i18n::tr(lang, Key::UpdateChecking).to_owned(),
            palette.ink_secondary,
        ),
        update::Status::UpToDate => (
            i18n::fmt(lang, Key::UpdateUpToDate, &[&installed]),
            palette.ink_secondary,
        ),
        update::Status::Available(release) => (
            i18n::fmt(lang, Key::UpdateAvailable, &[&release.version.to_string()]),
            palette.ink_primary,
        ),
        update::Status::Failed(failure) => (
            i18n::tr(
                lang,
                match failure {
                    Failure::Offline => Key::UpdateOffline,
                    Failure::RateLimited => Key::UpdateRateLimited,
                    Failure::Unexpected => Key::UpdateUnexpected,
                },
            )
            .to_owned(),
            palette.danger,
        ),
    };
    // A quieter line than the row labels, wrapped to a second one where a
    // language needs it.
    let start = row.left() + metrics::SPACE_CARD_PAD;
    let width = button.rect.left() - 12.0 - start;
    let galley = lines(ui, &text, (metrics::TYPE_LABEL, ink), width, 2);
    draw_left(ui.painter(), galley, start, row.center().y);

    if let Some(release) = &release {
        if release_link_row(ui, state, palette, rows[2]) {
            state.open_release_page(&release.page);
        }
    }

    let note = paragraph(
        ui,
        i18n::tr(lang, Key::UpdatesNote),
        metrics::TYPE_LABEL,
        palette.ink_secondary,
        card.width() - 8.0,
    );
    let bottom = card.bottom() + 8.0 + note.size().y;
    ui.painter().galley(
        pos2(left + 4.0, card.bottom() + 8.0),
        note,
        Color32::PLACEHOLDER,
    );
    bottom
}

/// The row that opens a newer release's page in the browser, in the accent,
/// with an arrow that says it leaves the panel. Returns whether it was
/// activated.
fn release_link_row(ui: &mut Ui, state: &OverlayState, palette: &Palette, row: Rect) -> bool {
    let lang = state.lang();
    let label = i18n::tr(lang, Key::OpenReleasePage);
    let hit = row.shrink2(vec2(4.0, 3.0));
    let response = ui.interact(hit, ui.id().with("open-release-page"), Sense::click());
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    describe(&response, WidgetType::Link, label);
    if response.hovered() {
        ui.painter()
            .rect_filled(hit, control_radius(), palette.fill_hover);
    }
    let y = row.center().y;
    let arrow = square(pos2(row.right() - metrics::SPACE_CARD_PAD - 6.0, y), 12.0);
    paint_external(ui.painter(), arrow, palette.accent);
    row_label(ui, row, label, palette.accent, arrow.left());
    focus_ring(ui, palette, &response, control_radius());
    response.clicked()
}

/// An arrow out of the corner: a link that opens outside the panel.
fn paint_external(painter: &Painter, rect: Rect, color: Color32) {
    let stroke = grid_stroke(rect, 1.6, color);
    painter.line_segment([grid(rect, 5.0, 15.0), grid(rect, 15.0, 5.0)], stroke);
    painter.add(Shape::line(
        vec![
            grid(rect, 8.0, 5.0),
            grid(rect, 15.0, 5.0),
            grid(rect, 15.0, 12.0),
        ],
        stroke,
    ));
}

/// Splits a card into `count` rows of 40.
fn card_rows(card: Rect, count: usize) -> Vec<Rect> {
    (0..count)
        .map(|i| {
            Rect::from_min_size(
                pos2(card.left(), card.top() + 40.0 * i as f32),
                vec2(card.width(), 40.0),
            )
        })
        .collect()
}

fn section_label(ui: &Ui, palette: &Palette, left: f32, top: f32, text: &str) -> f32 {
    let text = line(
        ui,
        text,
        metrics::TYPE_CAPTION,
        palette.ink_secondary,
        300.0,
    );
    let height = text.size().y;
    ui.painter()
        .galley(pos2(left + 4.0, top), text, Color32::PLACEHOLDER);
    top + height + 6.0
}

/// A grouped settings card, with a rule under each of its first `rows - 1`
/// rows of 40.
fn paint_card(ui: &Ui, palette: &Palette, state: &OverlayState, rect: Rect, rows: usize) {
    paint_rows_card(ui, palette, state, rect, rows, 40.0);
}

/// A grouped card with a rule under each of its first `rows - 1` rows of
/// `row_height`.
fn paint_rows_card(
    ui: &Ui,
    palette: &Palette,
    state: &OverlayState,
    rect: Rect,
    rows: usize,
    row_height: f32,
) {
    let [r, g, b, _] = palette.surface_raised.to_srgba_unmultiplied();
    let fill = Color32::from_rgba_unmultiplied(r, g, b, state.backdrop_alpha());
    ui.painter().rect(
        rect,
        CornerRadius::same(metrics::RADIUS_CARD),
        fill,
        Stroke::new(1.0, palette.hairline),
        StrokeKind::Inside,
    );
    for row in 1..rows {
        let y = rect.top() + row_height * row as f32 - 0.5;
        hline(
            ui.painter(),
            palette,
            rect.left() + 12.0,
            rect.right() - 12.0,
            y,
        );
    }
}

/// A labelled row with a switch at its right. Returns whether it was clicked.
fn setting_switch(
    ui: &mut Ui,
    palette: &Palette,
    row: Rect,
    id: &str,
    label: &str,
    on: bool,
) -> bool {
    let text = line(
        ui,
        label,
        metrics::TYPE_BODY,
        palette.ink_primary,
        row.width() - 80.0,
    );
    draw_left(
        ui.painter(),
        text,
        row.left() + metrics::SPACE_CARD_PAD,
        row.center().y,
    );
    let rect = Rect::from_min_size(
        pos2(
            row.right() - metrics::SPACE_CARD_PAD - metrics::SWITCH_WIDTH,
            row.center().y - metrics::SWITCH_HEIGHT / 2.0,
        ),
        vec2(metrics::SWITCH_WIDTH, metrics::SWITCH_HEIGHT),
    );
    let response = switch(ui, palette, rect, id, label, on);
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    response.clicked()
}

/// The settings view's way into the shortcuts view: the panel's
/// combination, or how many shortcuts are set, beside a forward arrow — or a
/// warning when one of them could not be registered. Returns whether it was
/// activated.
fn shortcuts_nav_row(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, row: Rect) -> bool {
    let lang = state.lang();
    let shortcuts = state.hotkey.shortcuts();
    let count = shortcuts.bindings().len();
    let refused = state.hotkey.any_refused();
    let summary = if refused {
        i18n::tr(lang, Key::ShortcutSummaryNeedsAttention).to_owned()
    } else if count == 1 {
        hotkey::describe(lang, shortcuts.open_panel)
    } else {
        i18n::fmt(lang, Key::ShortcutSummaryCount, &[&count.to_string()])
    };

    let hit = row.shrink2(vec2(4.0, 3.0));
    let response = ui.interact(hit, ui.id().with("shortcuts-nav"), Sense::click());
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    if std::mem::take(&mut state.focus_shortcuts_row) {
        response.request_focus();
    }
    describe(
        &response,
        WidgetType::Button,
        &i18n::fmt(lang, Key::ShortcutsWithSummary, &[&summary]),
    );
    if response.hovered() {
        ui.painter()
            .rect_filled(hit, control_radius(), palette.fill_hover);
    }

    let y = row.center().y;
    let text = line(
        ui,
        i18n::tr(lang, Key::ShortcutsTitle),
        metrics::TYPE_BODY,
        palette.ink_primary,
        160.0,
    );
    draw_left(ui.painter(), text, row.left() + metrics::SPACE_CARD_PAD, y);

    let chevron = square(pos2(row.right() - metrics::SPACE_CARD_PAD - 6.0, y), 12.0);
    paint_forward(ui.painter(), chevron, palette.ink_secondary);
    let ink = if refused {
        palette.danger
    } else {
        palette.ink_secondary
    };
    let text = line(ui, &summary, metrics::TYPE_LABEL, ink, 120.0);
    let text = draw_right(ui.painter(), text, chevron.left() - 6.0, y);
    if refused {
        paint_ringed_mark(
            ui.painter(),
            square(pos2(text.left() - 10.0, y), 14.0),
            palette.danger,
            true,
        );
    }

    focus_ring(ui, palette, &response, control_radius());
    response.clicked()
}

// -------------------------------------------------------- shortcuts view

/// Height of one shortcut row; a notice under it adds its own lines.
const SHORTCUT_ROW: f32 = 40.0;

/// A notice under a shortcut row, wrapped within the row.
fn notice_galley(ui: &Ui, palette: &Palette, text: &str, row_width: f32) -> Arc<Galley> {
    lines(
        ui,
        text,
        (metrics::TYPE_CAPTION, palette.danger),
        row_width - 42.0,
        3,
    )
}

/// What one row of the shortcuts view is for.
struct ShortcutRowSpec<'a> {
    action: ShortcutAction,
    /// What the row is called.
    label: &'a str,
    /// A second, quieter line: the device's model, or that it is not
    /// connected.
    detail: Option<&'a str>,
    /// Whether the device is connected; a device that is not is named in a
    /// quieter ink, but its shortcut can still be set.
    present: bool,
    /// Whether the shortcut can be removed. The panel's cannot; its row
    /// still keeps the clear button's place, so every row's buttons line up.
    clearable: bool,
}

impl ShortcutRowSpec<'_> {
    /// The row's height in a card `width` wide: the row, and its notice.
    fn height(&self, ui: &Ui, palette: &Palette, state: &OverlayState, width: f32) -> f32 {
        SHORTCUT_ROW
            + state.notice_for(&self.action).map_or(0.0, |text| {
                notice_galley(ui, palette, &text, width).size().y + 8.0
            })
    }
}

/// The panel's shortcut, then "next device" and one row per device the
/// profile store knows, each with its combination, a button to record a new
/// one, and — where a shortcut can be removed — a button to clear it.
fn draw_shortcuts_view(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, panel: Rect) {
    let bar = Rect::from_min_size(panel.min, vec2(panel.width(), metrics::TITLE_BAR));
    let lang = state.lang();
    let title = i18n::tr(lang, Key::ShortcutsTitle);
    draw_back_title(ui, state, palette, bar, title, View::Settings);

    // The deadline is checked first: a chord that arrives after it — queued
    // while the window was stalled, say — must not be saved by a recorder
    // that has already given up.
    if let Some(left) = state.expire_recording(Instant::now()) {
        ui.ctx().request_repaint_after(left);
    }
    if state.recording.is_some() {
        read_recorded_hotkey(ui, state);
    }

    let devices: Vec<EndpointView> = state
        .snapshot
        .as_ref()
        .map(|snapshot| snapshot.known_endpoints.to_vec())
        .unwrap_or_default();
    let profile_only = state
        .snapshot
        .as_ref()
        .is_some_and(|snapshot| !snapshot.switching_available);

    let footer = Rect::from_min_max(
        pos2(panel.left(), panel.bottom() - metrics::FOOTER),
        panel.max,
    );
    let list = Rect::from_min_max(
        pos2(panel.left(), bar.bottom()),
        pos2(panel.right(), footer.top()),
    );

    let device_rows: Vec<(String, Option<String>, EndpointView)> = devices
        .into_iter()
        .map(|endpoint| {
            let name = base_name(&endpoint.friendly_name).to_owned();
            let detail = device_detail(lang, &endpoint.friendly_name, endpoint.can_play());
            (name, detail, endpoint)
        })
        .collect();

    ui.scope_builder(UiBuilder::new().max_rect(list), |ui| {
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .max_height(list.height())
            .show(ui, |ui| {
                let panel_rows = [ShortcutRowSpec {
                    action: ShortcutAction::OpenPanel,
                    label: i18n::tr(lang, Key::ShowOrHidePanel),
                    detail: None,
                    present: true,
                    clearable: false,
                }];
                let panel_title = i18n::tr(lang, Key::PanelSection);
                shortcut_card(ui, state, palette, panel_title, &panel_rows);

                let mut rows = vec![ShortcutRowSpec {
                    action: ShortcutAction::CycleDevice,
                    label: i18n::tr(lang, Key::NextDevice),
                    detail: None,
                    present: true,
                    clearable: true,
                }];
                rows.extend(
                    device_rows
                        .iter()
                        .map(|(name, detail, endpoint)| ShortcutRowSpec {
                            action: ShortcutAction::SwitchTo(endpoint.id.clone()),
                            label: name,
                            detail: detail.as_deref(),
                            present: endpoint.can_play(),
                            clearable: true,
                        }),
                );
                let devices_title = i18n::tr(lang, Key::OutputDevices);
                shortcut_card(ui, state, palette, devices_title, &rows);
                ui.add_space(8.0);
            });
    });

    let note = if profile_only {
        Key::ProfileOnlyShortcutHelp
    } else {
        Key::ShortcutsWorkEverywhere
    };
    draw_footer(ui, palette, footer, i18n::tr(lang, note), "", true);
}

/// The quieter second line of a device's row: its hardware, which tells two
/// devices with the same name apart, and whether it is connected.
fn device_detail(lang: Lang, friendly_name: &str, present: bool) -> Option<String> {
    match (qualifier(friendly_name), present) {
        (qualifier, true) => qualifier.map(str::to_owned),
        (Some(qualifier), false) => {
            Some(i18n::fmt(lang, Key::DeviceDetailNotConnected, &[qualifier]))
        }
        (None, false) => Some(i18n::tr(lang, Key::DeviceNotConnected).to_owned()),
    }
}

/// A titled card of shortcut rows, laid out in the scroll area's flow.
fn shortcut_card(
    ui: &mut Ui,
    state: &mut OverlayState,
    palette: &Palette,
    title: &str,
    rows: &[ShortcutRowSpec<'_>],
) {
    let width = ui.available_width();
    let (heading, _) = ui.allocate_exact_size(vec2(width, 26.0), Sense::hover());
    section_label(
        ui,
        palette,
        heading.left() + 10.0,
        heading.top() + 8.0,
        title,
    );

    let card_width = width - 20.0;
    let height: f32 = rows
        .iter()
        .map(|row| row.height(ui, palette, state, card_width))
        .sum();
    let (card, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let card = Rect::from_min_max(
        pos2(card.left() + 10.0, card.top()),
        pos2(card.right() - 10.0, card.bottom()),
    );
    let [r, g, b, _] = palette.surface_raised.to_srgba_unmultiplied();
    ui.painter().rect(
        card,
        CornerRadius::same(metrics::RADIUS_CARD),
        Color32::from_rgba_unmultiplied(r, g, b, state.backdrop_alpha()),
        Stroke::new(1.0, palette.hairline),
        StrokeKind::Inside,
    );

    let mut top = card.top();
    for (index, spec) in rows.iter().enumerate() {
        let row = Rect::from_min_size(
            pos2(card.left(), top),
            vec2(card.width(), spec.height(ui, palette, state, card.width())),
        );
        if index > 0 {
            hline(
                ui.painter(),
                palette,
                card.left() + 12.0,
                card.right() - 12.0,
                row.top() - 0.5,
            );
        }
        shortcut_row(ui, state, palette, row, spec);
        top = row.bottom();
    }
}

/// One shortcut: its name on the left; on the right its combination drawn as
/// key caps (or the recorder's prompt while it listens), a button to record
/// a new one and, where allowed, a button to clear it. A notice under the
/// row says why a combination was refused.
fn shortcut_row(
    ui: &mut Ui,
    state: &mut OverlayState,
    palette: &Palette,
    row: Rect,
    spec: &ShortcutRowSpec<'_>,
) {
    let line_rect = Rect::from_min_size(row.min, vec2(row.width(), SHORTCUT_ROW));
    let y = line_rect.center().y;
    let action = &spec.action;
    let lang = state.lang();
    let recording = state.is_recording(action);
    let bound = state.hotkey.shortcuts().get(action);
    let notice = state.notice_for(action);
    let error = notice.is_some();
    let id = ui.id().with(("shortcut", action));

    // Buttons, right to left.
    let slot = Rect::from_min_size(
        pos2(
            line_rect.right() - 8.0 - metrics::ROW_BUTTON,
            y - metrics::ROW_BUTTON / 2.0,
        ),
        Vec2::splat(metrics::ROW_BUTTON),
    );
    if spec.clearable && bound.is_some() && !recording {
        let name = i18n::fmt(lang, Key::ClearShortcutFor, &[spec.label]);
        if icon_button(ui, palette, slot, id.with("clear"), &name, paint_close).clicked() {
            state.clear_shortcut(action);
        }
    }
    let right = slot.left() - 4.0;

    let (label, name) = if recording {
        (Key::Cancel, Key::CancelRecordingFor)
    } else if bound.is_some() {
        (Key::Change, Key::ChangeShortcutFor)
    } else {
        (Key::SetShortcut, Key::SetShortcutFor)
    };
    let (label, name) = (i18n::tr(lang, label), i18n::fmt(lang, name, &[spec.label]));
    let button = text_button(ui, palette, (right, y), id.with("record"), label, &name);
    if button.gained_focus() {
        button.scroll_to_me(None);
    }
    let button_left = button.rect.left();
    if button.clicked() {
        if recording {
            state.cancel_recording();
        } else {
            state.cancel_recording();
            state.start_recording(action.clone());
            surrender_keyboard_focus(ui);
        }
    }
    let recording = state.is_recording(action);

    // The combination, or the recorder's prompt.
    let combo_right = button_left - 8.0;
    let combo_left = if recording {
        let text = line(
            ui,
            i18n::tr(lang, Key::RecordingPrompt),
            metrics::TYPE_LABEL,
            palette.accent,
            140.0,
        );
        let size = vec2(text.size().x + 20.0, 26.0);
        let field = Rect::from_min_size(pos2(combo_right - size.x, y - 13.0), size);
        let stroke = if error {
            palette.danger
        } else {
            palette.accent
        };
        ui.painter().rect(
            field,
            control_radius(),
            palette.accent_tint,
            Stroke::new(1.5, stroke),
            StrokeKind::Inside,
        );
        draw_centered(ui.painter(), text, field.center());
        field.left()
    } else if let Some(combo) = bound {
        let outline = if error {
            palette.danger
        } else {
            theme::with_alpha(palette.ink_secondary, 0.35)
        };
        let ink = if error {
            palette.danger
        } else {
            palette.ink_primary
        };
        let mut x = combo_right;
        for key in hotkey::describe(lang, combo).split('+').rev() {
            let text = line(ui, key, metrics::TYPE_LABEL, ink, 80.0);
            let size = vec2(text.size().x + 12.0, text.size().y + 2.0);
            let cap = Rect::from_min_size(pos2(x - size.x, y - size.y / 2.0), size);
            ui.painter().rect(
                cap,
                CornerRadius::same(4),
                Color32::TRANSPARENT,
                Stroke::new(1.0, outline),
                StrokeKind::Inside,
            );
            draw_centered(ui.painter(), text, cap.center());
            x = cap.left() - 4.0;
        }
        x
    } else {
        let text = line(
            ui,
            i18n::tr(lang, Key::ShortcutNotSet),
            metrics::TYPE_LABEL,
            palette.ink_disabled,
            80.0,
        );
        draw_right(ui.painter(), text, combo_right, y).left()
    };

    // The name, and its quieter second line.
    let left = line_rect.left() + metrics::SPACE_CARD_PAD;
    let width = (combo_left - 8.0 - left).max(24.0);
    let ink = if spec.present {
        palette.ink_primary
    } else {
        palette.ink_secondary
    };
    match spec.detail {
        Some(detail) => {
            let title = line(ui, spec.label, metrics::TYPE_BODY, ink, width);
            let detail = line(
                ui,
                detail,
                metrics::TYPE_CAPTION,
                palette.ink_secondary,
                width,
            );
            draw_left(ui.painter(), title, left, y - 7.0);
            draw_left(ui.painter(), detail, left, y + 9.0);
        }
        // A name too long for one line beside a long combination takes
        // two: the row has the height.
        None => {
            let title = lines(ui, spec.label, (metrics::TYPE_BODY, ink), width, 2);
            draw_left(ui.painter(), title, left, y);
        }
    }

    if let Some(notice) = notice {
        let notice_y = line_rect.bottom() + 2.0;
        paint_ringed_mark(
            ui.painter(),
            Rect::from_min_size(pos2(left, notice_y), Vec2::splat(12.0)),
            palette.danger,
            true,
        );
        let text = notice_galley(ui, palette, &notice, row.width());
        ui.painter().galley(
            pos2(left + 18.0, notice_y - 1.0),
            text,
            Color32::PLACEHOLDER,
        );
    }
}

/// The settings view's way into the appearance view: the active preset's
/// name and its accent beside a forward arrow. Returns whether it was
/// activated.
fn theme_nav_row(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, row: Rect) -> bool {
    let lang = state.lang();
    let theme = state.shared.appearance.theme();
    let theme_name = theme_name(lang, theme);
    let hit = row.shrink2(vec2(4.0, 3.0));
    let response = ui.interact(hit, ui.id().with("theme-nav"), Sense::click());
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    if std::mem::take(&mut state.focus_theme_row) {
        response.request_focus();
    }
    let label = i18n::fmt(lang, Key::ThemeWithName, &[theme_name]);
    describe(&response, WidgetType::Button, &label);
    if response.hovered() {
        ui.painter()
            .rect_filled(hit, control_radius(), palette.fill_hover);
    }

    let y = row.center().y;
    let theme_label = i18n::tr(lang, Key::Theme);
    let text = line(
        ui,
        theme_label,
        metrics::TYPE_BODY,
        palette.ink_primary,
        100.0,
    );
    draw_left(ui.painter(), text, row.left() + metrics::SPACE_CARD_PAD, y);

    let chevron = square(pos2(row.right() - metrics::SPACE_CARD_PAD - 6.0, y), 12.0);
    paint_forward(ui.painter(), chevron, palette.ink_secondary);
    let name = line(
        ui,
        theme_name,
        metrics::TYPE_LABEL,
        palette.ink_secondary,
        120.0,
    );
    let name = draw_right(ui.painter(), name, chevron.left() - 6.0, y);
    ui.painter()
        .circle_filled(pos2(name.left() - 9.0, y), 4.0, palette.accent);

    focus_ring(ui, palette, &response, control_radius());
    response.clicked()
}

/// The widths of a segmented control's options, and of the whole control.
fn segment_widths(ui: &Ui, palette: &Palette, options: &[(&str, bool)]) -> (Vec<f32>, f32) {
    let widths: Vec<f32> = options
        .iter()
        .map(|(text, _)| {
            line(ui, text, metrics::TYPE_LABEL, palette.ink_primary, 80.0)
                .size()
                .x
                + 16.0
        })
        .collect();
    let total = widths.iter().sum::<f32>() + 4.0;
    (widths, total)
}

/// A row of mutually exclusive text options on a quiet track, laid out
/// leftwards from `right`. Returns the index of the option clicked, if one
/// was. A disabled group still shows which option is in effect but cannot be
/// focused or clicked.
fn segmented(
    ui: &mut Ui,
    palette: &Palette,
    right: f32,
    center_y: f32,
    id: &str,
    options: &[(&str, bool)],
    enabled: bool,
) -> Option<usize> {
    let (widths, total) = segment_widths(ui, palette, options);
    let group = Rect::from_min_size(pos2(right - total, center_y - 13.0), vec2(total, 26.0));
    ui.painter()
        .rect_filled(group, control_radius(), palette.fill_hover);

    let mut clicked = None;
    let mut x = group.left() + 2.0;
    for (index, ((text, selected), width)) in options.iter().zip(widths).enumerate() {
        let rect = Rect::from_min_size(pos2(x, group.top() + 2.0), vec2(width, 22.0));
        x = rect.right();
        let sense = if enabled {
            Sense::click()
        } else {
            Sense::hover()
        };
        let response = ui.interact(rect, ui.id().with((id, index)), sense);
        response.widget_info(|| {
            WidgetInfo::selected(WidgetType::RadioButton, enabled, *selected, *text)
        });
        let hovered = enabled && response.hovered();
        if *selected {
            ui.painter().rect(
                rect,
                CornerRadius::same(4),
                palette.surface_raised,
                Stroke::new(1.0, palette.hairline),
                StrokeKind::Inside,
            );
        } else if hovered {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(4), palette.fill_hover);
        }
        let ink = if !enabled {
            palette.ink_disabled
        } else if *selected || hovered {
            palette.ink_primary
        } else {
            palette.ink_secondary
        };
        let galley = line(ui, text, metrics::TYPE_LABEL, ink, 80.0);
        draw_centered(ui.painter(), galley, rect.center());
        focus_ring(ui, palette, &response, CornerRadius::same(4));
        if enabled && response.clicked() && !*selected {
            clicked = Some(index);
        }
    }
    clicked
}

// -------------------------------------------------- device priority view

/// Height of a row in the device priority lists.
const PRIORITY_ROW: f32 = 32.0;

/// The settings view's way into the device priority view: which rules are
/// on, beside a forward arrow. Returns whether it was activated.
fn priority_nav_row(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, row: Rect) -> bool {
    let lang = state.lang();
    let on = |flow| state.priority_view(flow).is_some_and(|view| view.enabled);
    let summary = i18n::tr(
        lang,
        match (on(DataFlow::Render), on(DataFlow::Capture)) {
            (true, true) => Key::PrioritySummaryOn,
            (true, false) => Key::PrioritySummaryOutputs,
            (false, true) => Key::PrioritySummaryInputs,
            (false, false) => Key::PrioritySummaryOff,
        },
    );

    let hit = row.shrink2(vec2(4.0, 3.0));
    let response = ui.interact(hit, ui.id().with("priority-nav"), Sense::click());
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    if std::mem::take(&mut state.focus_priority_row) {
        response.request_focus();
        response.scroll_to_me(None);
    }
    describe(
        &response,
        WidgetType::Button,
        &i18n::fmt(lang, Key::PriorityWithSummary, &[summary]),
    );
    if response.hovered() {
        ui.painter()
            .rect_filled(hit, control_radius(), palette.fill_hover);
    }

    let y = row.center().y;
    let text = line(
        ui,
        i18n::tr(lang, Key::DevicePriority),
        metrics::TYPE_BODY,
        palette.ink_primary,
        160.0,
    );
    draw_left(ui.painter(), text, row.left() + metrics::SPACE_CARD_PAD, y);
    let chevron = square(pos2(row.right() - metrics::SPACE_CARD_PAD - 6.0, y), 12.0);
    paint_forward(ui.painter(), chevron, palette.ink_secondary);
    let text = line(
        ui,
        summary,
        metrics::TYPE_LABEL,
        palette.ink_secondary,
        120.0,
    );
    draw_right(ui.painter(), text, chevron.left() - 6.0, y);

    focus_ring(ui, palette, &response, control_radius());
    response.clicked()
}

/// What a rule is doing, in a sentence under its switch. `default` is the
/// device that holds the flow's default now.
fn priority_status_text(
    lang: Lang,
    view: &PriorityView,
    flow: DataFlow,
    default: Option<&EndpointId>,
) -> String {
    let name = |id: &EndpointId| {
        view.devices
            .iter()
            .find(|device| &device.id == id)
            .map_or_else(
                || {
                    let other = match flow {
                        DataFlow::Render => Key::AnotherOutput,
                        DataFlow::Capture => Key::AnotherInput,
                    };
                    i18n::tr(lang, other).to_owned()
                },
                |device| base_name(&device.name).to_owned(),
            )
    };
    let named = |key, id: &EndpointId| i18n::fmt(lang, key, &[&name(id)]);
    let fixed = |key| i18n::tr(lang, key).to_owned();
    match &view.status {
        PriorityStatus::Off => fixed(match flow {
            DataFlow::Render => Key::PriorityOffOutput,
            DataFlow::Capture => Key::PriorityOffInput,
        }),
        PriorityStatus::Empty => fixed(Key::PriorityEmpty),
        PriorityStatus::NoneConnected => fixed(Key::PriorityNoneConnected),
        PriorityStatus::Following(id) if default == Some(id) => {
            named(Key::PriorityFollowingDefault, id)
        }
        PriorityStatus::Following(id) => named(Key::PrioritySwitchingTo, id),
        PriorityStatus::Manual(id) => named(Key::PriorityManual, id),
        PriorityStatus::Paused => fixed(Key::PriorityPaused),
    }
}

/// A device's name for a row: its base name, then its hardware in a quieter
/// ink, cut short to `width`.
fn device_label(ui: &Ui, palette: &Palette, device: &PriorityDevice, width: f32) -> Arc<Galley> {
    let (ink, quiet) = if device.present {
        (palette.ink_primary, palette.ink_secondary)
    } else {
        (palette.ink_secondary, palette.ink_disabled)
    };
    let job = |with_qualifier: bool| {
        let mut job = LayoutJob::default();
        job.append(
            base_name(&device.name),
            0.0,
            TextFormat::simple(FontId::proportional(metrics::TYPE_BODY), ink),
        );
        if let Some(qualifier) = qualifier(&device.name).filter(|_| with_qualifier) {
            job.append(
                qualifier,
                6.0,
                TextFormat::simple(FontId::proportional(metrics::TYPE_LABEL), quiet),
            );
        }
        job.wrap = TextWrapping::truncate_at_width(width.max(1.0));
        job
    };
    // The hardware only when it fits whole: a stub of it tells nothing.
    let full = ui.painter().layout_job(job(true));
    if full.elided {
        ui.painter().layout_job(job(false))
    } else {
        full
    }
}

/// A 28 px icon button on a priority row that takes focus when asked to.
/// Disabled, it is drawn in the disabled ink and cannot be focused.
fn priority_button(
    ui: &mut Ui,
    state: &mut OverlayState,
    palette: &Palette,
    rect: Rect,
    (device, control): (&EndpointId, PriorityControl),
    (label, enabled, paint): (&str, bool, fn(&Painter, Rect, Color32)),
) -> Option<Response> {
    if !enabled {
        paint(
            ui.painter(),
            square(rect.center(), 14.0),
            palette.ink_disabled,
        );
        return None;
    }
    let response = icon_button(
        ui,
        palette,
        rect,
        ("priority", device, control),
        label,
        paint,
    );
    if state.priority_focus.as_ref() == Some(&(device.clone(), control)) {
        state.priority_focus = None;
        response.request_focus();
    }
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    Some(response)
}

/// Draws a plus, the add button's glyph.
fn paint_plus(painter: &Painter, rect: Rect, color: Color32) {
    paint_step(painter, rect, color, true);
}

/// One row of the list: its place, the device, whether it is the default or
/// not connected, and buttons to move it up or down and take it off.
/// Ctrl+Up and Ctrl+Down (or Alt) move it while one of its buttons has
/// focus.
fn priority_row(
    ui: &mut Ui,
    state: &mut OverlayState,
    palette: &Palette,
    row: Rect,
    (index, count): (usize, usize),
    device: &PriorityDevice,
    default: bool,
) {
    let flow = state.priority_flow;
    let lang = state.lang();
    let y = row.center().y;
    let name = base_name(&device.name).to_owned();
    let size = metrics::ICON_BUTTON;
    let slot = |n: f32| {
        Rect::from_min_size(
            pos2(row.right() - 4.0 - size * (n + 1.0), y - size / 2.0),
            Vec2::splat(size),
        )
    };

    let remove = priority_button(
        ui,
        state,
        palette,
        slot(0.0),
        (&device.id, PriorityControl::Remove),
        (
            &i18n::fmt(lang, Key::RemoveFromList, &[&name]),
            true,
            paint_close,
        ),
    );
    let down = priority_button(
        ui,
        state,
        palette,
        slot(1.0),
        (&device.id, PriorityControl::Down),
        (
            &i18n::fmt(lang, Key::MoveDown, &[&name]),
            index + 1 < count,
            paint_chevron_down,
        ),
    );
    let up = priority_button(
        ui,
        state,
        palette,
        slot(2.0),
        (&device.id, PriorityControl::Up),
        (
            &i18n::fmt(lang, Key::MoveUp, &[&name]),
            index > 0,
            paint_chevron_up,
        ),
    );

    let focused = [&remove, &down, &up]
        .into_iter()
        .flatten()
        .any(Response::has_focus);
    let (raise, lower) = if focused {
        ui.input_mut(|input| {
            let raise = input.consume_key(egui::Modifiers::CTRL, egui::Key::ArrowUp)
                || input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowUp);
            let lower = input.consume_key(egui::Modifiers::CTRL, egui::Key::ArrowDown)
                || input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowDown);
            (raise, lower)
        })
    } else {
        (false, false)
    };
    if up.as_ref().is_some_and(Response::clicked) || (raise && index > 0) {
        state.move_priority(flow, &device.id, -1);
    } else if down.as_ref().is_some_and(Response::clicked) || (lower && index + 1 < count) {
        state.move_priority(flow, &device.id, 1);
    } else if remove.as_ref().is_some_and(Response::clicked) {
        state.remove_priority(flow, &device.id);
    }

    // Its place in the list.
    let rank = line(
        ui,
        &(index + 1).to_string(),
        metrics::TYPE_LABEL,
        palette.ink_secondary,
        20.0,
    );
    let rank_right = row.left() + metrics::SPACE_CARD_PAD + 10.0;
    draw_right(ui.painter(), rank, rank_right, y);

    // Whether it is the default (marked with the accent, as the default
    // device is everywhere), or not connected.
    let mut right = slot(2.0).left() - 6.0;
    let note = if !device.present {
        Some(Key::DeviceNotConnected)
    } else if default {
        Some(Key::Default)
    } else {
        None
    };
    if let Some(text) = note.map(|key| i18n::tr(lang, key)) {
        let text = line(ui, text, metrics::TYPE_CAPTION, palette.ink_secondary, 90.0);
        right = draw_right(ui.painter(), text, right, y).left() - 8.0;
        if default && device.present {
            ui.painter()
                .circle_filled(pos2(right + 1.0, y), 3.0, palette.accent);
            right -= 10.0;
        }
    }

    let left = rank_right + 10.0;
    let label = device_label(ui, palette, device, right - left);
    draw_left(ui.painter(), label, left, y);
}

/// One device that can be added: its name, whether it is connected, and a
/// button that puts it at the end of the list.
fn priority_candidate(
    ui: &mut Ui,
    state: &mut OverlayState,
    palette: &Palette,
    row: Rect,
    device: &PriorityDevice,
) {
    let y = row.center().y;
    let size = metrics::ICON_BUTTON;
    let slot = Rect::from_min_size(
        pos2(row.right() - 4.0 - size, y - size / 2.0),
        Vec2::splat(size),
    );
    let name = base_name(&device.name).to_owned();
    let lang = state.lang();
    let add = priority_button(
        ui,
        state,
        palette,
        slot,
        (&device.id, PriorityControl::Add),
        (&i18n::fmt(lang, Key::AddToList, &[&name]), true, paint_plus),
    );
    if add.is_some_and(|add| add.clicked()) {
        let flow = state.priority_flow;
        state.add_priority(flow, &device.id);
    }

    let mut right = slot.left() - 6.0;
    if !device.present {
        let text = line(
            ui,
            i18n::tr(lang, Key::DeviceNotConnected),
            metrics::TYPE_CAPTION,
            palette.ink_secondary,
            90.0,
        );
        right = draw_right(ui.painter(), text, right, y).left() - 8.0;
    }
    let left = row.left() + metrics::SPACE_CARD_PAD;
    let label = device_label(ui, palette, device, right - left);
    draw_left(ui.painter(), label, left, y);
}

/// A quiet line inside an otherwise empty card.
fn empty_card_line(ui: &Ui, palette: &Palette, row: Rect, text: &str) {
    let text = line(
        ui,
        text,
        metrics::TYPE_LABEL,
        palette.ink_secondary,
        row.width() - 2.0 * metrics::SPACE_CARD_PAD,
    );
    draw_left(
        ui.painter(),
        text,
        row.left() + metrics::SPACE_CARD_PAD,
        row.center().y,
    );
}

/// The device priority lists: one for outputs and one for inputs, picked in
/// the title bar. Each has its own switch, its devices in order (one that
/// is not connected stays, marked as such) and the devices that can be
/// added.
fn draw_priority_view(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, panel: Rect) {
    let bar = Rect::from_min_size(panel.min, vec2(panel.width(), metrics::TITLE_BAR));
    let lang = state.lang();

    // Which list: the outputs or the inputs. The title stops short of it.
    let flows = [
        (
            i18n::tr(lang, Key::FlowOutput),
            state.priority_flow == DataFlow::Render,
        ),
        (
            i18n::tr(lang, Key::FlowInput),
            state.priority_flow == DataFlow::Capture,
        ),
    ];
    let close = title_button_rect(bar, 0);
    let (_, flows_width) = segment_widths(ui, palette, &flows);
    let title_right = close.left() - 6.0 - flows_width;
    let title = i18n::tr(lang, Key::PriorityViewTitle);
    draw_back_title_until(
        ui,
        state,
        palette,
        (bar, title_right),
        title,
        View::Settings,
    );
    match segmented(
        ui,
        palette,
        close.left() - 6.0,
        bar.center().y,
        "priority-flow",
        &flows,
        true,
    ) {
        // A focus request for a row of the other list has nothing to land
        // on any more.
        Some(0) => {
            state.priority_flow = DataFlow::Render;
            state.priority_focus = None;
        }
        Some(_) => {
            state.priority_flow = DataFlow::Capture;
            state.priority_focus = None;
        }
        None => {}
    }

    let footer = Rect::from_min_max(
        pos2(panel.left(), panel.bottom() - metrics::FOOTER),
        panel.max,
    );
    let body = Rect::from_min_max(
        pos2(panel.left(), bar.bottom()),
        pos2(panel.right(), footer.top()),
    );
    let switching = state
        .snapshot
        .as_ref()
        .is_some_and(|snapshot| snapshot.switching_available);
    let flow = state.priority_flow;
    let view = state.priority_view(flow).filter(|_| switching);
    let Some(view) = view else {
        draw_message(
            ui,
            palette,
            panel,
            bar.bottom(),
            i18n::tr(lang, Key::SwitchingUnavailable),
            i18n::tr(lang, Key::PriorityUnavailableHelp),
        );
        return;
    };
    let default = state
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.default_holder(flow).cloned());

    ui.scope_builder(UiBuilder::new().max_rect(body), |ui| {
        egui::ScrollArea::vertical()
            .id_salt(("priority-scroll", flow == DataFlow::Render))
            .auto_shrink([false, false])
            .max_height(body.height())
            .show(ui, |ui| {
                let top = ui.cursor().min.y;
                let left = body.left() + 10.0;
                let right = body.right() - 10.0;

                // The switch, and what the rule is doing.
                let card = Rect::from_min_max(pos2(left, top + 10.0), pos2(right, top + 50.0));
                paint_card(ui, palette, state, card, 1);
                let (id, label) = match flow {
                    DataFlow::Render => ("priority-outputs", Key::SwitchOutputsAutomatically),
                    DataFlow::Capture => ("priority-inputs", Key::SwitchInputsAutomatically),
                };
                let label = i18n::tr(lang, label);
                if setting_switch(ui, palette, card, id, label, view.enabled) {
                    state.toggle_priority(flow);
                }
                let status = paragraph(
                    ui,
                    &priority_status_text(lang, &view, flow, default.as_ref()),
                    metrics::TYPE_LABEL,
                    palette.ink_secondary,
                    card.width() - 8.0,
                );
                let status_height = status.size().y;
                ui.painter().galley(
                    pos2(left + 4.0, card.bottom() + 6.0),
                    status,
                    Color32::PLACEHOLDER,
                );

                // The list, most wanted first.
                let y = section_label(
                    ui,
                    palette,
                    left,
                    card.bottom() + 6.0 + status_height + 12.0,
                    i18n::tr(lang, Key::InOrderOfPreference),
                );
                let rows = view.devices.len().max(1);
                let card =
                    Rect::from_min_max(pos2(left, y), pos2(right, y + PRIORITY_ROW * rows as f32));
                paint_rows_card(ui, palette, state, card, rows, PRIORITY_ROW);
                if view.devices.is_empty() {
                    let empty = i18n::tr(lang, Key::NoPriorityDevicesYet);
                    empty_card_line(ui, palette, card, empty);
                }
                for (index, device) in view.devices.iter().enumerate() {
                    let row = Rect::from_min_size(
                        pos2(card.left(), card.top() + PRIORITY_ROW * index as f32),
                        vec2(card.width(), PRIORITY_ROW),
                    );
                    let is_default = default.as_ref() == Some(&device.id);
                    priority_row(
                        ui,
                        state,
                        palette,
                        row,
                        (index, view.devices.len()),
                        device,
                        is_default,
                    );
                }

                // What can be added.
                let add = i18n::tr(lang, Key::AddADevice);
                let y = section_label(ui, palette, left, card.bottom() + 12.0, add);
                let rows = view.others.len().max(1);
                let card =
                    Rect::from_min_max(pos2(left, y), pos2(right, y + PRIORITY_ROW * rows as f32));
                paint_rows_card(ui, palette, state, card, rows, PRIORITY_ROW);
                if view.others.is_empty() {
                    let every = i18n::tr(lang, Key::EveryDeviceListed);
                    empty_card_line(ui, palette, card, every);
                }
                for (index, device) in view.others.iter().enumerate() {
                    let row = Rect::from_min_size(
                        pos2(card.left(), card.top() + PRIORITY_ROW * index as f32),
                        vec2(card.width(), PRIORITY_ROW),
                    );
                    priority_candidate(ui, state, palette, row, device);
                }

                let width = ui.available_width();
                ui.allocate_exact_size(vec2(width, card.bottom() + 10.0 - top), Sense::hover());
            });
    });

    let hint = if view.devices.len() > 1 {
        Key::PriorityMoveHint
    } else {
        Key::PriorityFirstConnectedHint
    };
    draw_footer(ui, palette, footer, i18n::tr(lang, hint), "", true);
}

// ------------------------------------------------------- appearance view

/// Where the appearance view puts things, worked out from the panel alone so
/// drawing and tests agree.
struct AppearanceLayout {
    theme_caption: f32,
    /// Each preset's whole button, its preview on top and its name below, in
    /// [`ThemeId::ALL`] order.
    swatches: [Rect; 6],
    accent_caption: f32,
    /// "Theme default" first, then [`AccentId::ALL`] in order.
    accents: [Rect; 8],
    card: Rect,
}

/// The preview's height inside a swatch button; the name sits under it.
const SWATCH_PREVIEW: f32 = 52.0;
const SWATCH_HEIGHT: f32 = SWATCH_PREVIEW + 19.0;
const SWATCH_GAP: f32 = 12.0;
const ACCENT_DOT: f32 = 26.0;
/// The "Follow Windows" row with its explanation, then the Light/Dark row.
const FOLLOW_ROW: f32 = 50.0;
const VARIANT_ROW: f32 = 38.0;

fn appearance_layout(panel: Rect) -> AppearanceLayout {
    let left = panel.left() + 12.0;
    let right = panel.right() - 12.0;
    let width = right - left;

    let theme_caption = panel.top() + metrics::TITLE_BAR;
    let grid_top = theme_caption + 22.0;
    let column = (width - 2.0 * SWATCH_GAP) / 3.0;
    let swatches = std::array::from_fn(|i| {
        let (col, row) = ((i % 3) as f32, (i / 3) as f32);
        Rect::from_min_size(
            pos2(
                left + col * (column + SWATCH_GAP),
                grid_top + row * (SWATCH_HEIGHT + SWATCH_GAP),
            ),
            vec2(column, SWATCH_HEIGHT),
        )
    });
    let grid_bottom = grid_top + 2.0 * SWATCH_HEIGHT + SWATCH_GAP;

    let accent_caption = grid_bottom + 14.0;
    let dots_top = accent_caption + 22.0;
    let span = width - 4.0;
    let step = (span - ACCENT_DOT) / 7.0;
    let accents = std::array::from_fn(|i| {
        Rect::from_min_size(
            pos2(left + 2.0 + i as f32 * step, dots_top),
            Vec2::splat(ACCENT_DOT),
        )
    });

    let card_top = dots_top + ACCENT_DOT + 16.0;
    let card = Rect::from_min_max(
        pos2(left, card_top),
        pos2(right, card_top + FOLLOW_ROW + VARIANT_ROW),
    );

    AppearanceLayout {
        theme_caption,
        swatches,
        accent_caption,
        accents,
        card,
    }
}

fn draw_appearance_view(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, panel: Rect) {
    let bar = Rect::from_min_size(panel.min, vec2(panel.width(), metrics::TITLE_BAR));
    let lang = state.lang();
    let title = i18n::tr(lang, Key::AppearanceTitle);
    draw_back_title(ui, state, palette, bar, title, View::Settings);

    let layout = appearance_layout(panel);
    let left = panel.left() + 12.0;
    let right = panel.right() - 12.0;
    let caption = |ui: &Ui, text: &str, x: f32, y: f32, align_right: bool| {
        let galley = line(
            ui,
            text,
            metrics::TYPE_CAPTION,
            palette.ink_secondary,
            200.0,
        );
        let center = y + galley.size().y / 2.0;
        if align_right {
            draw_right(ui.painter(), galley, x, center);
        } else {
            draw_left(ui.painter(), galley, x, center);
        }
    };

    // Presets.
    caption(
        ui,
        i18n::tr(lang, Key::Theme),
        left,
        layout.theme_caption,
        false,
    );
    let appearance = &state.shared.appearance;
    let (current, variant) = (appearance.theme(), appearance.variant());
    let mut picked_theme = None;
    for (theme, rect) in ThemeId::ALL.into_iter().zip(layout.swatches) {
        if theme_swatch(
            ui,
            (lang, palette),
            rect,
            (theme, variant),
            theme == current,
        ) {
            picked_theme = Some(theme);
        }
    }
    if let Some(theme) = picked_theme {
        state.set_theme(theme);
    }

    // Accent.
    let accent = state.shared.appearance.accent();
    caption(
        ui,
        i18n::tr(lang, Key::Accent),
        left,
        layout.accent_caption,
        false,
    );
    let choices = std::iter::once(None).chain(AccentId::ALL.map(Some));
    let (mut picked_accent, mut focused, mut hovered) = (None, None, None);
    for (choice, rect) in choices.zip(layout.accents) {
        let response = accent_dot(
            ui,
            (lang, palette),
            rect,
            (choice, variant),
            choice == accent,
        );
        if response.clicked() {
            picked_accent = Some(choice);
        }
        if response.has_focus() {
            focused = Some(choice);
        } else if response.hovered() {
            hovered = Some(choice);
        }
    }
    // The caption names the dot the keyboard or the pointer is on, so a
    // colour can be identified before it is applied; otherwise the one in
    // effect.
    let named = focused.or(hovered).unwrap_or(accent);
    caption(
        ui,
        accent_name(lang, named),
        right,
        layout.accent_caption,
        true,
    );
    if let Some(choice) = picked_accent {
        state.set_accent(choice);
    }

    // Light or dark.
    let card = layout.card;
    paint_card(ui, palette, state, card, 0);
    hline(
        ui.painter(),
        palette,
        card.left() + 12.0,
        card.right() - 12.0,
        card.top() + FOLLOW_ROW - 0.5,
    );
    draw_variant_rows(ui, state, palette, card);

    let footer = Rect::from_min_max(
        pos2(panel.left(), panel.bottom() - metrics::FOOTER),
        panel.max,
    );
    draw_footer(
        ui,
        palette,
        footer,
        i18n::tr(lang, Key::AppearanceAppliesNow),
        "",
        false,
    );
}

/// One preset in the picker: a small panel drawn in its own colours, ringed
/// in the accent while it is the active one, with its name underneath.
/// Returns whether it was activated.
fn theme_swatch(
    ui: &mut Ui,
    (lang, palette): (Lang, &Palette),
    rect: Rect,
    (theme, variant): (ThemeId, Variant),
    active: bool,
) -> bool {
    let name = theme_name(lang, theme);
    let label = i18n::fmt(lang, Key::NamedTheme, &[name]);
    let response = ui.interact(
        rect,
        ui.id().with(("theme-swatch", theme.name())),
        Sense::click(),
    );
    response.widget_info(|| WidgetInfo::selected(WidgetType::RadioButton, true, active, &label));

    // The preset's own table, without the accent override, so each swatch
    // shows what sets it apart.
    let own = theme::preset_palette(theme, variant);
    let preview = Rect::from_min_size(rect.min, vec2(rect.width(), SWATCH_PREVIEW));
    let radius = CornerRadius::same(metrics::RADIUS_CARD);
    let painter = ui.painter();
    painter.rect_filled(preview, radius, own.surface);
    if active {
        painter.rect_stroke(
            preview.expand(3.0),
            CornerRadius::same(metrics::RADIUS_CARD + 3),
            Stroke::new(2.0, palette.accent),
            StrokeKind::Middle,
        );
    } else {
        let edge = if response.hovered() {
            theme::with_alpha(palette.ink_secondary, 0.6)
        } else {
            palette.hairline
        };
        painter.rect_stroke(preview, radius, Stroke::new(1.0, edge), StrokeKind::Outside);
    }

    // A dot and a line of text, then a slider part filled: the accent's
    // jobs in the real panel.
    let inner = preview.shrink(8.0);
    let top = inner.top() + 4.0;
    painter.circle_filled(pos2(inner.left() + 4.0, top), 4.0, own.accent);
    let text_bar = Rect::from_min_max(
        pos2(inner.left() + 13.0, top - 2.0),
        pos2(inner.right(), top + 2.0),
    );
    // Mixed down to a solid colour rather than drawn translucent, so the
    // bar's anti-aliased edges cannot overlap into a darker seam.
    painter.rect_filled(
        text_bar,
        CornerRadius::same(2),
        own.surface.lerp_to_gamma(own.ink_secondary, 0.6),
    );
    let rail = Rect::from_min_max(
        pos2(inner.left(), inner.bottom() - 4.0),
        inner.right_bottom(),
    );
    painter.rect_filled(rail, CornerRadius::same(2), own.track);
    let filled = Rect::from_min_max(
        rail.min,
        pos2(rail.left() + rail.width() * 0.6, rail.bottom()),
    );
    painter.rect_filled(filled, CornerRadius::same(2), own.accent);

    let ink = if active || response.hovered() {
        palette.ink_primary
    } else {
        palette.ink_secondary
    };
    let name = line(ui, name, metrics::TYPE_CAPTION, ink, rect.width());
    draw_centered(
        ui.painter(),
        name,
        pos2(rect.center().x, preview.bottom() + 5.0 + 7.0),
    );

    // Outside the active ring, and around the name too, so the two never
    // read as one.
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect.expand(5.0),
            CornerRadius::same(metrics::RADIUS_CARD + 5),
            Stroke::new(1.5, palette.accent),
            StrokeKind::Outside,
        );
    }

    response.on_hover_text(label).clicked()
}

/// What a preset is called.
fn theme_name(lang: Lang, theme: ThemeId) -> &'static str {
    i18n::tr(
        lang,
        match theme {
            ThemeId::Violet => Key::ThemeViolet,
            ThemeId::Midnight => Key::ThemeMidnight,
            ThemeId::Graphite => Key::ThemeGraphite,
            ThemeId::Sakura => Key::ThemeSakura,
            ThemeId::Ember => Key::ThemeEmber,
            ThemeId::Forest => Key::ThemeForest,
        },
    )
}

/// What the picker calls an accent choice.
fn accent_name(lang: Lang, choice: Option<AccentId>) -> &'static str {
    i18n::tr(
        lang,
        match choice {
            None => Key::ThemeDefault,
            Some(AccentId::Violet) => Key::AccentViolet,
            Some(AccentId::Cyan) => Key::AccentCyan,
            Some(AccentId::Mint) => Key::AccentMint,
            Some(AccentId::Orange) => Key::AccentOrange,
            Some(AccentId::Rose) => Key::AccentRose,
            Some(AccentId::Gold) => Key::AccentGold,
            Some(AccentId::Sky) => Key::AccentSky,
        },
    )
}

/// One accent choice: a dot in that accent, or for "Theme default" a dot
/// quartered in four of them, ringed while it is the one in effect.
fn accent_dot(
    ui: &mut Ui,
    (lang, palette): (Lang, &Palette),
    rect: Rect,
    (choice, variant): (Option<AccentId>, Variant),
    active: bool,
) -> Response {
    let label = match choice {
        Some(_) => i18n::fmt(lang, Key::NamedAccent, &[accent_name(lang, choice)]),
        None => i18n::tr(lang, Key::ThemeDefaultAccent).to_owned(),
    };
    let key = choice.map(AccentId::index);
    let response = ui.interact(rect, ui.id().with(("accent", key)), Sense::click());
    response.widget_info(|| WidgetInfo::selected(WidgetType::RadioButton, true, active, &label));

    let center = rect.center();
    let painter = ui.painter();
    match choice {
        Some(accent) => {
            painter.circle_filled(center, 9.0, theme::accent_colour(accent, variant));
        }
        None => {
            let quarters = [
                AccentId::Violet,
                AccentId::Cyan,
                AccentId::Orange,
                AccentId::Mint,
            ];
            let quarter = std::f32::consts::FRAC_PI_2;
            for (i, accent) in quarters.into_iter().enumerate() {
                let from = -quarter + i as f32 * quarter;
                let mut points = vec![center];
                points.extend(arc(center, 9.0, from, from + quarter));
                painter.add(Shape::convex_polygon(
                    points,
                    theme::accent_colour(accent, variant),
                    Stroke::NONE,
                ));
            }
        }
    }

    if active {
        painter.circle_stroke(center, 14.0, Stroke::new(2.0, palette.ink_primary));
    } else if response.hovered() {
        painter.circle_stroke(
            center,
            13.5,
            Stroke::new(1.0, theme::with_alpha(palette.ink_secondary, 0.6)),
        );
    }
    if response.has_focus() {
        painter.circle_stroke(center, 17.0, Stroke::new(1.5, palette.accent));
    }

    response.on_hover_text(label)
}

/// "Follow Windows light/dark" and, under it, the variant to use when not
/// following. The pair is the old System/Light/Dark choice split the way the
/// design asks: turning the switch off keeps whichever variant is showing.
fn draw_variant_rows(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, card: Rect) {
    let follow = Rect::from_min_size(card.min, vec2(card.width(), FOLLOW_ROW));
    let pad = metrics::SPACE_CARD_PAD;
    let lang = state.lang();
    let text_width = follow.width() - 2.0 * pad - metrics::SWITCH_WIDTH - 12.0;
    let follow_windows = i18n::tr(lang, Key::FollowWindowsTheme);
    let title = line(
        ui,
        follow_windows,
        metrics::TYPE_BODY,
        palette.ink_primary,
        text_width,
    );
    let note = line(
        ui,
        i18n::tr(lang, Key::FollowWindowsThemeHint),
        metrics::TYPE_CAPTION,
        palette.ink_secondary,
        text_width,
    );
    let block = title.size().y + 2.0 + note.size().y;
    let top = follow.center().y - block / 2.0;
    let title_height = title.size().y;
    ui.painter()
        .galley(pos2(follow.left() + pad, top), title, Color32::PLACEHOLDER);
    ui.painter().galley(
        pos2(follow.left() + pad, top + title_height + 2.0),
        note,
        Color32::PLACEHOLDER,
    );

    let mode = state.shared.appearance.mode();
    let following = mode == ThemeMode::System;
    let rect = Rect::from_min_size(
        pos2(
            follow.right() - pad - metrics::SWITCH_WIDTH,
            follow.center().y - metrics::SWITCH_HEIGHT / 2.0,
        ),
        vec2(metrics::SWITCH_WIDTH, metrics::SWITCH_HEIGHT),
    );
    if switch(
        ui,
        palette,
        rect,
        "follow-windows",
        follow_windows,
        following,
    )
    .clicked()
    {
        let mode = if following {
            match state.shared.appearance.variant() {
                Variant::Light => ThemeMode::Light,
                Variant::Dark => ThemeMode::Dark,
            }
        } else {
            ThemeMode::System
        };
        state.set_theme_mode(mode);
    }

    let row = Rect::from_min_max(pos2(card.left(), follow.bottom()), card.max);
    let ink = if following {
        palette.ink_disabled
    } else {
        palette.ink_primary
    };
    let label = line(
        ui,
        i18n::tr(lang, Key::ThemeVariant),
        metrics::TYPE_BODY,
        ink,
        100.0,
    );
    draw_left(ui.painter(), label, row.left() + pad, row.center().y);
    let showing = state.shared.appearance.variant();
    let options = [
        (i18n::tr(lang, Key::ThemeLight), showing == Variant::Light),
        (i18n::tr(lang, Key::ThemeDark), showing == Variant::Dark),
    ];
    match segmented(
        ui,
        palette,
        row.right() - pad,
        row.center().y,
        "variant",
        &options,
        !following,
    ) {
        Some(0) => state.set_theme_mode(ThemeMode::Light),
        Some(_) => state.set_theme_mode(ThemeMode::Dark),
        None => {}
    }
}

fn draw_opacity_row(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, row: Rect) {
    let y = row.center().y;
    let lang = state.lang();
    let opacity = i18n::tr(lang, Key::Opacity);
    let enabled = !state.opaque_mode;
    let (ink, quiet) = if enabled {
        (palette.ink_primary, palette.ink_secondary)
    } else {
        (palette.ink_disabled, palette.ink_disabled)
    };
    let label = line(ui, opacity, metrics::TYPE_BODY, ink, 100.0);
    let label_rect = draw_left(ui.painter(), label, row.left() + metrics::SPACE_CARD_PAD, y);

    let readout = line(
        ui,
        &i18n::percent(lang, state.opacity),
        metrics::TYPE_LABEL,
        quiet,
        40.0,
    );
    draw_right(
        ui.painter(),
        readout,
        row.right() - metrics::SPACE_CARD_PAD,
        y,
    );

    let half = metrics::SLIDER_KNOB / 2.0;
    let rail = Rect::from_min_max(
        pos2(label_rect.right() + 12.0, y - half),
        pos2(
            row.right() - metrics::SPACE_CARD_PAD - 30.0 - 12.0,
            y + half,
        ),
    );
    let spec = SliderSpec {
        label: opacity,
        value: state.opacity,
        range: MIN_OPACITY..=1.0,
        fill: palette.accent,
        enabled,
    };
    if let Some(opacity) = slider(ui, palette, rail, "opacity", spec) {
        state.set_opacity(opacity);
    }
}

// --------------------------------------------------------- language view

/// The settings view's way into the language view: the language the panel
/// is drawn in, beside a forward arrow. Returns whether it was activated.
fn language_nav_row(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, row: Rect) -> bool {
    let lang = state.lang();
    let summary = lang.native_name();

    let hit = row.shrink2(vec2(4.0, 3.0));
    let response = ui.interact(hit, ui.id().with("language-nav"), Sense::click());
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    if std::mem::take(&mut state.focus_language_row) {
        response.request_focus();
        response.scroll_to_me(None);
    }
    describe(
        &response,
        WidgetType::Button,
        &i18n::fmt(lang, Key::LanguageWithName, &[summary]),
    );
    if response.hovered() {
        ui.painter()
            .rect_filled(hit, control_radius(), palette.fill_hover);
    }

    let y = row.center().y;
    let text = line(
        ui,
        i18n::tr(lang, Key::LanguageTitle),
        metrics::TYPE_BODY,
        palette.ink_primary,
        160.0,
    );
    draw_left(ui.painter(), text, row.left() + metrics::SPACE_CARD_PAD, y);
    let chevron = square(pos2(row.right() - metrics::SPACE_CARD_PAD - 6.0, y), 12.0);
    paint_forward(ui.painter(), chevron, palette.ink_secondary);
    let text = line(
        ui,
        summary,
        metrics::TYPE_LABEL,
        palette.ink_secondary,
        120.0,
    );
    draw_right(ui.painter(), text, chevron.left() - 6.0, y);

    focus_ring(ui, palette, &response, control_radius());
    response.clicked()
}

/// Height of one language in the list, and of "same as Windows", which
/// says what it means under its name.
const LANGUAGE_ROW: f32 = 36.0;
const LANGUAGE_SYSTEM_ROW: f32 = 50.0;

/// One choice in the language list: a tick for the one in effect, its name,
/// and for "same as Windows" a line on what that means and, at the right,
/// the language it stands for.
fn language_entry(
    ui: &mut Ui,
    palette: &Palette,
    rect: Rect,
    id: impl std::hash::Hash + std::fmt::Debug,
    (label, note, aside): (&str, Option<&str>, Option<&str>),
    chosen: bool,
) -> Response {
    let response = ui.interact(rect, ui.id().with(id), Sense::click());
    response.widget_info(|| WidgetInfo::selected(WidgetType::RadioButton, true, chosen, label));
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    if response.is_pointer_button_down_on() {
        ui.painter()
            .rect_filled(rect, control_radius(), palette.fill_pressed);
    } else if response.hovered() {
        ui.painter()
            .rect_filled(rect, control_radius(), palette.fill_hover);
    }
    let y = rect.center().y;
    if chosen {
        paint_check(
            ui.painter(),
            square(pos2(rect.left() + 8.0 + 6.0, y), 12.0),
            palette.accent,
        );
    }

    let left = rect.left() + 8.0 + 12.0 + 8.0;
    let mut right = rect.right() - 8.0;
    if let Some(aside) = aside {
        let text = line(ui, aside, metrics::TYPE_LABEL, palette.ink_secondary, 120.0);
        right = draw_right(ui.painter(), text, right, y).left() - 12.0;
    }
    let title = line(
        ui,
        label,
        metrics::TYPE_BODY,
        palette.ink_primary,
        right - left,
    );
    match note {
        Some(note) => {
            let note = line(
                ui,
                note,
                metrics::TYPE_CAPTION,
                palette.ink_secondary,
                right - left,
            );
            let title_height = title.size().y;
            let top = y - (title_height + 2.0 + note.size().y) / 2.0;
            ui.painter()
                .galley(pos2(left, top), title, Color32::PLACEHOLDER);
            ui.painter().galley(
                pos2(left, top + title_height + 2.0),
                note,
                Color32::PLACEHOLDER,
            );
        }
        None => {
            draw_left(ui.painter(), title, left, y);
        }
    }
    focus_ring(ui, palette, &response, control_radius());
    response
}

/// The language choices: the Windows display language first, naming the
/// language it stands for, then each language by its own name. A choice
/// applies at once.
fn draw_language_view(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, panel: Rect) {
    let bar = Rect::from_min_size(panel.min, vec2(panel.width(), metrics::TITLE_BAR));
    let lang = state.lang();
    let title = i18n::tr(lang, Key::LanguageTitle);
    draw_back_title(ui, state, palette, bar, title, View::Settings);

    let left = panel.left() + 10.0;
    let right = panel.right() - 10.0;
    let top = bar.bottom() + 10.0;
    let height = |choice| {
        if choice == Language::System {
            LANGUAGE_SYSTEM_ROW
        } else {
            LANGUAGE_ROW
        }
    };
    let total: f32 = Language::ALL.into_iter().map(height).sum();
    let card = Rect::from_min_max(pos2(left, top), pos2(right, top + total));
    paint_rows_card(ui, palette, state, card, 1, total);

    let current = state.shared.language();
    let system = state.shared.system_lang();
    let mut picked = None;
    let mut row_top = card.top();
    for (index, choice) in Language::ALL.into_iter().enumerate() {
        let row = Rect::from_min_size(
            pos2(card.left(), row_top),
            vec2(card.width(), height(choice)),
        );
        row_top = row.bottom();
        if index > 0 {
            hline(
                ui.painter(),
                palette,
                card.left() + 12.0,
                card.right() - 12.0,
                row.top() - 0.5,
            );
        }
        let text = match choice {
            Language::System => (
                i18n::tr(lang, Key::LanguageSystem),
                Some(i18n::tr(lang, Key::LanguageSystemHint)),
                Some(system.native_name()),
            ),
            other => (Lang::resolve(other, system).native_name(), None, None),
        };
        let chosen = choice == current;
        let entry = row.shrink2(vec2(4.0, 4.0));
        if language_entry(ui, palette, entry, ("language", index), text, chosen).clicked()
            && !chosen
        {
            picked = Some(choice);
        }
    }
    if let Some(choice) = picked {
        state.set_language(choice);
    }

    let footer = Rect::from_min_max(
        pos2(panel.left(), panel.bottom() - metrics::FOOTER),
        panel.max,
    );
    let applies = i18n::tr(state.lang(), Key::AppearanceAppliesNow);
    draw_footer(ui, palette, footer, applies, "", true);
}

// --------------------------------------------------------- profiles view

/// The settings view's way into the profiles view: how many levels are
/// saved, beside a forward arrow. Returns whether it was activated.
fn profiles_nav_row(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, row: Rect) -> bool {
    let lang = state.lang();
    let saved = state
        .snapshot
        .as_ref()
        .map_or(0, |snapshot| snapshot.stored_entries.len());
    let summary = if saved == 0 {
        i18n::tr(lang, Key::ProfilesNoneSaved).to_owned()
    } else {
        let keys = (Key::ProfilesSavedCountOne, Key::ProfilesSavedCountMany);
        i18n::count(lang, keys, saved)
    };

    let hit = row.shrink2(vec2(4.0, 3.0));
    let response = ui.interact(hit, ui.id().with("profiles-nav"), Sense::click());
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    if std::mem::take(&mut state.focus_profiles_row) {
        response.request_focus();
    }
    describe(
        &response,
        WidgetType::Button,
        &i18n::fmt(lang, Key::ProfilesWithSummary, &[&summary]),
    );
    if response.hovered() {
        ui.painter()
            .rect_filled(hit, control_radius(), palette.fill_hover);
    }

    let y = row.center().y;
    let text = line(
        ui,
        i18n::tr(lang, Key::ProfilesTitle),
        metrics::TYPE_BODY,
        palette.ink_primary,
        160.0,
    );
    draw_left(ui.painter(), text, row.left() + metrics::SPACE_CARD_PAD, y);
    let chevron = square(pos2(row.right() - metrics::SPACE_CARD_PAD - 6.0, y), 12.0);
    paint_forward(ui.painter(), chevron, palette.ink_secondary);
    let text = line(
        ui,
        &summary,
        metrics::TYPE_LABEL,
        palette.ink_secondary,
        120.0,
    );
    draw_right(ui.painter(), text, chevron.left() - 6.0, y);

    focus_ring(ui, palette, &response, control_radius());
    response.clicked()
}

/// How much weight a text button carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    /// The ordinary quiet face.
    Quiet,
    /// The one action a view is for, in the accent.
    Accent,
    /// An action that removes something.
    Danger,
}

/// A text button 26 tall, laid out leftwards from `right`, in a `tone`. A
/// disabled one is drawn in the disabled ink and cannot be focused.
fn action_button(
    ui: &mut Ui,
    palette: &Palette,
    (right, center_y): (f32, f32),
    id: impl std::hash::Hash + std::fmt::Debug,
    (label, name): (&str, &str),
    tone: Tone,
    enabled: bool,
) -> Response {
    let ink = match (enabled, tone) {
        (false, _) => palette.ink_disabled,
        (true, Tone::Quiet) => palette.ink_primary,
        (true, Tone::Accent) => palette.on_accent,
        (true, Tone::Danger) => palette.danger,
    };
    let galley = line(ui, label, metrics::TYPE_LABEL, ink, 200.0);
    let size = vec2(galley.size().x + 20.0, 26.0);
    let rect = Rect::from_min_size(pos2(right - size.x, center_y - size.y / 2.0), size);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let response = ui.interact(rect, ui.id().with(id), sense);
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, enabled, name));

    let active = enabled && (response.hovered() || response.is_pointer_button_down_on());
    let fill = match (enabled, tone) {
        (false, _) => palette.fill_hover,
        (true, Tone::Quiet) if active => palette.fill_pressed,
        (true, Tone::Quiet) => palette.fill_hover,
        (true, Tone::Accent) if active => palette.accent.lerp_to_gamma(palette.on_accent, 0.14),
        (true, Tone::Accent) => palette.accent,
        (true, Tone::Danger) if active => theme::with_alpha(palette.danger, 0.24),
        (true, Tone::Danger) => palette.danger_tint(),
    };
    ui.painter().rect_filled(rect, control_radius(), fill);
    draw_centered(ui.painter(), galley, rect.center());
    focus_ring(ui, palette, &response, control_radius());
    response
}

/// A minus or a plus, for the cleanup stepper.
fn paint_step(painter: &Painter, rect: Rect, color: Color32, plus: bool) {
    let stroke = grid_stroke(rect, 1.8, color);
    painter.line_segment([grid(rect, 4.5, 10.0), grid(rect, 15.5, 10.0)], stroke);
    if plus {
        painter.line_segment([grid(rect, 10.0, 4.5), grid(rect, 10.0, 15.5)], stroke);
    }
}

/// One end of the cleanup stepper. At the end of the range it is drawn in
/// the disabled ink and cannot be focused.
fn step_button(
    ui: &mut Ui,
    palette: &Palette,
    rect: Rect,
    (label, plus): (&str, bool),
    enabled: bool,
) -> bool {
    if !enabled {
        paint_step(
            ui.painter(),
            square(rect.center(), 12.0),
            palette.ink_disabled,
            plus,
        );
        return false;
    }
    icon_button(
        ui,
        palette,
        rect,
        ("cleanup-step", plus),
        label,
        |p, r, c| {
            paint_step(p, r, c, plus);
        },
    )
    .clicked()
}

/// Export, import and cleanup of the saved levels.
fn draw_profiles_view(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, panel: Rect) {
    let bar = Rect::from_min_size(panel.min, vec2(panel.width(), metrics::TITLE_BAR));
    let lang = state.lang();
    let title = i18n::tr(lang, Key::ProfilesTitle);
    draw_back_title(ui, state, palette, bar, title, View::Settings);

    let left = panel.left() + 10.0;
    let right = panel.right() - 10.0;
    let busy = state.transfer.busy;

    // Back up and restore.
    let back_up = i18n::tr(lang, Key::BackUpAndRestore);
    let y = section_label(ui, palette, left, bar.bottom(), back_up);
    let card = Rect::from_min_max(pos2(left, y), pos2(right, y + 120.0));
    paint_card(ui, palette, state, card, 3);
    let rows = card_rows(card, 3);
    let button_at = |row: Rect| (row.right() - metrics::SPACE_CARD_PAD, row.center().y);

    let label = i18n::tr(
        lang,
        if busy == Some(Busy::Exporting) {
            Key::Exporting
        } else {
            Key::ExportButton
        },
    );
    let export = action_button(
        ui,
        palette,
        button_at(rows[0]),
        "export",
        (label, i18n::tr(lang, Key::ExportProfiles)),
        Tone::Quiet,
        busy.is_none(),
    );
    let save_to_file = i18n::tr(lang, Key::SaveToFile);
    row_label(
        ui,
        rows[0],
        save_to_file,
        palette.ink_primary,
        export.rect.left(),
    );
    if export.clicked() {
        let tx = state.tx.clone();
        let owner = Arc::clone(&state.owner_window);
        state.transfer.start_export(tx, owner, ui.ctx().clone());
    }

    let include = state.transfer.include_settings;
    if setting_switch(
        ui,
        palette,
        rows[1],
        "include-settings",
        i18n::tr(lang, Key::IncludeSettings),
        include,
    ) {
        state.transfer.include_settings = !include;
    }

    let label = i18n::tr(
        lang,
        if busy == Some(Busy::Opening) {
            Key::Opening
        } else {
            Key::ImportButton
        },
    );
    let import = action_button(
        ui,
        palette,
        button_at(rows[2]),
        "import",
        (label, i18n::tr(lang, Key::ImportProfiles)),
        Tone::Quiet,
        busy.is_none(),
    );
    let load_from_file = i18n::tr(lang, Key::LoadFromFile);
    row_label(
        ui,
        rows[2],
        load_from_file,
        palette.ink_primary,
        import.rect.left(),
    );
    if import.clicked() {
        let tx = state.tx.clone();
        let owner = Arc::clone(&state.owner_window);
        state.transfer.start_import(tx, owner, ui.ctx().clone());
    }

    // What the last export or import did; the space is kept either way so
    // the cleanup below never jumps.
    let status = Rect::from_min_max(
        pos2(left, card.bottom() + 4.0),
        pos2(right, card.bottom() + 4.0 + STATUS_LINE),
    );
    if let Some(text) = &state.transfer.status {
        draw_transfer_status(ui, (lang, palette), status, text);
    }

    // Clean up.
    let clean_up = i18n::tr(lang, Key::CleanUpSection);
    let y = section_label(ui, palette, left, status.bottom() + 8.0, clean_up);
    let card = Rect::from_min_max(pos2(left, y), pos2(right, y + 80.0));
    paint_card(ui, palette, state, card, 2);
    draw_cleanup(ui, state, palette, &card_rows(card, 2));
    let note = paragraph(
        ui,
        i18n::tr(lang, Key::CleanupNote),
        metrics::TYPE_LABEL,
        palette.ink_secondary,
        card.width() - 8.0,
    );
    ui.painter().galley(
        pos2(left + 4.0, card.bottom() + 8.0),
        note,
        Color32::PLACEHOLDER,
    );

    let footer = Rect::from_min_max(
        pos2(panel.left(), panel.bottom() - metrics::FOOTER),
        panel.max,
    );
    let summary = state
        .snapshot
        .as_ref()
        .map_or_else(String::new, |snapshot| {
            match snapshot.stored_entries.len() {
                0 => i18n::tr(lang, Key::NoSavedLevelsYet).to_owned(),
                entries => {
                    let levels = (Key::StoredLevelsOne, Key::StoredLevelsMany);
                    let devices = (Key::StoredDevicesOne, Key::StoredDevicesMany);
                    i18n::fmt(
                        lang,
                        Key::StoredSummary,
                        &[
                            &i18n::count(lang, levels, entries),
                            &i18n::count(lang, devices, snapshot.stored_devices),
                        ],
                    )
                }
            }
        });
    draw_footer(ui, palette, footer, &summary, "", true);
}

/// Height of the line that says what the last export or import did.
/// Room for two lines: a report naming a file or several counts can run
/// past one, and the cleanup below never moves whichever it is.
const STATUS_LINE: f32 = 36.0;

/// A row's text at its left, in `ink`, cut short of `right`, where the row's
/// control begins.
fn row_label(ui: &Ui, row: Rect, text: &str, ink: Color32, right: f32) {
    let left = row.left() + metrics::SPACE_CARD_PAD;
    let text = line(ui, text, metrics::TYPE_BODY, ink, right - 12.0 - left);
    draw_left(
        ui.painter(),
        text,
        row.left() + metrics::SPACE_CARD_PAD,
        row.center().y,
    );
}

/// A tick and what was done, or a warning and what went wrong.
fn draw_transfer_status(
    ui: &mut Ui,
    (lang, palette): (Lang, &Palette),
    rect: Rect,
    status: &transfer::Status,
) {
    let (text, ink, alert) = match status {
        transfer::Status::Done(message) => (message.text(lang), palette.ink_secondary, false),
        transfer::Status::Failed(message) => (message.text(lang), palette.danger, true),
    };
    // The mark sits beside the first line; a second one wraps under the
    // text.
    let top = rect.top() + 4.0;
    let glyph = Rect::from_min_size(pos2(rect.left() + 4.0, top), Vec2::splat(14.0));
    if alert {
        paint_ringed_mark(ui.painter(), glyph, ink, true);
    } else {
        paint_check(ui.painter(), glyph, palette.accent);
    }
    let galley = lines(
        ui,
        &text,
        (metrics::TYPE_LABEL, ink),
        rect.right() - glyph.right() - 10.0,
        2,
    );
    let shown = Rect::from_min_size(pos2(glyph.right() + 6.0, top - 1.0), galley.size());
    ui.painter().galley(shown.min, galley, Color32::PLACEHOLDER);
    // The whole text, in case it had to be cut short.
    ui.interact(shown, ui.id().with("transfer-status"), Sense::hover())
        .on_hover_text(text.as_str());
}

/// The cleanup age with its stepper, then what a cleanup would remove now,
/// or the question that confirms it.
fn draw_cleanup(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, rows: &[Rect]) {
    let saved_days = state.prune_after_days();
    let days = state.cleanup_confirm.unwrap_or(saved_days);
    let pad = metrics::SPACE_CARD_PAD;
    let lang = state.lang();
    let entries = |one, many, n| i18n::count(lang, (one, many), n);

    // The stepper: minus, the age, plus, from the right.
    let y = rows[0].center().y;
    let size = metrics::ROW_BUTTON;
    let plus = Rect::from_min_size(
        pos2(rows[0].right() - pad - size, y - size / 2.0),
        Vec2::splat(size),
    );
    let value = Rect::from_min_max(
        pos2(plus.left() - CLEANUP_VALUE, plus.top()),
        pos2(plus.left(), plus.bottom()),
    );
    let minus = plus.translate(vec2(-(CLEANUP_VALUE + size), 0.0));
    let longer = transfer::cleanup_step(days, true);
    let shorter = transfer::cleanup_step(days, false);
    if step_button(
        ui,
        palette,
        plus,
        (i18n::tr(lang, Key::CleanupKeepLonger), true),
        longer.is_some(),
    ) {
        if let Some(next) = longer {
            state.choose_cleanup_age(next);
        }
    }
    if step_button(
        ui,
        palette,
        minus,
        (i18n::tr(lang, Key::CleanupRemoveSooner), false),
        shorter.is_some(),
    ) {
        if let Some(next) = shorter {
            state.choose_cleanup_age(next);
        }
    }
    let shown = line(
        ui,
        &transfer::cleanup_label(lang, days),
        metrics::TYPE_LABEL,
        palette.ink_primary,
        CLEANUP_VALUE,
    );
    draw_centered(ui.painter(), shown, value.center());
    let label = line(
        ui,
        i18n::tr(lang, Key::CleanupRemoveAfter),
        metrics::TYPE_BODY,
        palette.ink_primary,
        minus.left() - 8.0 - (rows[0].left() + pad),
    );
    draw_left(ui.painter(), label, rows[0].left() + pad, y);

    // What a cleanup would remove, or the question.
    let row = rows[1];
    let y = row.center().y;
    let at = (row.right() - pad, y);
    let text_left = row.left() + pad;
    let (text, ink, button_left) = if let Some(confirm) = state.cleanup_confirm {
        let stale = state.stale_entries(confirm);
        let remove = action_button(
            ui,
            palette,
            at,
            "cleanup-remove",
            (
                i18n::tr(lang, Key::Remove),
                &entries(Key::RemoveEntriesOne, Key::RemoveEntriesMany, stale),
            ),
            Tone::Danger,
            true,
        );
        let cancel = action_button(
            ui,
            palette,
            (remove.rect.left() - 6.0, y),
            "cleanup-cancel",
            (
                i18n::tr(lang, Key::Cancel),
                i18n::tr(lang, Key::KeepTheEntries),
            ),
            Tone::Quiet,
            true,
        );
        if remove.clicked() {
            state.cleanup_confirm = None;
            state.apply_cleanup_age(confirm);
        } else if cancel.clicked() {
            state.cleanup_confirm = None;
        }
        let text = entries(
            Key::RemoveEntriesQuestionOne,
            Key::RemoveEntriesQuestionMany,
            stale,
        );
        (text, palette.ink_primary, cancel.rect.left())
    } else if days == 0 {
        (
            i18n::tr(lang, Key::SavedLevelsKeptForever).to_owned(),
            palette.ink_secondary,
            row.right(),
        )
    } else {
        let stale = state.stale_entries(days);
        let clean = action_button(
            ui,
            palette,
            at,
            "cleanup-now",
            (
                i18n::tr(lang, Key::CleanUpNow),
                i18n::tr(lang, Key::CleanUpNow),
            ),
            Tone::Quiet,
            stale > 0,
        );
        if clean.clicked() {
            state.cleanup_confirm = Some(days);
        }
        let text = if stale == 0 {
            i18n::tr(lang, Key::NothingToRemove).to_owned()
        } else {
            entries(Key::EntriesToRemoveOne, Key::EntriesToRemoveMany, stale)
        };
        let ink = if stale == 0 {
            palette.ink_secondary
        } else {
            palette.ink_primary
        };
        (text, ink, clean.rect.left())
    };
    let text = line(
        ui,
        &text,
        metrics::TYPE_LABEL,
        ink,
        button_left - 8.0 - text_left,
    );
    draw_left(ui.painter(), text, text_left, y);
}

/// Width of the cleanup age between its minus and its plus.
const CLEANUP_VALUE: f32 = 60.0;

// ---------------------------------------------------------- import view

/// What an import would do, and how to do it: merge or replace, with or
/// without the file's settings. Confirmed or cancelled from here.
fn draw_import_view(ui: &mut Ui, state: &mut OverlayState, palette: &Palette, panel: Rect) {
    let bar = Rect::from_min_size(panel.min, vec2(panel.width(), metrics::TITLE_BAR));
    let lang = state.lang();
    let title = i18n::tr(lang, Key::ImportProfiles);
    draw_back_title(ui, state, palette, bar, title, View::Profiles);
    let Some(pending) = state.transfer.pending.clone() else {
        return;
    };
    let importing = state.transfer.busy == Some(Busy::Importing);
    let left = panel.left() + 10.0;
    let right = panel.right() - 10.0;
    let pad = metrics::SPACE_CARD_PAD;

    let y = section_label(ui, palette, left, bar.bottom(), &pending.file_name);

    // The file's counts, side by side.
    let summary = pending.summary;
    let card = Rect::from_min_max(pos2(left, y), pos2(right, y + IMPORT_STATS));
    paint_card(ui, palette, state, card, 1);
    let noun = |keys: (Key, Key), n: usize| i18n::tr(lang, i18n::pick(lang, keys, n));
    let columns = [
        (
            summary.endpoints,
            noun(
                (Key::ImportColumnDevicesOne, Key::ImportColumnDevicesMany),
                summary.endpoints,
            ),
        ),
        (
            summary.entries,
            noun(
                (Key::ImportColumnEntriesOne, Key::ImportColumnEntriesMany),
                summary.entries,
            ),
        ),
        (
            summary.new_entries,
            noun(
                (Key::ImportColumnNewOne, Key::ImportColumnNewMany),
                summary.new_entries,
            ),
        ),
        (
            summary.replaced_entries,
            noun(
                (Key::ImportColumnReplacedOne, Key::ImportColumnReplacedMany),
                summary.replaced_entries,
            ),
        ),
    ];
    let width = card.width() / columns.len() as f32;
    for (index, (value, label)) in columns.iter().enumerate() {
        let x = card.left() + width * (index as f32 + 0.5);
        let number = line(
            ui,
            &value.to_string(),
            metrics::TYPE_DISPLAY,
            palette.ink_primary,
            width,
        );
        draw_centered(ui.painter(), number, pos2(x, card.top() + 24.0));
        let caption = line(
            ui,
            label,
            metrics::TYPE_CAPTION,
            palette.ink_secondary,
            width,
        );
        draw_centered(ui.painter(), caption, pos2(x, card.top() + 45.0));
        if index > 0 {
            let divider = card.left() + width * index as f32;
            ui.painter().vline(
                divider,
                (card.top() + 14.0)..=(card.bottom() - 14.0),
                Stroke::new(1.0, palette.hairline),
            );
        }
    }

    // How to import it.
    let how = i18n::tr(lang, Key::HowToImport);
    let y = section_label(ui, palette, left, card.bottom() + 12.0, how);
    let card = Rect::from_min_max(pos2(left, y), pos2(right, y + 80.0));
    paint_card(ui, palette, state, card, 2);
    let rows = card_rows(card, 2);
    let replace = pending.mode == ImportMode::Replace;
    let modes = [
        (i18n::tr(lang, Key::Merge), !replace),
        (i18n::tr(lang, Key::Replace), replace),
    ];
    let (_, modes_width) = segment_widths(ui, palette, &modes);
    let modes_left = rows[0].right() - pad - modes_width;
    let picked = segmented(
        ui,
        palette,
        rows[0].right() - pad,
        rows[0].center().y,
        "import-mode",
        &modes,
        !importing,
    );
    if let (Some(index), Some(pending)) = (picked, state.transfer.pending.as_mut()) {
        pending.mode = if index == 0 {
            ImportMode::Merge
        } else {
            ImportMode::Replace
        };
    }
    let (mode_text, mode_ink) = if replace {
        (Key::ReplaceWhatIsSaved, palette.danger)
    } else {
        (Key::AddToWhatIsSaved, palette.ink_primary)
    };
    row_label(ui, rows[0], i18n::tr(lang, mode_text), mode_ink, modes_left);

    let also_settings = i18n::tr(lang, Key::AlsoImportSettings);
    if summary.has_settings {
        let on = pending.import_settings;
        if setting_switch(ui, palette, rows[1], "import-settings", also_settings, on) && !importing
        {
            if let Some(pending) = state.transfer.pending.as_mut() {
                pending.import_settings = !on;
            }
        }
    } else {
        let note = line(
            ui,
            i18n::tr(lang, Key::NotInThisFile),
            metrics::TYPE_LABEL,
            palette.ink_disabled,
            120.0,
        );
        let note = draw_right(
            ui.painter(),
            note,
            rows[1].right() - pad,
            rows[1].center().y,
        );
        row_label(
            ui,
            rows[1],
            also_settings,
            palette.ink_disabled,
            note.left(),
        );
    }

    let mut explanation = i18n::tr(
        lang,
        if replace {
            Key::ReplaceExplanation
        } else {
            Key::MergeExplanation
        },
    )
    .to_owned();
    // Output choices move applications that are playing, so they are named
    // even when no level changes.
    let routes = if replace {
        summary.replace_routes
    } else {
        summary.changed_routes
    };
    // A second sentence of its own, after the first.
    if routes > 0 {
        let moved = (Key::AppsMoveOutputOne, Key::AppsMoveOutputMany);
        explanation.push(' ');
        explanation.push_str(&i18n::count(lang, moved, routes));
    }
    let text = paragraph(
        ui,
        &explanation,
        metrics::TYPE_LABEL,
        palette.ink_secondary,
        card.width() - 8.0,
    );
    ui.painter().galley(
        pos2(left + 4.0, card.bottom() + 8.0),
        text,
        Color32::PLACEHOLDER,
    );

    // Confirm or cancel, at the foot of the panel.
    let y = panel.bottom() - metrics::FOOTER / 2.0 - 6.0;
    let import = i18n::tr(lang, Key::Import);
    let label = if importing {
        i18n::tr(lang, Key::Importing)
    } else {
        import
    };
    let confirm = action_button(
        ui,
        palette,
        (right, y),
        "import-confirm",
        (label, import),
        Tone::Accent,
        !importing,
    );
    let cancel = action_button(
        ui,
        palette,
        (confirm.rect.left() - 6.0, y),
        "import-cancel",
        (
            i18n::tr(lang, Key::Cancel),
            i18n::tr(lang, Key::CancelImport),
        ),
        Tone::Quiet,
        !importing,
    );
    if confirm.clicked() {
        let tx = state.tx.clone();
        state.transfer.confirm_import(&tx);
    } else if cancel.clicked() {
        state.transfer.cancel_import();
        follow_import(state);
    }
}

/// Height of the card with an import's counts.
const IMPORT_STATS: f32 = 64.0;

/// Turns this frame's key presses into a shortcut while the recorder is open.
///
/// Only a key that is not a modifier arrives as a key event, so what is read
/// here is always a complete combination. The Windows key cannot be recorded:
/// the window system does not report it as a modifier.
fn read_recorded_hotkey(ui: &Ui, state: &mut OverlayState) {
    let events = ui.ctx().input(|input| input.events.clone());

    for event in events {
        let egui::Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } = event
        else {
            continue;
        };

        if key == egui::Key::Escape {
            state.cancel_recording();
            return;
        }

        let Some(vk) = hotkey::egui_key_to_vk(key) else {
            if let Some(action) = state.recording.clone() {
                state.notice = Some(Notice {
                    action,
                    text: NoticeText::Fixed(Key::ShortcutKeyNotSupported),
                });
            }
            continue;
        };

        state.store_recorded(HotkeyConfig {
            ctrl: modifiers.ctrl,
            alt: modifiers.alt,
            shift: modifiers.shift,
            win: false,
            key: vk,
        });
        return;
    }
}

/// Takes keyboard focus away from whichever widget holds it, so a focused
/// slider does not act on the keys being recorded.
fn surrender_keyboard_focus(ui: &Ui) {
    if let Some(id) = ui.ctx().memory(|memory| memory.focused()) {
        ui.ctx().memory_mut(|memory| memory.surrender_focus(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_icon::Install;
    use crate::hotkey::FakeRegistrar;

    /// `key` in English, the language every test state is drawn in.
    fn en(key: Key) -> &'static str {
        i18n::tr(Lang::En, key)
    }

    /// The transfer status as the panel shows it, in English.
    fn shown_status(s: &OverlayState) -> Option<transfer::Status<String>> {
        s.transfer
            .status
            .as_ref()
            .map(|status| status.text(Lang::En))
    }
    use crate::test_support::all_roles;
    use crossbeam_channel::unbounded;
    use resonance_core::messages::ShortcutSet;

    /// A state whose shortcut control registers through a stand-in, so the
    /// tests never touch the machine's real hotkey table.
    fn state() -> OverlayState {
        state_with_channel().0
    }

    fn state_with_channel() -> (OverlayState, crossbeam_channel::Receiver<UiCommand>) {
        state_with_registrar(FakeRegistrar::default())
    }

    fn state_with_registrar(
        fake: FakeRegistrar,
    ) -> (OverlayState, crossbeam_channel::Receiver<UiCommand>) {
        let (tx, rx) = unbounded();
        let hotkey = HotkeyControl::with_registrar(ShortcutSet::default(), Box::new(fake));
        hotkey.start();
        let shared = Arc::new(SharedSettings::new(
            false,
            true,
            theme::Appearance::new(ThemeMode::Dark, theme::ThemeId::Violet, None),
        ));
        (OverlayState::new(tx, hotkey, shared), rx)
    }

    fn endpoint(id: &str, name: &str) -> EndpointView {
        EndpointView {
            id: Arc::from(id),
            friendly_name: Arc::from(name),
            state: EndpointState::Active,
            flow: Some(resonance_core::messages::DataFlow::Render),
        }
    }

    fn session(instance: &str, process: &str, endpoint: &str) -> SessionView {
        SessionView {
            instance: Arc::from(instance),
            process: Arc::from(process),
            pid: 0,
            endpoint: Arc::from(endpoint),
            volume: 0.5,
            muted: false,
            state: SessionState::Active,
        }
    }

    fn snapshot(
        endpoints: Vec<EndpointView>,
        default: Option<&str>,
        sessions: Vec<SessionView>,
    ) -> Snapshot {
        Snapshot {
            known_endpoints: endpoints.clone().into(),
            endpoints: endpoints.into(),
            default_endpoint: default.map(Arc::from),
            role_defaults: all_roles(default),
            capture_endpoints: Arc::from(Vec::new()),
            capture_default: None,
            capture_role_defaults: Default::default(),
            role_sequence: 0,
            switch_roles: resonance_core::messages::RoleSet::all(),
            live_sessions: sessions.into(),
            saved: Arc::from(Vec::new()),
            switching_available: true,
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

    #[test]
    fn opacity_is_clamped_into_the_usable_range() {
        let mut s = state();

        s.set_opacity(5.0);
        assert_eq!(s.opacity, 1.0);

        s.set_opacity(-1.0);
        assert_eq!(s.opacity, MIN_OPACITY);
    }

    #[test]
    fn opaque_mode_forces_a_solid_backdrop() {
        let mut s = state();
        s.set_opacity(MIN_OPACITY);
        assert!(s.backdrop_alpha() < 255);

        s.opaque_mode = true;
        assert_eq!(s.backdrop_alpha(), 255);
    }

    #[test]
    fn backdrop_alpha_tracks_opacity_when_transparent() {
        let mut s = state();
        s.set_opacity(1.0);
        assert_eq!(s.backdrop_alpha(), 255);

        s.set_opacity(0.5);
        assert_eq!(s.backdrop_alpha(), 128);
    }

    #[test]
    fn an_opaque_backdrop_is_exactly_the_surface_colour() {
        let mut s = state();
        s.opaque_mode = true;

        // The window is cleared to the palette's surface in opaque mode and
        // the panel is painted over every pixel of it, so the two must agree.
        assert_eq!(s.backdrop_color(), s.palette().surface);
    }

    #[test]
    fn the_backdrop_follows_the_theme() {
        let mut s = state();
        s.opaque_mode = true;
        let dark = s.backdrop_color();

        s.set_theme_mode(ThemeMode::Light);
        assert_ne!(s.backdrop_color(), dark);
    }

    #[test]
    fn picking_a_theme_is_shared_and_sent_to_the_backend() {
        let (s, rx) = state_with_channel();
        s.set_theme_mode(ThemeMode::Light);

        assert_eq!(s.shared.appearance.mode(), ThemeMode::Light);
        assert!(matches!(
            rx.try_recv(),
            Ok(UiCommand::SetThemeMode(ThemeMode::Light))
        ));
    }

    #[test]
    fn switching_to_opaque_mode_asks_for_a_rebuilt_window() {
        let mut s = state();
        assert!(!s.take_restart_request());

        s.restart_requested = true;
        assert!(s.take_restart_request());
        assert!(!s.take_restart_request());
    }

    #[test]
    fn the_window_is_transparent_unless_opaque_mode_is_on() {
        let mut s = state();
        assert_eq!(overlay_viewport(&s).transparent, Some(true));

        s.opaque_mode = true;
        assert_eq!(overlay_viewport(&s).transparent, Some(false));
    }

    #[test]
    fn the_panel_is_the_designed_size_in_both_modes() {
        assert_eq!(window_size(true), vec2(340.0, 420.0));
        assert_eq!(
            window_size(false) - Vec2::splat(PANEL_MARGIN * 2.0),
            vec2(340.0, 420.0)
        );
    }

    #[test]
    fn selection_falls_back_to_the_default_endpoint() {
        let s = state();
        let snap = snapshot(
            vec![endpoint("a", "Speakers"), endpoint("b", "Headphones")],
            Some("b"),
            vec![],
        );

        assert_eq!(s.resolved_selection(&snap).as_deref(), Some("b"));
    }

    #[test]
    fn selection_falls_back_to_the_first_endpoint_without_a_default() {
        let s = state();
        let snap = snapshot(vec![endpoint("a", "Speakers")], None, vec![]);

        assert_eq!(s.resolved_selection(&snap).as_deref(), Some("a"));
    }

    #[test]
    fn an_explicit_selection_wins_while_the_endpoint_exists() {
        let mut s = state();
        s.selected_endpoint = Some(Arc::from("a"));
        let snap = snapshot(
            vec![endpoint("a", "Speakers"), endpoint("b", "Headphones")],
            Some("b"),
            vec![],
        );

        assert_eq!(s.resolved_selection(&snap).as_deref(), Some("a"));
    }

    #[test]
    fn a_selection_of_a_vanished_endpoint_is_dropped() {
        let mut s = state();
        s.selected_endpoint = Some(Arc::from("gone"));
        let snap = snapshot(vec![endpoint("a", "Speakers")], Some("a"), vec![]);

        assert_eq!(s.resolved_selection(&snap).as_deref(), Some("a"));
    }

    #[test]
    fn selection_is_none_when_there_are_no_endpoints() {
        let s = state();
        let snap = snapshot(vec![], None, vec![]);

        assert!(s.resolved_selection(&snap).is_none());
    }

    #[test]
    fn sessions_are_filtered_by_endpoint() {
        let snap = snapshot(
            vec![endpoint("a", "Speakers"), endpoint("b", "Headphones")],
            Some("a"),
            vec![
                session("s1", "spotify.exe", "a"),
                session("s2", "chrome.exe", "b"),
                session("s3", "discord.exe", "a"),
            ],
        );

        let on_a = sessions_for(&snap, &Arc::from("a"));
        let names: Vec<&str> = on_a.iter().map(|s| s.process.as_ref()).collect();
        assert_eq!(names, vec!["spotify.exe", "discord.exe"]);
    }

    #[test]
    fn saved_state_is_read_per_endpoint() {
        let mut snap = snapshot(vec![endpoint("a", "Speakers")], Some("a"), vec![]);
        snap.saved = Arc::from(vec![SavedEntryView {
            endpoint: Arc::from("a"),
            process: Arc::from("spotify.exe"),
            volume: 0.4,
            muted: false,
            locked: false,
            seen_at: None,
        }]);

        assert!(is_saved(&snap, &Arc::from("a"), &Arc::from("spotify.exe")));
        assert!(!is_saved(&snap, &Arc::from("b"), &Arc::from("spotify.exe")));
        assert!(!is_saved(&snap, &Arc::from("a"), &Arc::from("discord.exe")));
    }

    #[test]
    fn the_mark_tells_saved_unsaved_and_unnamed_apart() {
        assert_eq!(saved_mark("spotify.exe", true), SavedMark::Saved);
        assert_eq!(saved_mark("spotify.exe", false), SavedMark::Unsaved);
        assert_eq!(saved_mark("pid:14872", false), SavedMark::NoStableName);
    }

    #[test]
    fn process_keys_read_as_application_names() {
        assert_eq!(display_name(Lang::En, "spotify.exe"), "Spotify");
        assert_eq!(display_name(Lang::En, "Discord.EXE"), "Discord");
        assert_eq!(display_name(Lang::En, "pid:14872"), "Process 14872");
        assert_eq!(display_name(Lang::En, "obs64"), "Obs64");
        assert_eq!(display_name(Lang::En, "çay.exe"), "Çay");
        assert_eq!(initial("Spotify"), "S");
        assert_eq!(initial(""), "?");
    }

    #[test]
    fn device_tabs_use_short_names_and_disambiguate() {
        let all = vec![
            endpoint("1", "Speakers (Realtek(R) Audio)"),
            endpoint("2", "Headset (USB Audio)"),
            endpoint("3", "Speakers (THX Spatial)"),
        ];

        // Two devices share "Speakers": the first keeps it, the second is
        // named by its qualifier.
        assert_eq!(tab_label(&all[0], &all), "Speakers");
        assert_eq!(tab_label(&all[1], &all), "Headset");
        assert_eq!(tab_label(&all[2], &all), "THX Spatial");

        let single = vec![endpoint("1", "Speakers (Realtek(R) Audio)")];
        assert_eq!(tab_label(&single[0], &single), "Speakers");
    }

    #[test]
    fn tabs_that_do_not_fit_overflow_but_keep_the_selection() {
        let widths = [80.0, 80.0, 80.0, 80.0];

        // Everything fits: no overflow.
        assert_eq!(
            visible_tabs(&widths, Some(0), 400.0, 4.0, 30.0),
            vec![0, 1, 2, 3]
        );

        // Only some fit next to the overflow button.
        assert_eq!(
            visible_tabs(&widths, Some(0), 300.0, 4.0, 30.0),
            vec![0, 1, 2]
        );

        // A selection past the cut takes the last visible place.
        assert_eq!(
            visible_tabs(&widths, Some(3), 300.0, 4.0, 30.0),
            vec![0, 1, 3]
        );
    }

    #[test]
    fn the_footer_counts_saved_applications() {
        assert_eq!(
            footer_summary(Lang::En, (4, 2, 3), "Speakers"),
            "2 of 4 saved on Speakers"
        );
        assert_eq!(
            footer_summary(Lang::En, (0, 0, 2), "Headset"),
            "2 saved on Headset"
        );
        assert_eq!(
            footer_summary(Lang::En, (0, 0, 0), "Headset"),
            "Nothing saved on Headset"
        );
    }

    fn combo(key: u32) -> HotkeyConfig {
        HotkeyConfig {
            ctrl: true,
            alt: false,
            shift: true,
            win: false,
            key,
        }
    }

    fn to(id: &str) -> ShortcutAction {
        ShortcutAction::SwitchTo(Arc::from(id))
    }

    #[test]
    fn recording_can_be_left_the_way_it_was_entered() {
        let fake = FakeRegistrar::default();
        let (mut s, _rx) = state_with_registrar(fake.clone());
        assert!(s.recording.is_none());

        s.start_recording(ShortcutAction::CycleDevice);
        assert!(s.is_recording(&ShortcutAction::CycleDevice));
        assert!(
            fake.registered().is_empty(),
            "shortcuts are released while recording"
        );

        s.cancel_recording();
        assert!(s.recording.is_none());
        assert_eq!(fake.registered(), vec![HotkeyConfig::default()]);
    }

    #[test]
    fn a_combination_without_a_modifier_is_not_stored() {
        let (mut s, rx) = state_with_channel();
        s.start_recording(ShortcutAction::OpenPanel);

        s.store_recorded(HotkeyConfig {
            ctrl: false,
            alt: false,
            shift: false,
            win: false,
            key: 0x56,
        });

        assert!(s.is_recording(&ShortcutAction::OpenPanel));
        assert_eq!(
            s.notice_for(&ShortcutAction::OpenPanel),
            Some(en(Key::ShortcutModifierRequired).to_owned())
        );
        assert!(rx.try_recv().is_err(), "nothing may be saved");
    }

    #[test]
    fn a_shortcut_the_system_refused_is_reported_without_recording() {
        let fake = FakeRegistrar::default();
        fake.refuse(HotkeyConfig::default());
        let (s, _rx) = state_with_registrar(fake);

        assert_eq!(
            s.notice_for(&ShortcutAction::OpenPanel),
            Some(en(Key::ShortcutInUseByApp).to_owned())
        );
    }

    #[test]
    fn the_recorder_shows_its_own_feedback_while_it_is_open() {
        let fake = FakeRegistrar::default();
        fake.refuse(HotkeyConfig::default());
        let (mut s, _rx) = state_with_registrar(fake);
        s.start_recording(ShortcutAction::OpenPanel);

        assert_eq!(s.notice_for(&ShortcutAction::OpenPanel), None);

        s.notice = Some(Notice {
            action: ShortcutAction::OpenPanel,
            text: NoticeText::Fixed(Key::ShortcutKeyNotSupported),
        });
        assert_eq!(
            s.notice_for(&ShortcutAction::OpenPanel),
            Some(en(Key::ShortcutKeyNotSupported).to_owned())
        );
        assert_eq!(s.notice_for(&ShortcutAction::CycleDevice), None);
    }

    #[test]
    fn a_recorded_device_shortcut_is_registered_and_sent() {
        let fake = FakeRegistrar::default();
        let (mut s, rx) = state_with_registrar(fake.clone());

        s.start_recording(to("a"));
        s.store_recorded(combo(0x31));

        assert!(s.recording.is_none());
        assert_eq!(
            fake.registered(),
            vec![HotkeyConfig::default(), combo(0x31)]
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(UiCommand::SetDeviceHotkey { endpoint, hotkey: Some(c) })
                if &*endpoint == "a" && c == combo(0x31)
        ));
    }

    #[test]
    fn a_combination_another_shortcut_has_is_refused_by_name() {
        let (mut s, rx) = state_with_channel();
        s.set_snapshot(snapshot(
            vec![endpoint("a", "Speakers (Realtek)")],
            Some("a"),
            vec![],
        ));
        s.start_recording(to("a"));
        s.store_recorded(combo(0x31));
        let _ = rx.try_iter().count();

        s.start_recording(ShortcutAction::CycleDevice);
        s.store_recorded(combo(0x31));
        assert_eq!(
            s.notice_for(&ShortcutAction::CycleDevice),
            Some("Already used for Speakers.".to_owned())
        );
        s.store_recorded(HotkeyConfig::default());
        assert_eq!(
            s.notice_for(&ShortcutAction::CycleDevice),
            Some("Already used for the panel.".to_owned())
        );
        assert!(
            s.is_recording(&ShortcutAction::CycleDevice),
            "still listening"
        );
        assert_eq!(rx.try_iter().count(), 0, "nothing was saved");
    }

    #[test]
    fn a_combination_another_app_owns_is_refused_and_the_recorder_stays_open() {
        let fake = FakeRegistrar::default();
        fake.refuse(combo(0x39));
        let (mut s, rx) = state_with_registrar(fake.clone());

        s.start_recording(ShortcutAction::OpenPanel);
        s.store_recorded(combo(0x39));

        assert!(s.is_recording(&ShortcutAction::OpenPanel));
        assert_eq!(
            s.notice_for(&ShortcutAction::OpenPanel),
            Some(en(Key::ShortcutInUseByApp).to_owned())
        );
        assert_eq!(s.hotkey.config(), HotkeyConfig::default());
        assert!(rx.try_recv().is_err());

        s.cancel_recording();
        assert_eq!(
            fake.registered(),
            vec![HotkeyConfig::default()],
            "the old one is back"
        );
    }

    #[test]
    fn clearing_a_shortcut_releases_it_and_tells_the_backend() {
        let fake = FakeRegistrar::default();
        let (mut s, rx) = state_with_registrar(fake.clone());
        s.start_recording(ShortcutAction::CycleDevice);
        s.store_recorded(combo(0x4E));
        let _ = rx.try_iter().count();

        s.clear_shortcut(&ShortcutAction::CycleDevice);

        assert_eq!(fake.registered(), vec![HotkeyConfig::default()]);
        assert!(matches!(rx.try_recv(), Ok(UiCommand::SetCycleHotkey(None))));
        s.clear_shortcut(&ShortcutAction::CycleDevice);
        assert!(rx.try_recv().is_err(), "clearing nothing sends nothing");

        // Clearing one row while another records ends that recording too.
        s.start_recording(to("a"));
        s.clear_shortcut(&ShortcutAction::CycleDevice);
        assert!(s.recording.is_none());
        assert_eq!(fake.registered(), vec![HotkeyConfig::default()]);
    }

    #[test]
    fn startup_and_widget_switches_update_the_shared_settings() {
        let (s, rx) = state_with_channel();

        s.set_autostart(true);
        assert!(s.shared.autostart.load(Ordering::Relaxed));
        assert!(matches!(rx.try_recv(), Ok(UiCommand::SetAutostart(true))));

        s.set_widget_visible(false);
        assert!(!s.shared.widget_visible.load(Ordering::Relaxed));
        assert!(matches!(
            rx.try_recv(),
            Ok(UiCommand::SetWidgetVisible(false))
        ));
    }

    // ----------------------------------------------- headless interaction

    /// Runs the overlay without a window: egui laid out and driven by
    /// synthetic input, the embedded font, a fixed screen.
    struct Headless {
        ctx: egui::Context,
        icons: IconLoader,
    }

    impl Headless {
        fn new() -> Self {
            let ctx = egui::Context::default();
            crate::app::install_embedded_font(&ctx);
            let palette = theme::preset_palette(theme::ThemeId::Violet, theme::Variant::Dark);
            theme::apply_style(&ctx, palette, theme::Variant::Dark);
            Self {
                ctx,
                icons: IconLoader::new(Arc::new(std::sync::Mutex::new(None))),
            }
        }

        /// One frame with `events`; returns the labels of widgets that gained
        /// keyboard focus during it.
        fn frame(&mut self, state: &mut OverlayState, events: Vec<egui::Event>) -> Vec<String> {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, window_size(false))),
                events,
                ..Default::default()
            };
            let icons = &mut self.icons;
            let mut output = self.ctx.run_ui(raw, |ui| draw(ui, state, icons));
            output.textures_delta.clear();
            output
                .platform_output
                .events
                .iter()
                .filter_map(|event| match event {
                    egui::output::OutputEvent::FocusGained(info) => info.label.clone(),
                    _ => None,
                })
                .collect()
        }

        fn press(&mut self, state: &mut OverlayState, key: egui::Key) -> Vec<String> {
            let event = |pressed| egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            };
            let mut gained = self.frame(state, vec![event(true), event(false)]);
            gained.extend(self.frame(state, Vec::new()));
            gained
        }

        fn focused(&self) -> Option<egui::Id> {
            self.ctx.memory(|m| m.focused())
        }

        /// A primary-button click at `at`: move there, press, release.
        fn click(&mut self, state: &mut OverlayState, at: Pos2) {
            let button = |pressed| egui::Event::PointerButton {
                pos: at,
                button: PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            self.frame(state, vec![egui::Event::PointerMoved(at)]);
            self.frame(state, vec![button(true)]);
            self.frame(state, vec![button(false)]);
            self.frame(state, Vec::new());
        }

        /// Tabs until a widget with `label` has focus, or gives up.
        fn tab_to(&mut self, state: &mut OverlayState, label: &str) -> bool {
            for _ in 0..40 {
                if self.press(state, egui::Key::Tab).iter().any(|l| l == label) {
                    return true;
                }
            }
            false
        }
    }

    fn playing(saved: bool) -> (OverlayState, crossbeam_channel::Receiver<UiCommand>) {
        let (mut s, rx) = state_with_channel();
        let mut snap = snapshot(
            vec![endpoint("a", "Speakers")],
            Some("a"),
            vec![
                session("s1", "spotify.exe", "a"),
                session("s2", "discord.exe", "a"),
            ],
        );
        if saved {
            snap.saved = Arc::from(vec![SavedEntryView {
                endpoint: Arc::from("a"),
                process: Arc::from("spotify.exe"),
                volume: 0.5,
                muted: false,
                locked: false,
                seen_at: None,
            }]);
        }
        s.set_snapshot(snap);
        (s, rx)
    }

    #[test]
    fn forget_on_a_live_row_is_reachable_from_the_keyboard() {
        let (mut s, rx) = playing(true);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        assert!(ui.tab_to(&mut s, "Forget saved level"));
        ui.press(&mut s, egui::Key::Enter);

        let forgot = rx.try_iter().any(|command| {
            matches!(
                command,
                UiCommand::ForgetProfileEntry { ref process, .. } if &**process == "spotify.exe"
            )
        });
        assert!(forgot, "Enter on the focused button forgets the entry");
    }

    #[test]
    fn up_and_down_leave_a_slider_without_changing_it() {
        let (mut s, rx) = playing(false);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        assert!(ui.tab_to(&mut s, "Spotify volume"));
        let _ = rx.try_iter().count();

        // Right changes this application's level...
        ui.press(&mut s, egui::Key::ArrowRight);
        assert!(rx.try_iter().any(|command| matches!(
            command,
            UiCommand::SetSessionVolume { ref process, .. } if &**process == "spotify.exe"
        )));

        // ...Down moves focus to the row below and changes nothing, on
        // either slider.
        let slider = ui.focused().expect("the slider has focus");
        ui.press(&mut s, egui::Key::ArrowDown);
        let now = ui.focused().expect("focus stays in the panel");
        assert_ne!(now, slider, "focus left the Spotify slider");
        assert!(
            !rx.try_iter()
                .any(|command| matches!(command, UiCommand::SetSessionVolume { .. })),
            "Down must not change a level"
        );

        // Where it went is the next row's mute button: activating it mutes
        // Discord, the application below.
        ui.press(&mut s, egui::Key::Enter);
        let commands: Vec<UiCommand> = rx.try_iter().collect();
        assert!(commands.iter().any(|command| matches!(
            command,
            UiCommand::SetSessionMute { process, muted: true, .. } if &**process == "discord.exe"
        )));
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, UiCommand::SetSessionVolume { .. })),
            "no level changed on the way"
        );
    }

    #[test]
    fn saved_levels_of_apps_not_playing_are_listed_next_to_live_ones() {
        let mut snap = snapshot(
            vec![endpoint("a", "Speakers"), endpoint("b", "Headset")],
            Some("a"),
            vec![session("s1", "firefox.exe", "a")],
        );
        let entry = |endpoint: &str, process: &str| SavedEntryView {
            endpoint: Arc::from(endpoint),
            process: Arc::from(process),
            volume: 0.3,
            muted: false,
            locked: false,
            seen_at: None,
        };
        // Firefox plays unsaved, so the only Forget on the device is the
        // offline Spotify entry's.
        snap.saved = Arc::from(vec![entry("a", "spotify.exe"), entry("b", "discord.exe")]);

        let endpoint_a: EndpointId = Arc::from("a");
        let sessions = sessions_for(&snap, &endpoint_a);
        let offline = offline_saved(&snap, &endpoint_a, &sessions);
        let names: Vec<&str> = offline.iter().map(|e| &*e.process).collect();
        assert_eq!(names, vec!["spotify.exe"]);

        // And its Forget is reachable while Firefox is playing.
        let (mut s, rx) = state_with_channel();
        s.set_snapshot(snap);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        assert!(ui.tab_to(&mut s, "Forget saved level"));
        ui.press(&mut s, egui::Key::Enter);
        assert!(rx.try_iter().any(|command| matches!(
            command,
            UiCommand::ForgetProfileEntry { ref process, .. } if &**process == "spotify.exe"
        )));
    }

    /// The panel's rect inside the headless window, as `paint_panel` lays
    /// it out in transparent mode.
    fn headless_panel() -> Rect {
        Rect::from_min_size(Pos2::ZERO, window_size(false)).shrink(PANEL_MARGIN)
    }

    fn appearance_state() -> (OverlayState, crossbeam_channel::Receiver<UiCommand>) {
        let (mut s, rx) = state_with_channel();
        s.view = View::Appearance;
        (s, rx)
    }

    #[test]
    fn picking_a_preset_or_accent_is_shared_and_sent_to_the_backend() {
        let (s, rx) = state_with_channel();
        let before = s.palette();

        s.set_theme(ThemeId::Forest);
        assert_eq!(s.shared.appearance.theme(), ThemeId::Forest);
        assert!(matches!(
            rx.try_recv(),
            Ok(UiCommand::SetTheme(ThemeId::Forest))
        ));
        assert_ne!(s.palette(), before, "the panel redraws in the new preset");

        s.set_accent(Some(AccentId::Gold));
        assert_eq!(s.shared.appearance.accent(), Some(AccentId::Gold));
        assert!(matches!(
            rx.try_recv(),
            Ok(UiCommand::SetAccent(Some(AccentId::Gold)))
        ));
        assert_eq!(
            s.palette().accent,
            theme::accent_colour(AccentId::Gold, Variant::Dark)
        );
    }

    #[test]
    fn the_appearance_view_fits_the_panel() {
        let panel = headless_panel();
        let layout = appearance_layout(panel);
        for (i, a) in layout.swatches.iter().enumerate() {
            assert!(panel.contains_rect(*a));
            for b in &layout.swatches[i + 1..] {
                assert!(!a.intersects(*b), "swatches overlap");
            }
        }
        for (i, a) in layout.accents.iter().enumerate() {
            assert!(panel.contains_rect(*a));
            for b in &layout.accents[i + 1..] {
                assert!(!a.intersects(*b), "accent dots overlap");
            }
        }
        assert!(layout.accent_caption > layout.swatches[5].bottom());
        assert!(layout.card.top() > layout.accents[0].bottom());
        assert!(
            layout.card.bottom() <= panel.bottom() - metrics::FOOTER,
            "the card clears the footer"
        );
    }

    #[test]
    fn clicking_a_swatch_sends_the_theme() {
        let (mut s, rx) = appearance_state();
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        let layout = appearance_layout(headless_panel());

        let sakura = ThemeId::ALL
            .iter()
            .position(|theme| *theme == ThemeId::Sakura)
            .expect("Sakura is listed");
        ui.click(&mut s, layout.swatches[sakura].center());

        let commands: Vec<UiCommand> = rx.try_iter().collect();
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, UiCommand::SetTheme(ThemeId::Sakura))),
            "the click picks Sakura"
        );
        assert_eq!(s.shared.appearance.theme(), ThemeId::Sakura);
        assert_eq!(s.view, View::Appearance, "the picker stays open");
    }

    /// Text drawn in one frame.
    fn drawn_texts(ui: &mut Headless, state: &mut OverlayState) -> Vec<String> {
        fn collect(shape: &Shape, out: &mut Vec<String>) {
            match shape {
                Shape::Text(text) => out.push(text.galley.text().to_owned()),
                Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, out)),
                _ => {}
            }
        }
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, window_size(false))),
            ..Default::default()
        };
        let icons = &mut ui.icons;
        let mut output = ui.ctx.run_ui(raw, |egui_ui| draw(egui_ui, state, icons));
        // Text never laid out before adds glyphs to the font atlas.
        output.textures_delta.clear();
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect(&clipped.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn the_accent_caption_names_the_focused_dot() {
        let (mut s, rx) = appearance_state();
        s.set_accent(Some(AccentId::Rose));
        let _ = rx.try_iter().count();
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        assert!(drawn_texts(&mut ui, &mut s).iter().any(|t| t == "Rose"));

        assert!(ui.tab_to(&mut s, "Gold accent"));
        let texts = drawn_texts(&mut ui, &mut s);
        assert!(
            texts.iter().any(|t| t == "Gold"),
            "the focused accent is named"
        );
        assert!(!texts.iter().any(|t| t == "Rose"));
        assert_eq!(rx.try_iter().count(), 0, "naming it applies nothing");
    }

    #[test]
    fn escape_from_the_picker_returns_focus_to_the_theme_row() {
        let (mut s, _rx) = appearance_state();
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        assert!(ui.tab_to(&mut s, "Ember theme"));
        ui.press(&mut s, egui::Key::Enter);
        let gained = ui.press(&mut s, egui::Key::Escape);
        assert_eq!(s.view, View::Settings);
        assert!(
            gained.iter().any(|label| label == "Theme, Ember"),
            "focus lands on the Theme row, got {gained:?}"
        );
    }

    /// Choosing what is already in effect sends nothing, so it neither
    /// dirties the store nor wakes the widget and the tray.
    #[test]
    fn picking_the_active_preset_or_accent_again_sends_nothing() {
        let (mut s, rx) = appearance_state();
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        let layout = appearance_layout(headless_panel());

        // Violet and "Theme default" are the ones in effect.
        ui.click(&mut s, layout.swatches[0].center());
        ui.click(&mut s, layout.accents[0].center());
        s.set_theme_mode(ThemeMode::Dark);
        assert_eq!(rx.try_iter().count(), 0);
    }

    #[test]
    fn clicking_an_accent_dot_overrides_and_theme_default_clears() {
        let (mut s, rx) = appearance_state();
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        let layout = appearance_layout(headless_panel());

        // The first dot is "Theme default"; the accents follow in order.
        let rose = 1 + AccentId::Rose.index();
        ui.click(&mut s, layout.accents[rose].center());
        assert!(rx
            .try_iter()
            .any(|command| matches!(command, UiCommand::SetAccent(Some(AccentId::Rose)))));
        assert_eq!(s.shared.appearance.accent(), Some(AccentId::Rose));

        ui.click(&mut s, layout.accents[0].center());
        assert!(rx
            .try_iter()
            .any(|command| matches!(command, UiCommand::SetAccent(None))));
        assert_eq!(s.shared.appearance.accent(), None);
    }

    #[test]
    fn presets_and_accents_are_reachable_from_the_keyboard() {
        let (mut s, rx) = appearance_state();
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        assert!(ui.tab_to(&mut s, "Ember theme"));
        ui.press(&mut s, egui::Key::Enter);
        assert!(rx
            .try_iter()
            .any(|command| matches!(command, UiCommand::SetTheme(ThemeId::Ember))));

        assert!(ui.tab_to(&mut s, "Sky accent"));
        ui.press(&mut s, egui::Key::Space);
        assert!(rx
            .try_iter()
            .any(|command| matches!(command, UiCommand::SetAccent(Some(AccentId::Sky)))));
    }

    #[test]
    fn the_settings_theme_row_opens_the_picker_and_escape_returns() {
        let (mut s, _rx) = state_with_channel();
        s.view = View::Settings;
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        assert!(ui.tab_to(&mut s, "Theme, Violet"));
        ui.press(&mut s, egui::Key::Enter);
        assert_eq!(s.view, View::Appearance);

        ui.press(&mut s, egui::Key::Escape);
        assert_eq!(s.view, View::Settings);
    }

    #[test]
    fn turning_off_follow_windows_keeps_the_variant_showing() {
        let (mut s, rx) = appearance_state();
        s.set_theme_mode(ThemeMode::System);
        let showing = s.shared.appearance.variant();
        let _ = rx.try_iter().count();
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        assert!(ui.tab_to(&mut s, "Follow Windows light/dark"));
        ui.press(&mut s, egui::Key::Enter);
        let expected = match showing {
            Variant::Light => ThemeMode::Light,
            Variant::Dark => ThemeMode::Dark,
        };
        assert_eq!(s.shared.appearance.mode(), expected);
        assert_eq!(s.shared.appearance.variant(), showing);
        assert!(rx
            .try_iter()
            .any(|command| matches!(command, UiCommand::SetThemeMode(mode) if mode == expected)));

        // With the switch off, Light and Dark pick the variant directly.
        let other = match showing {
            Variant::Light => "Dark",
            Variant::Dark => "Light",
        };
        assert!(ui.tab_to(&mut s, other));
        ui.press(&mut s, egui::Key::Enter);
        assert_ne!(s.shared.appearance.variant(), showing);
    }

    #[test]
    fn light_and_dark_cannot_be_picked_while_following_windows() {
        let (mut s, _rx) = appearance_state();
        s.set_theme_mode(ThemeMode::System);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        assert!(!ui.tab_to(&mut s, "Light"));
        assert!(!ui.tab_to(&mut s, "Dark"));
    }

    fn shortcuts_state() -> (
        OverlayState,
        crossbeam_channel::Receiver<UiCommand>,
        FakeRegistrar,
    ) {
        let fake = FakeRegistrar::default();
        let (mut s, rx) = state_with_registrar(fake.clone());
        let mut snap = snapshot(
            vec![
                endpoint("a", "Speakers (Realtek(R) Audio)"),
                endpoint("b", "Headphones"),
            ],
            Some("a"),
            vec![],
        );
        let mut known = snap.endpoints.to_vec();
        known.push(EndpointView {
            id: Arc::from("z"),
            friendly_name: Arc::from("USB Dock"),
            state: EndpointState::NotPresent,
            flow: Some(resonance_core::messages::DataFlow::Render),
        });
        snap.known_endpoints = known.into();
        s.set_snapshot(snap);
        s.view = View::Shortcuts;
        (s, rx, fake)
    }

    impl Headless {
        /// One key pressed and released with `modifiers` held.
        fn chord(&mut self, state: &mut OverlayState, key: egui::Key, modifiers: egui::Modifiers) {
            let event = |pressed| egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers,
            };
            self.frame(state, vec![event(true), event(false)]);
            self.frame(state, Vec::new());
        }
    }

    const CTRL_SHIFT: egui::Modifiers = egui::Modifiers {
        alt: false,
        ctrl: true,
        shift: true,
        mac_cmd: false,
        command: true,
    };

    #[test]
    fn the_settings_row_opens_the_shortcuts_and_escape_returns_to_it() {
        let (mut s, _rx) = state_with_channel();
        s.view = View::Settings;
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        assert!(ui.tab_to(&mut s, "Shortcuts, Ctrl+Alt+V"));
        ui.press(&mut s, egui::Key::Enter);
        assert_eq!(s.view, View::Shortcuts);

        let gained = ui.press(&mut s, egui::Key::Escape);
        assert_eq!(s.view, View::Settings);
        assert!(
            gained.iter().any(|label| label == "Shortcuts, Ctrl+Alt+V"),
            "focus lands on the Shortcuts row, got {gained:?}"
        );
    }

    #[test]
    fn every_known_device_gets_a_row_present_or_not() {
        let (mut s, _rx, _fake) = shortcuts_state();
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        let texts = drawn_texts(&mut ui, &mut s);

        for expected in [
            "Show or hide",
            "Next device",
            "Speakers",
            "Realtek(R) Audio",
            "Headphones",
            "USB Dock",
            "Not connected",
        ] {
            assert!(
                texts.iter().any(|t| t == expected),
                "{expected} is drawn: {texts:?}"
            );
        }
        // Every row except the panel's can be set from the keyboard.
        for name in [
            "Change shortcut for Show or hide",
            "Set shortcut for Next device",
            "Set shortcut for USB Dock",
        ] {
            assert!(ui.tab_to(&mut s, name), "{name} is reachable");
        }
    }

    #[test]
    fn a_device_shortcut_is_recorded_from_the_keyboard() {
        let (mut s, rx, fake) = shortcuts_state();
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        assert!(ui.tab_to(&mut s, "Set shortcut for Headphones"));
        ui.press(&mut s, egui::Key::Enter);
        assert!(s.is_recording(&to("b")));
        assert!(drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == en(Key::RecordingPrompt)));

        ui.chord(&mut s, egui::Key::Num2, CTRL_SHIFT);

        assert!(s.recording.is_none());
        assert_eq!(s.hotkey.shortcuts().get(&to("b")), Some(combo(0x32)));
        assert!(fake.registered().contains(&combo(0x32)));
        assert!(rx.try_iter().any(|command| matches!(
            command,
            UiCommand::SetDeviceHotkey { ref endpoint, hotkey: Some(c) }
                if &**endpoint == "b" && c == combo(0x32)
        )));
        let texts = drawn_texts(&mut ui, &mut s);
        for key in ["Ctrl", "Shift", "2"] {
            assert!(texts.iter().any(|t| t == key), "{key} cap is drawn");
        }
    }

    #[test]
    fn a_device_shortcut_is_cleared_from_the_keyboard() {
        let (mut s, rx, fake) = shortcuts_state();
        s.start_recording(to("z"));
        s.store_recorded(combo(0x33));
        let _ = rx.try_iter().count();
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        assert!(ui.tab_to(&mut s, "Clear shortcut for USB Dock"));
        ui.press(&mut s, egui::Key::Enter);

        assert_eq!(s.hotkey.shortcuts().get(&to("z")), None);
        assert!(!fake.registered().contains(&combo(0x33)));
        assert!(rx.try_iter().any(|command| matches!(
            command,
            UiCommand::SetDeviceHotkey { ref endpoint, hotkey: None } if &**endpoint == "z"
        )));
        assert!(
            !ui.tab_to(&mut s, "Clear shortcut for USB Dock"),
            "nothing left to clear"
        );
    }

    #[test]
    fn a_conflict_is_shown_under_the_row_and_escape_keeps_the_old_shortcut() {
        let (mut s, rx, fake) = shortcuts_state();
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        assert!(ui.tab_to(&mut s, "Set shortcut for Next device"));
        ui.press(&mut s, egui::Key::Enter);
        // Ctrl+Alt+V belongs to the panel.
        ui.chord(
            &mut s,
            egui::Key::V,
            egui::Modifiers {
                alt: true,
                ctrl: true,
                shift: false,
                mac_cmd: false,
                command: true,
            },
        );

        assert!(s.is_recording(&ShortcutAction::CycleDevice));
        assert!(drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == "Already used for the panel."));

        ui.press(&mut s, egui::Key::Escape);
        assert!(s.recording.is_none());
        assert_eq!(
            s.view,
            View::Shortcuts,
            "Escape left the recorder, not the view"
        );
        assert_eq!(fake.registered(), vec![HotkeyConfig::default()]);
        assert_eq!(rx.try_iter().count(), 0);
    }

    #[test]
    fn a_shortcut_another_app_owns_shows_its_error_state() {
        let fake = FakeRegistrar::default();
        fake.refuse(HotkeyConfig::default());
        let (mut s, _rx) = state_with_registrar(fake);
        s.view = View::Settings;
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        assert!(drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == "Needs attention"));

        s.view = View::Shortcuts;
        ui.frame(&mut s, Vec::new());
        assert!(drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == en(Key::ShortcutInUseByApp)));
    }

    #[test]
    fn closing_the_panel_while_recording_takes_the_shortcuts_back() {
        let (mut s, _rx, fake) = shortcuts_state();
        s.start_recording(ShortcutAction::CycleDevice);
        assert!(fake.registered().is_empty());

        // What the window does on its way out.
        s.cancel_recording();
        assert_eq!(fake.registered(), vec![HotkeyConfig::default()]);
    }

    /// Draws the overlay on the CPU — egui's own tessellation, rasterised
    /// triangle by triangle — for a person to look at, without a window.
    struct Preview {
        ctx: egui::Context,
        textures: std::collections::HashMap<egui::TextureId, (usize, usize, Vec<Color32>)>,
        /// Physical pixels per point, as on a display scaled to that factor.
        scale: f32,
        /// Icons held for the sessions drawn; without them each frame starts
        /// an empty loader and every row shows its initial tile.
        icons: Option<IconLoader>,
    }

    /// A rasterised panel: its size in pixels and its premultiplied RGBA,
    /// each channel from 0 to 255.
    struct Raster {
        width: usize,
        height: usize,
        pixels: Vec<[f32; 4]>,
    }

    impl Preview {
        fn new(state: &OverlayState) -> Self {
            Self::scaled(state, 1.0)
        }

        /// A preview drawn at `scale` physical pixels per point.
        fn scaled(state: &OverlayState, scale: f32) -> Self {
            let ctx = egui::Context::default();
            crate::app::install_fonts(&ctx);
            let appearance = &state.shared.appearance;
            theme::apply_style(&ctx, &appearance.palette(), appearance.variant());
            Self {
                ctx,
                textures: std::collections::HashMap::new(),
                scale,
                icons: None,
            }
        }

        /// Shows the live sessions of `state`'s snapshot with the icons of
        /// the programs installed on this machine, extracted at the size the
        /// panel asks for. A program that is not installed keeps its initial
        /// tile, with a note.
        fn with_sample_icons(mut self, state: &OverlayState) -> Self {
            let size = crate::app_icon::pixel_size(metrics::APP_ICON, self.scale);
            let mut icons = IconLoader::new(Arc::new(std::sync::Mutex::new(None)));
            let sessions = state
                .snapshot
                .as_ref()
                .map(|snap| snap.live_sessions.iter());
            for session in sessions.into_iter().flatten() {
                let found = readme_installs(&session.process)
                    .into_iter()
                    .find_map(|install| {
                        let pixels = crate::app_icon::installed_icon(&install, size)?;
                        let key = match install {
                            Install::Executable(path) => path,
                            Install::Packaged(id) => id.to_owned(),
                        };
                        Some((key, pixels))
                    });
                if found.is_none() {
                    println!(
                        "note: no icon for {} on this machine; its row shows the initial tile",
                        session.process
                    );
                }
                let (key, pixels) = found.unzip();
                icons.hold(
                    &self.ctx,
                    (session.pid, session.instance.clone()),
                    key.as_deref().unwrap_or(&session.process),
                    size,
                    pixels,
                );
            }
            self.icons = Some(icons);
            self
        }

        fn frame(
            &mut self,
            state: &mut OverlayState,
            events: Vec<egui::Event>,
        ) -> egui::FullOutput {
            let mut raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, window_size(false))),
                events,
                ..Default::default()
            };
            raw.viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .native_pixels_per_point = Some(self.scale);
            let mut fresh;
            let icons = match &mut self.icons {
                Some(icons) => icons,
                None => {
                    fresh = IconLoader::new(Arc::new(std::sync::Mutex::new(None)));
                    &mut fresh
                }
            };
            let mut output = self.ctx.run_ui(raw, |ui| draw(ui, state, icons));
            for (id, deltas) in &output.textures_delta.set {
                for delta in deltas {
                    let egui::ImageData::Color(image) = &delta.image;
                    let [w, h] = image.size;
                    match delta.pos {
                        None => {
                            self.textures.insert(*id, (w, h, image.pixels.clone()));
                        }
                        Some([x0, y0]) => {
                            if let Some((tw, _, pixels)) = self.textures.get_mut(id) {
                                for y in 0..h {
                                    for x in 0..w {
                                        pixels[(y0 + y) * *tw + x0 + x] = image.pixels[y * w + x];
                                    }
                                }
                            }
                        }
                    }
                }
            }
            output.textures_delta.clear();
            output
        }

        /// Settles the layout for a few frames, then rasterises the last
        /// one over `backdrop` and writes it to `path`.
        fn write(&mut self, state: &mut OverlayState, backdrop: Color32, path: &std::path::Path) {
            let Raster {
                width: w,
                height: h,
                pixels: canvas,
            } = self.rasterise(state, Some(backdrop));
            crate::layered::write_bmp(path, w as u32, h as u32, |x, y| {
                let c = canvas[y as usize * w + x as usize];
                [
                    c[0].clamp(0.0, 255.0) as u8,
                    c[1].clamp(0.0, 255.0) as u8,
                    c[2].clamp(0.0, 255.0) as u8,
                ]
            });
        }

        /// Settles the layout for a few frames, then rasterises the last
        /// one at the preview's scale, over `backdrop` or, without one, over
        /// nothing: the margin around the panel keeps only its shadow.
        fn rasterise(&mut self, state: &mut OverlayState, backdrop: Option<Color32>) -> Raster {
            self.frame(state, Vec::new());
            self.frame(state, Vec::new());
            let output = self.frame(state, Vec::new());
            let scale = self.scale;
            let size = window_size(false) * scale;
            let (w, h) = (size.x.round() as usize, size.y.round() as usize);
            let ground = backdrop.map_or([0.0; 4], |b| {
                [f32::from(b.r()), f32::from(b.g()), f32::from(b.b()), 255.0]
            });
            let mut canvas = vec![ground; w * h];
            let primitives = self.ctx.tessellate(output.shapes, scale);
            for primitive in primitives {
                let egui::epaint::Primitive::Mesh(mut mesh) = primitive.primitive else {
                    continue;
                };
                let Some((tw, th, texture)) = self.textures.get(&mesh.texture_id) else {
                    continue;
                };
                // Tessellation is in points; the canvas is in pixels.
                for vertex in &mut mesh.vertices {
                    vertex.pos = pos2(vertex.pos.x * scale, vertex.pos.y * scale);
                }
                let clip = Rect::from_min_max(
                    pos2(
                        primitive.clip_rect.min.x * scale,
                        primitive.clip_rect.min.y * scale,
                    ),
                    pos2(
                        primitive.clip_rect.max.x * scale,
                        primitive.clip_rect.max.y * scale,
                    ),
                );
                for tri in mesh.indices.as_chunks::<3>().0 {
                    let v = [
                        &mesh.vertices[tri[0] as usize],
                        &mesh.vertices[tri[1] as usize],
                        &mesh.vertices[tri[2] as usize],
                    ];
                    let min_x = v
                        .iter()
                        .map(|v| v.pos.x)
                        .fold(f32::MAX, f32::min)
                        .max(clip.min.x)
                        .max(0.0);
                    let max_x = v
                        .iter()
                        .map(|v| v.pos.x)
                        .fold(f32::MIN, f32::max)
                        .min(clip.max.x)
                        .min(w as f32);
                    let min_y = v
                        .iter()
                        .map(|v| v.pos.y)
                        .fold(f32::MAX, f32::min)
                        .max(clip.min.y)
                        .max(0.0);
                    let max_y = v
                        .iter()
                        .map(|v| v.pos.y)
                        .fold(f32::MIN, f32::max)
                        .min(clip.max.y)
                        .min(h as f32);
                    let area = (v[1].pos.x - v[0].pos.x) * (v[2].pos.y - v[0].pos.y)
                        - (v[2].pos.x - v[0].pos.x) * (v[1].pos.y - v[0].pos.y);
                    if area.abs() < 1e-6 {
                        continue;
                    }
                    for py in (min_y.floor() as usize)..(max_y.ceil() as usize).min(h) {
                        for px in (min_x.floor() as usize)..(max_x.ceil() as usize).min(w) {
                            let p = pos2(px as f32 + 0.5, py as f32 + 0.5);
                            let edge = |a: Pos2, b: Pos2| {
                                (b.x - a.x) * (p.y - a.y) - (p.x - a.x) * (b.y - a.y)
                            };
                            let w0 = edge(v[1].pos, v[2].pos) / area;
                            let w1 = edge(v[2].pos, v[0].pos) / area;
                            let w2 = edge(v[0].pos, v[1].pos) / area;
                            if w0 < 0.0 || w1 < 0.0 || w2 < 0.0 {
                                continue;
                            }
                            let lerp = |f: &dyn Fn(&egui::epaint::Vertex) -> f32| {
                                w0 * f(v[0]) + w1 * f(v[1]) + w2 * f(v[2])
                            };
                            let u = (lerp(&|v| v.uv.x) * *tw as f32).clamp(0.0, *tw as f32 - 1.0)
                                as usize;
                            let t = (lerp(&|v| v.uv.y) * *th as f32).clamp(0.0, *th as f32 - 1.0)
                                as usize;
                            let tex = texture[t * tw + u];
                            let channel = |i: usize, tex_c: u8| {
                                let c = lerp(&|v| f32::from(v.color[i]));
                                c * f32::from(tex_c) / 255.0
                            };
                            let a = channel(3, tex.a()) / 255.0;
                            let dst = &mut canvas[py * w + px];
                            dst[0] = channel(0, tex.r()) + dst[0] * (1.0 - a);
                            dst[1] = channel(1, tex.g()) + dst[1] * (1.0 - a);
                            dst[2] = channel(2, tex.b()) + dst[2] * (1.0 - a);
                            dst[3] = a * 255.0 + dst[3] * (1.0 - a);
                        }
                    }
                }
            }
            Raster {
                width: w,
                height: h,
                pixels: canvas,
            }
        }

        /// Rasterises the panel over nothing and writes it to `path` as a
        /// PNG with its transparency.
        fn write_png(&mut self, state: &mut OverlayState, path: &std::path::Path) {
            let raster = self.rasterise(state, None);
            write_rasters_png(path, raster.width, raster.height, &[(0, 0, &raster)]);
        }
    }

    /// Writes `rasters`, each at its offset, side by side on one transparent
    /// canvas of `width` x `height` pixels, as a PNG.
    fn write_rasters_png(
        path: &std::path::Path,
        width: usize,
        height: usize,
        rasters: &[(usize, usize, &Raster)],
    ) {
        let mut rgba = vec![0u8; width * height * 4];
        for (left, top, raster) in rasters {
            for y in 0..raster.height {
                for x in 0..raster.width {
                    let [r, g, b, a] = raster.pixels[y * raster.width + x];
                    let i = ((top + y) * width + left + x) * 4;
                    if a <= 0.0 {
                        continue;
                    }
                    // Premultiplied in, straight out.
                    let straight = |c: f32| (c * 255.0 / a).round().clamp(0.0, 255.0) as u8;
                    rgba[i] = straight(r);
                    rgba[i + 1] = straight(g);
                    rgba[i + 2] = straight(b);
                    rgba[i + 3] = a.round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        crate::layered::write_png(path, width as u32, height as u32, &rgba);
    }

    /// Renders the shortcuts view in its states, and the settings view, for
    /// a person to look at. Off by default; run with
    /// `RESONANCE_PREVIEW_DIR=<dir> cargo test -p resonance-ui shortcuts_previews -- --ignored`.
    #[test]
    #[ignore = "writes preview images; run by hand"]
    fn shortcuts_previews() {
        let Some(dir) = std::env::var_os("RESONANCE_PREVIEW_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("preview directory");
        let backdrop = Color32::from_rgb(0x5A, 0x6B, 0x7C);

        for (theme_name, mode, theme_id, accent) in [
            ("violet-dark", ThemeMode::Dark, ThemeId::Violet, None),
            (
                "forest-gold-light",
                ThemeMode::Light,
                ThemeId::Forest,
                Some(AccentId::Gold),
            ),
        ] {
            let fake = FakeRegistrar::default();
            fake.refuse(combo(0x44));
            let (mut s, _rx) = state_with_registrar(fake);
            s.shared.appearance.set_mode(mode);
            s.shared.appearance.set_theme(theme_id);
            s.shared.appearance.set_accent(accent);
            let mut snap = snapshot(
                vec![
                    endpoint("a", "Speakers (Realtek(R) Audio)"),
                    endpoint("b", "Headphones (WH-1000XM4)"),
                    endpoint("c", "LG HDR 4K (NVIDIA High Definition Audio)"),
                ],
                Some("a"),
                vec![],
            );
            let mut known = snap.endpoints.to_vec();
            known.push(EndpointView {
                id: Arc::from("z"),
                friendly_name: Arc::from("USB Dock (USB Audio Device)"),
                state: EndpointState::NotPresent,
                flow: Some(resonance_core::messages::DataFlow::Render),
            });
            snap.known_endpoints = known.into();
            s.set_snapshot(snap);
            s.start_recording(ShortcutAction::CycleDevice);
            s.store_recorded(HotkeyConfig {
                ctrl: true,
                alt: true,
                shift: false,
                win: false,
                key: 0x4E,
            });
            s.start_recording(to("a"));
            s.store_recorded(combo(0x31));
            s.start_recording(to("b"));
            s.store_recorded(HotkeyConfig {
                ctrl: true,
                alt: false,
                shift: true,
                win: false,
                key: 0x7B,
            });

            let mut preview = Preview::new(&s);
            s.view = View::Settings;
            preview.write(
                &mut s,
                backdrop,
                &dir.join(format!("settings-{theme_name}.bmp")),
            );

            s.view = View::Shortcuts;
            preview.write(
                &mut s,
                backdrop,
                &dir.join(format!("shortcuts-{theme_name}.bmp")),
            );

            s.start_recording(to("c"));
            preview.write(
                &mut s,
                backdrop,
                &dir.join(format!("shortcuts-recording-{theme_name}.bmp")),
            );
            s.store_recorded(combo(0x31));
            preview.write(
                &mut s,
                backdrop,
                &dir.join(format!("shortcuts-conflict-{theme_name}.bmp")),
            );
            s.cancel_recording();

            // A combination another application owns, shown in error.
            s.start_recording(to("z"));
            s.store_recorded(combo(0x44));
            preview.write(
                &mut s,
                backdrop,
                &dir.join(format!("shortcuts-taken-{theme_name}.bmp")),
            );
            s.cancel_recording();
        }
    }

    /// Three devices; Spotify locked and sent to the headphones, Discord
    /// saved, Firefox playing unsaved and one process without a name.
    fn rules_snapshot(routing: bool) -> Snapshot {
        let mut snap = snapshot(
            vec![
                endpoint("a", "Speakers (Realtek(R) Audio)"),
                endpoint("b", "Headphones (WH-1000XM4)"),
                endpoint("c", "LG HDR 4K (NVIDIA High Definition Audio)"),
            ],
            Some("a"),
            vec![
                SessionView {
                    volume: 0.42,
                    pid: 100,
                    ..session("s1", "spotify.exe", "a")
                },
                SessionView {
                    volume: 0.8,
                    pid: 200,
                    ..session("s2", "discord.exe", "a")
                },
                SessionView {
                    volume: 0.65,
                    pid: 300,
                    ..session("s3", "firefox.exe", "a")
                },
                SessionView {
                    pid: 4120,
                    ..session("s4", "pid:4120", "a")
                },
            ],
        );
        let saved = |process: &str, volume: f32, locked: bool| SavedEntryView {
            endpoint: Arc::from("a"),
            process: Arc::from(process),
            volume,
            muted: false,
            locked,
            seen_at: None,
        };
        // VLC is saved, locked, and not playing.
        snap.saved = Arc::from(vec![
            saved("discord.exe", 0.8, false),
            saved("spotify.exe", 0.42, true),
            saved("vlc.exe", 0.3, true),
        ]);
        snap.routing_available = routing;
        if routing {
            snap.routes = Arc::from(vec![resonance_core::messages::AppRoute {
                process: Arc::from("spotify.exe"),
                endpoint: Arc::from("b"),
            }]);
        }
        snap
    }

    /// `rules_snapshot` with two microphones beside the outputs: Discord
    /// and OBS recording from the first, the default input for every role.
    fn input_snapshot() -> Snapshot {
        let mut snap = rules_snapshot(true);
        let microphone = |id: &str, name: &str| EndpointView {
            flow: Some(DataFlow::Capture),
            ..endpoint(id, name)
        };
        snap.capture_endpoints = Arc::from(vec![
            microphone("m1", "Microphone (Realtek(R) Audio)"),
            microphone("m2", "Headset Microphone (WH-1000XM4)"),
        ]);
        snap.capture_default = Some(Arc::from("m1"));
        let mut sessions = snap.live_sessions.to_vec();
        sessions.extend([
            SessionView {
                volume: 0.7,
                pid: 200,
                ..session("i1", "discord.exe", "m1")
            },
            SessionView {
                volume: 0.55,
                pid: 500,
                ..session("i2", "obs64.exe", "m1")
            },
        ]);
        snap.live_sessions = sessions.into();
        snap.capture_role_defaults = all_roles(Some("m1"));
        snap
    }

    fn rules_state(routing: bool) -> (OverlayState, crossbeam_channel::Receiver<UiCommand>) {
        let (mut s, rx) = state_with_channel();
        s.set_snapshot(rules_snapshot(routing));
        (s, rx)
    }

    /// Whether Tab ever lands on a widget whose label starts with `prefix`.
    fn tab_reaches(ui: &mut Headless, state: &mut OverlayState, prefix: &str) -> bool {
        (0..40).any(|_| {
            ui.press(state, egui::Key::Tab)
                .iter()
                .any(|label| label.starts_with(prefix))
        })
    }

    /// The switch in the title bar is reached by Tab like any control, and
    /// moves the device tabs, the device line and the rows to the inputs;
    /// each side keeps its own selected device.
    #[test]
    fn the_input_switch_shows_the_recording_devices_and_their_apps() {
        let (mut s, rx) = state_with_channel();
        s.set_snapshot(input_snapshot());
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        assert!(drawn_texts(&mut ui, &mut s).contains(&"Default output".to_owned()));

        assert!(ui.tab_to(&mut s, "Input"));
        ui.press(&mut s, egui::Key::Enter);
        assert_eq!(s.flow, DataFlow::Capture);
        let texts = drawn_texts(&mut ui, &mut s);
        for expected in [
            "Microphone",
            "Headset Microphone",
            "Default input",
            "Discord",
            "Obs64",
        ] {
            assert!(
                texts.contains(&expected.to_owned()),
                "{expected} in {texts:?}"
            );
        }
        for absent in ["Speakers", "Spotify", "Firefox"] {
            assert!(!texts.contains(&absent.to_owned()), "{absent} in {texts:?}");
        }
        assert_eq!(
            s.resolved_selection(s.snapshot.as_ref().unwrap())
                .as_deref(),
            Some("m1"),
            "the default input"
        );

        // Making the other microphone the default asks for it by id.
        s.select(Arc::from("m2"));
        ui.frame(&mut s, Vec::new());
        assert!(drawn_texts(&mut ui, &mut s)
            .contains(&"Nothing recording from Headset Microphone".to_owned()));
        assert!(ui.tab_to(&mut s, "Make default"));
        ui.press(&mut s, egui::Key::Enter);
        let sent: Vec<UiCommand> = rx.try_iter().collect();
        assert!(
            sent.iter()
                .any(|command| matches!(command, UiCommand::SwitchEndpoint(id) if &**id == "m2")),
            "Make default sends the microphone"
        );

        // Back on the outputs, their own selection is untouched.
        s.set_flow(DataFlow::Render);
        assert_eq!(
            s.resolved_selection(s.snapshot.as_ref().unwrap())
                .as_deref(),
            Some("a")
        );
        s.set_flow(DataFlow::Capture);
        assert_eq!(
            s.resolved_selection(s.snapshot.as_ref().unwrap())
                .as_deref(),
            Some("m2")
        );
    }

    /// An input row's level is the microphone's own: the view says so, the
    /// row offers no rules, saved mark or forget, and a level set on it is
    /// sent for the microphone without anything being saved. A rules card
    /// open on the outputs closes when the view turns to the inputs.
    #[test]
    fn an_input_row_is_set_by_hand_and_says_its_level_is_shared() {
        let (mut s, rx) = state_with_channel();
        s.set_snapshot(input_snapshot());
        s.toggle_rules(RulesRow::Session(Arc::from("s1")));
        s.set_flow(DataFlow::Capture);
        assert!(s.rules_open.is_none());
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        let texts = drawn_texts(&mut ui, &mut s);
        assert!(
            texts.contains(&en(Key::MicNoteHeading).to_owned()),
            "{texts:?}"
        );
        assert!(
            texts.contains(&"2 apps on Microphone".to_owned()),
            "{texts:?}"
        );
        for absent in ["Lock volume", "Play on", "Saved, not recording"] {
            assert!(!texts.contains(&absent.to_owned()), "{absent}");
        }
        assert!(!ui.tab_to(&mut s, "Rules for Discord"));
        assert!(!ui.tab_to(&mut s, "Forget"));

        assert!(ui.tab_to(&mut s, "Discord microphone level"));
        ui.press(&mut s, egui::Key::ArrowRight);
        let sent: Vec<UiCommand> = rx.try_iter().collect();
        assert!(sent.iter().any(|command| matches!(
            command,
            UiCommand::SetSessionVolume { endpoint, process, .. }
                if &**endpoint == "m1" && &**process == "discord.exe"
        )));
    }

    /// A device that is the multimedia default while calls go to another
    /// still offers Make default, for the inputs and the outputs alike.
    #[test]
    fn a_default_that_misses_a_role_still_offers_the_switch() {
        let (mut s, rx) = state_with_channel();
        let mut snap = input_snapshot();
        snap.capture_role_defaults = all_roles(Some("m1"));
        snap.capture_role_defaults.communications = Some(Arc::from("m2"));
        s.set_snapshot(snap);
        s.set_flow(DataFlow::Capture);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        let texts = drawn_texts(&mut ui, &mut s);
        assert!(!texts.contains(&"Default input".to_owned()), "{texts:?}");
        assert!(ui.tab_to(&mut s, "Make default"));
        ui.press(&mut s, egui::Key::Enter);
        assert!(rx
            .try_iter()
            .any(|command| matches!(command, UiCommand::SwitchEndpoint(id) if &*id == "m1")));

        // Every configured role on it: the default, nothing to offer.
        let mut snap = input_snapshot();
        snap.capture_role_defaults = all_roles(Some("m1"));
        s.set_snapshot(snap);
        ui.frame(&mut s, Vec::new());
        assert!(drawn_texts(&mut ui, &mut s).contains(&"Default input".to_owned()));

        // The outputs follow the same rule.
        let mut snap = input_snapshot();
        snap.role_defaults.communications = Some(Arc::from("b"));
        s.set_snapshot(snap);
        s.set_flow(DataFlow::Render);
        ui.frame(&mut s, Vec::new());
        assert!(!drawn_texts(&mut ui, &mut s).contains(&"Default output".to_owned()));
    }

    /// With calls the only role a switch changes, the panel opens on the
    /// microphone that holds them, marks it, and its line says it is the
    /// default; the multimedia default is just another microphone.
    #[test]
    fn the_mark_and_the_line_agree_on_the_default_input() {
        let (mut s, _rx) = state_with_channel();
        let mut snap = input_snapshot();
        snap.switch_roles = resonance_core::messages::RoleSet {
            console: false,
            multimedia: false,
            communications: true,
        };
        snap.capture_role_defaults = all_roles(Some("m1"));
        snap.capture_role_defaults.communications = Some(Arc::from("m2"));
        s.set_snapshot(snap);
        s.set_flow(DataFlow::Capture);
        let snapshot = s.snapshot.clone().unwrap();
        assert_eq!(s.resolved_selection(&snapshot).as_deref(), Some("m2"));

        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        assert!(drawn_texts(&mut ui, &mut s).contains(&"Default input".to_owned()));
        s.select(Arc::from("m1"));
        ui.frame(&mut s, Vec::new());
        let texts = drawn_texts(&mut ui, &mut s);
        assert!(!texts.contains(&"Default input".to_owned()), "{texts:?}");
        assert!(texts.contains(&"Make default".to_owned()), "{texts:?}");
    }

    /// No microphone at all says so rather than showing an empty list.
    #[test]
    fn without_a_microphone_the_inputs_say_so() {
        let (mut s, _rx) = rules_state(true);
        s.set_flow(DataFlow::Capture);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        let texts = drawn_texts(&mut ui, &mut s);
        assert!(
            texts.contains(&"No recording devices".to_owned()),
            "{texts:?}"
        );
        assert!(texts.contains(&"Output".to_owned()) && texts.contains(&"Input".to_owned()));
    }

    #[test]
    fn a_rows_rules_open_and_lock_from_the_keyboard() {
        let (mut s, rx) = rules_state(true);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        assert!(ui.tab_to(&mut s, "Rules for Discord"));
        ui.press(&mut s, egui::Key::Enter);
        assert_eq!(
            s.rules_open,
            Some(RulesRow::Session(Arc::from("s2"))),
            "Discord's own session opened"
        );

        assert!(ui.tab_to(&mut s, "Lock volume"));
        ui.press(&mut s, egui::Key::Enter);
        assert!(rx.try_iter().any(|command| matches!(
            command,
            UiCommand::SetVolumeLock { ref endpoint, ref process, locked: true }
                if &**endpoint == "a" && &**process == "discord.exe"
        )));

        // Escape closes the rules, and only then the panel.
        ui.press(&mut s, egui::Key::Escape);
        assert!(s.rules_open.is_none());
        assert!(!s.take_close_request());
        ui.press(&mut s, egui::Key::Escape);
        assert!(s.take_close_request());
    }

    #[test]
    fn an_output_is_chosen_from_the_list_with_the_keyboard() {
        let (mut s, rx) = rules_state(true);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        assert!(ui.tab_to(&mut s, "Rules for Discord"));
        ui.press(&mut s, egui::Key::Enter);

        assert!(ui.tab_to(&mut s, "Play on, Default"));
        ui.press(&mut s, egui::Key::Enter);
        assert!(s.output_list_open);
        assert!(ui.tab_to(&mut s, "Headphones"));
        ui.press(&mut s, egui::Key::Enter);
        assert!(rx.try_iter().any(|command| matches!(
            command,
            UiCommand::SetPreferredEndpoint { ref process, endpoint: Some(ref endpoint) }
                if &**process == "discord.exe" && &**endpoint == "b"
        )));
        assert!(!s.output_list_open, "choosing closes the list");

        // Escape closes the list before the rules.
        s.output_list_open = true;
        ui.press(&mut s, egui::Key::Escape);
        assert!(!s.output_list_open);
        assert!(s.rules_open.is_some());
    }

    #[test]
    fn following_the_default_again_clears_the_preference() {
        let (mut s, rx) = rules_state(true);
        let mut ui = Headless::new();
        s.toggle_rules(RulesRow::Session(Arc::from("s1")));
        s.output_list_open = true;
        ui.frame(&mut s, Vec::new());
        assert!(ui.tab_to(&mut s, "Default"));
        ui.press(&mut s, egui::Key::Enter);
        assert!(rx.try_iter().any(|command| matches!(
            command,
            UiCommand::SetPreferredEndpoint { ref process, endpoint: None }
                if &**process == "spotify.exe"
        )));
    }

    /// Without routing the choice is shown disabled, says why, and cannot be
    /// reached or used; the lock still works.
    #[test]
    fn without_routing_the_output_is_disabled_and_explained() {
        let (mut s, rx) = rules_state(false);
        let mut ui = Headless::new();
        s.toggle_rules(RulesRow::Session(Arc::from("s2")));
        ui.frame(&mut s, Vec::new());

        let texts = drawn_texts(&mut ui, &mut s);
        assert!(texts.iter().any(|text| text == en(Key::RoutingUnavailable)));
        assert!(
            !texts.iter().any(|text| text.starts_with("on ")),
            "no route shown"
        );
        assert!(!tab_reaches(&mut ui, &mut s, "Play on"));
        assert!(ui.tab_to(&mut s, "Lock volume"));
        ui.press(&mut s, egui::Key::Enter);
        let commands: Vec<UiCommand> = rx.try_iter().collect();
        assert!(commands
            .iter()
            .any(|command| matches!(command, UiCommand::SetVolumeLock { .. })));
        assert!(!commands
            .iter()
            .any(|command| matches!(command, UiCommand::SetPreferredEndpoint { .. })));
    }

    #[test]
    fn locked_and_routed_rows_say_so_and_unnamed_processes_get_no_rules() {
        let (mut s, _rx) = rules_state(true);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        let texts = drawn_texts(&mut ui, &mut s);
        assert!(texts.iter().any(|text| text == "on Headphones"));
        assert_eq!(
            texts.iter().filter(|text| text.starts_with("on ")).count(),
            1
        );

        assert!(tab_reaches(&mut ui, &mut s, "Rules for Firefox"));
        assert!(!tab_reaches(&mut ui, &mut s, "Rules for Process"));

        let snap = rules_snapshot(true);
        assert!(snap.is_locked(&Arc::from("a"), "spotify.exe"));
        assert!(!snap.is_locked(&Arc::from("a"), "discord.exe"));
    }

    #[test]
    fn a_preferred_device_that_is_unplugged_is_still_named() {
        let (mut s, _rx) = state_with_channel();
        let mut snap = rules_snapshot(true);
        let mut known = snap.endpoints.to_vec();
        known.push(EndpointView {
            id: Arc::from("z"),
            friendly_name: Arc::from("USB Dock (USB Audio Device)"),
            state: EndpointState::NotPresent,
            flow: Some(resonance_core::messages::DataFlow::Render),
        });
        snap.known_endpoints = known.into();
        snap.routes = Arc::from(vec![resonance_core::messages::AppRoute {
            process: Arc::from("discord.exe"),
            endpoint: Arc::from("z"),
        }]);
        s.set_snapshot(snap);
        s.toggle_rules(RulesRow::Session(Arc::from("s2")));
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        let texts = drawn_texts(&mut ui, &mut s);
        assert!(texts.iter().any(|text| text == "USB Dock"));
    }

    /// The case the review found: two sessions of one program each open
    /// their own card, so focus is never shared between two copies.
    #[test]
    fn two_sessions_of_one_program_open_their_own_cards() {
        let (mut s, rx) = state_with_channel();
        let mut snap = rules_snapshot(true);
        let mut sessions = snap.live_sessions.to_vec();
        sessions.push(SessionView {
            pid: 201,
            ..session("s5", "discord.exe", "a")
        });
        snap.live_sessions = sessions.into();
        s.set_snapshot(snap);
        s.toggle_rules(RulesRow::Session(Arc::from("s5")));
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        let texts = drawn_texts(&mut ui, &mut s);
        assert_eq!(
            texts.iter().filter(|text| *text == "Lock volume").count(),
            1,
            "one card open"
        );
        assert!(ui.tab_to(&mut s, "Lock volume"));
        ui.press(&mut s, egui::Key::Enter);
        assert_eq!(
            rx.try_iter()
                .filter(|command| matches!(command, UiCommand::SetVolumeLock { .. }))
                .count(),
            1
        );
    }

    /// The case the review found: a routed application that stopped
    /// playing can still be sent back to the default from its saved row.
    #[test]
    fn a_saved_row_that_is_not_playing_has_its_rules_too() {
        let (mut s, rx) = rules_state(true);
        let mut snap = rules_snapshot(true);
        snap.routes = Arc::from(vec![resonance_core::messages::AppRoute {
            process: Arc::from("vlc.exe"),
            endpoint: Arc::from("b"),
        }]);
        s.set_snapshot(snap);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        assert!(ui.tab_to(&mut s, "Rules for Vlc"));
        ui.press(&mut s, egui::Key::Enter);
        assert!(matches!(s.rules_open, Some(RulesRow::Saved { .. })));
        assert!(ui.tab_to(&mut s, "Play on, Headphones"));
        ui.press(&mut s, egui::Key::Enter);
        assert!(ui.tab_to(&mut s, "Default"));
        ui.press(&mut s, egui::Key::Enter);
        assert!(rx.try_iter().any(|command| matches!(
            command,
            UiCommand::SetPreferredEndpoint { ref process, endpoint: None }
                if &**process == "vlc.exe"
        )));
    }

    /// The case the review found: without routing the panel cannot know
    /// what Windows holds, so it does not claim "Default".
    #[test]
    fn the_unavailable_choice_does_not_claim_default() {
        let (mut s, _rx) = rules_state(false);
        s.toggle_rules(RulesRow::Session(Arc::from("s1")));
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        let texts = drawn_texts(&mut ui, &mut s);
        assert!(texts.iter().any(|text| text == en(Key::RoutingUnknown)));
        assert!(!texts.iter().any(|text| text == "Default"));
    }

    /// The case the review found: after switching tabs, Escape closed an
    /// invisible card instead of the panel.
    #[test]
    fn a_card_whose_row_is_gone_does_not_swallow_escape() {
        let (mut s, _rx) = rules_state(true);
        s.toggle_rules(RulesRow::Session(Arc::from("s1")));
        s.selected_endpoint = Some(Arc::from("b"));
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        assert!(s.rules_open.is_none(), "closed with its row");
        ui.press(&mut s, egui::Key::Escape);
        assert!(s.take_close_request());

        // The same when the session ends while the card is open.
        let (mut s, _rx) = rules_state(true);
        s.toggle_rules(RulesRow::Session(Arc::from("s1")));
        let mut snap = rules_snapshot(true);
        snap.live_sessions = snap
            .live_sessions
            .iter()
            .filter(|session| &*session.instance != "s1")
            .cloned()
            .collect::<Vec<_>>()
            .into();
        s.set_snapshot(snap);
        ui.press(&mut s, egui::Key::Escape);
        assert!(s.take_close_request());
    }

    #[test]
    fn one_rules_card_is_open_at_a_time() {
        let mut s = state();
        let spotify = RulesRow::Session(Arc::from("s1"));
        let discord = RulesRow::Session(Arc::from("s2"));
        s.toggle_rules(spotify.clone());
        s.output_list_open = true;
        s.toggle_rules(discord.clone());
        assert!(s.rules_are_open(&discord));
        assert!(!s.rules_are_open(&spotify));
        assert!(!s.output_list_open);
        s.toggle_rules(discord);
        assert!(s.rules_open.is_none());
    }

    /// The open card fits its contents: the lock and output lines, the note
    /// when routing is unavailable, one entry per output plus "Default"; a
    /// recording row's card, the lock line alone.
    #[test]
    fn the_rules_card_grows_with_what_it_shows() {
        let render = DataFlow::Render;
        let closed = rules_card_height(&rules_snapshot(true), false, render);
        let listed = rules_card_height(&rules_snapshot(true), true, render);
        let unavailable = rules_card_height(&rules_snapshot(false), true, render);
        assert_eq!(closed, 2.0 * RULES_LINE + 1.0);
        assert_eq!(listed - closed, 1.0 + 8.0 + 4.0 * OUTPUT_ENTRY);
        assert_eq!(unavailable - closed, RULES_NOTE + 4.0);
        for (routing, open) in [(true, true), (false, false)] {
            assert_eq!(
                rules_card_height(&rules_snapshot(routing), open, DataFlow::Capture),
                RULES_LINE
            );
        }
    }

    /// Renders the apps view with the rules closed, open, with the list of
    /// outputs open, and with routing unavailable, for a person to look at.
    /// Off by default; run with
    /// `RESONANCE_PREVIEW_DIR=<dir> cargo test -p resonance-ui rules_previews -- --ignored`.
    #[test]
    #[ignore = "writes preview images; run by hand"]
    fn rules_previews() {
        let Some(dir) = std::env::var_os("RESONANCE_PREVIEW_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("preview directory");
        let backdrop = Color32::from_rgb(0x5A, 0x6B, 0x7C);

        for (theme_name, mode, theme_id, accent) in [
            ("violet-dark", ThemeMode::Dark, ThemeId::Violet, None),
            (
                "forest-gold-light",
                ThemeMode::Light,
                ThemeId::Forest,
                Some(AccentId::Gold),
            ),
        ] {
            let (mut s, _rx) = state_with_channel();
            s.shared.appearance.set_mode(mode);
            s.shared.appearance.set_theme(theme_id);
            s.shared.appearance.set_accent(accent);
            s.set_snapshot(rules_snapshot(true));
            let mut preview = Preview::new(&s);

            let shot = |s: &mut OverlayState, preview: &mut Preview, name: &str| {
                preview.write(s, backdrop, &dir.join(format!("{name}-{theme_name}.bmp")));
            };
            shot(&mut s, &mut preview, "rules-closed");
            s.toggle_rules(RulesRow::Session(Arc::from("s1")));
            shot(&mut s, &mut preview, "rules-open");
            s.output_list_open = true;
            shot(&mut s, &mut preview, "rules-outputs");
            // Only Spotify playing, so VLC's saved row and its card show.
            let mut quiet = rules_snapshot(true);
            quiet.live_sessions = quiet.live_sessions[..1].to_vec().into();
            s.set_snapshot(quiet);
            s.toggle_rules(RulesRow::Saved {
                endpoint: Arc::from("a"),
                process: Arc::from("vlc.exe"),
            });
            shot(&mut s, &mut preview, "rules-offline");
            s.set_snapshot(rules_snapshot(true));
            s.toggle_rules(RulesRow::Session(Arc::from("s2")));
            s.set_snapshot(rules_snapshot(false));
            shot(&mut s, &mut preview, "rules-unavailable");

            // The inputs: the default microphone with two apps recording,
            // the other microphone with nothing on it,
            // and a machine with no microphone at all.
            s.set_snapshot(input_snapshot());
            s.set_flow(DataFlow::Capture);
            shot(&mut s, &mut preview, "input");
            s.select(Arc::from("m2"));
            shot(&mut s, &mut preview, "input-idle");
            s.set_snapshot(rules_snapshot(true));
            shot(&mut s, &mut preview, "input-none");
            s.set_flow(DataFlow::Render);
        }
    }

    #[test]
    fn a_recording_for_a_device_that_disappears_ends() {
        let (mut s, _rx, fake) = shortcuts_state();
        s.start_recording(to("z"));
        assert!(fake.registered().is_empty());

        // The dock is forgotten: the next snapshot no longer lists it.
        let mut snap = s.snapshot.clone().expect("a snapshot");
        snap.known_endpoints = snap.endpoints.clone();
        s.set_snapshot(snap);

        assert!(s.recording.is_none());
        assert_eq!(fake.registered(), vec![HotkeyConfig::default()]);
    }

    /// A combination another application registered is delivered to that
    /// application, never to the recorder; the recorder gives up rather than
    /// keep every shortcut released.
    #[test]
    fn a_recorder_that_hears_nothing_gives_up_and_says_why() {
        let (mut s, _rx, fake) = shortcuts_state();
        s.start_recording(ShortcutAction::CycleDevice);
        let started = s.recording_since.expect("listening");

        assert!(s
            .expire_recording(started + Duration::from_secs(1))
            .is_some());
        assert!(s.recording.is_some());

        assert_eq!(s.expire_recording(started + RECORDING_TIMEOUT), None);
        assert!(s.recording.is_none());
        assert_eq!(fake.registered(), vec![HotkeyConfig::default()]);
        assert_eq!(
            s.notice_for(&ShortcutAction::CycleDevice),
            Some(en(Key::ShortcutNothingReceived).to_owned())
        );
    }

    /// A conflict the recorder reported is what the row keeps saying when
    /// the deadline passes, not a guess that nothing came through.
    #[test]
    fn the_deadline_keeps_a_conflict_the_recorder_already_reported() {
        let (mut s, _rx, _fake) = shortcuts_state();
        s.start_recording(ShortcutAction::CycleDevice);
        s.store_recorded(HotkeyConfig::default());
        let started = s.recording_since.expect("listening");

        s.expire_recording(started + RECORDING_TIMEOUT);

        assert!(s.recording.is_none());
        assert_eq!(
            s.notice_for(&ShortcutAction::CycleDevice),
            Some("Already used for the panel.".to_owned())
        );
    }

    /// A chord that reaches a recorder already past its deadline is not
    /// saved.
    #[test]
    fn a_chord_after_the_deadline_is_not_saved() {
        let (mut s, rx, fake) = shortcuts_state();
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        s.start_recording(ShortcutAction::CycleDevice);
        s.recording_since = Some(Instant::now() - RECORDING_TIMEOUT);

        ui.chord(&mut s, egui::Key::Num2, CTRL_SHIFT);

        assert!(s.recording.is_none());
        assert_eq!(s.hotkey.shortcuts().cycle, None);
        assert_eq!(fake.registered(), vec![HotkeyConfig::default()]);
        assert!(rx.try_iter().next().is_none(), "nothing was sent");
    }

    #[test]
    fn a_recorder_that_cannot_release_the_shortcuts_does_not_start() {
        let fake = FakeRegistrar::default();
        let (mut s, _rx) = state_with_registrar(fake.clone());
        fake.set_unreachable(true);

        s.start_recording(ShortcutAction::CycleDevice);

        assert!(s.recording.is_none());
        assert_eq!(
            s.notice_for(&ShortcutAction::CycleDevice),
            Some(en(Key::ShortcutUpdateFailed).to_owned())
        );
    }

    #[test]
    fn a_disconnected_device_keeps_its_hardware_name() {
        assert_eq!(
            device_detail(Lang::En, "Speakers (USB Dock)", false).as_deref(),
            Some("USB Dock · Not connected")
        );
        assert_eq!(
            device_detail(Lang::En, "Speakers (Realtek)", true).as_deref(),
            Some("Realtek")
        );
        assert_eq!(
            device_detail(Lang::En, "Dock", false).as_deref(),
            Some("Not connected")
        );
        assert_eq!(device_detail(Lang::En, "Dock", true), None);
    }

    /// An active device whose flow could not be read may be a microphone:
    /// the panel never offers to make it the default.
    #[test]
    fn a_device_of_unknown_flow_is_never_offered_as_default() {
        let (mut s, _rx) = state_with_channel();
        let mut unknown = endpoint("u", "Unknown");
        unknown.flow = None;
        s.set_snapshot(snapshot(
            vec![endpoint("a", "Speakers"), unknown],
            Some("a"),
            vec![],
        ));
        s.selected_endpoint = Some(Arc::from("u"));
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        assert!(!ui.tab_to(&mut s, "Make default"));

        s.selected_endpoint = None;
        let (mut s2, _rx2) = state_with_channel();
        s2.set_snapshot(snapshot(
            vec![endpoint("a", "Speakers"), endpoint("b", "Headphones")],
            Some("a"),
            vec![],
        ));
        s2.selected_endpoint = Some(Arc::from("b"));
        let mut ui = Headless::new();
        ui.frame(&mut s2, Vec::new());
        assert!(
            ui.tab_to(&mut s2, "Make default"),
            "a playback device is offered"
        );
    }

    #[test]
    fn a_close_request_is_reported_once() {
        let mut s = state();
        assert!(!s.take_close_request());

        s.close_requested = true;
        assert!(s.take_close_request());
        assert!(!s.take_close_request());
    }

    // ------------------------------------------------------ profiles view

    use crate::file_dialog::fake::{Answer, FakeDialogs};
    use resonance_core::messages::{ImportOutcome, ImportProblem, ImportSummary, ImportedSettings};

    const DAY: u64 = 86_400;

    /// A directory of its own for one test's files.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("resonance-ui-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch directory");
        dir
    }

    /// The profiles view over one device with three saved entries: one seen
    /// today, one 40 days ago and one 200 days ago; the cleanup at 90 days.
    fn profiles_state(
        answers: Vec<Answer>,
    ) -> (
        OverlayState,
        crossbeam_channel::Receiver<UiCommand>,
        Arc<FakeDialogs>,
    ) {
        let (mut s, rx) = state_with_channel();
        let dialogs = Arc::new(FakeDialogs::answering(answers));
        s.transfer.set_dialogs(dialogs.clone());
        let now = transfer::unix_now();
        let mut snap = snapshot(vec![endpoint("a", "Speakers")], Some("a"), vec![]);
        snap.stored_entries = Arc::from(vec![now, now - 40 * DAY, now - 200 * DAY]);
        snap.stored_devices = 1;
        s.set_snapshot(snap);
        s.view = View::Profiles;
        (s, rx, dialogs)
    }

    /// Quit waits for a dialog the panel owns and for a transfer in flight,
    /// so an export the user confirmed is never dropped by a stopping
    /// backend; a close waits for the dialog only.
    #[test]
    fn quit_waits_for_the_dialog_and_the_transfer() {
        let (mut s, _rx, _dialogs) = profiles_state(vec![]);
        s.set_owner_window(1);
        assert!(s.may_exit(crate::app::Exit::Quit));

        let pin = s.owner_window.pin().unwrap();
        assert!(!s.may_exit(crate::app::Exit::Quit));
        assert!(!s.may_exit(crate::app::Exit::Close));
        drop(pin);

        s.set_owner_window(1);
        s.transfer.busy = Some(transfer::Busy::Exporting);
        assert!(
            !s.may_exit(crate::app::Exit::Quit),
            "the export is in flight"
        );
        assert!(
            s.may_exit(crate::app::Exit::Close),
            "a close leaves it running"
        );
    }

    /// Draws frames until `done` holds, for what a worker thread brings back.
    fn settle(ui: &mut Headless, s: &mut OverlayState, done: impl Fn(&OverlayState) -> bool) {
        for _ in 0..500 {
            ui.frame(s, Vec::new());
            if done(s) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the transfer never finished");
    }

    /// The next command the panel sent, waiting for a worker to send it.
    fn next_command(rx: &crossbeam_channel::Receiver<UiCommand>) -> UiCommand {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("a command reaches the backend")
    }

    fn activate(ui: &mut Headless, s: &mut OverlayState, label: &str) {
        assert!(
            ui.tab_to(s, label),
            "{label} is reachable from the keyboard"
        );
        ui.press(s, egui::Key::Enter);
    }

    fn summary(has_settings: bool) -> ImportSummary {
        ImportSummary {
            endpoints: 2,
            entries: 5,
            new_entries: 3,
            replaced_entries: 2,
            has_settings,
            changed_routes: 0,
            replace_routes: 0,
        }
    }

    #[test]
    fn the_settings_row_opens_the_profiles_and_escape_returns_to_it() {
        let (mut s, _rx, _dialogs) = profiles_state(vec![]);
        s.view = View::Settings;
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        activate(&mut ui, &mut s, "Profiles, 3 saved");
        assert_eq!(s.view, View::Profiles);

        let gained = ui.press(&mut s, egui::Key::Escape);
        assert_eq!(s.view, View::Settings);
        assert!(
            gained.iter().any(|label| label == "Profiles, 3 saved"),
            "focus lands on the Profiles row, got {gained:?}"
        );
    }

    #[test]
    fn an_export_saves_the_backend_document_where_the_user_chose() {
        let dir = scratch("export");
        let path = dir.join("backup.json");
        let (mut s, rx, dialogs) = profiles_state(vec![Answer::Path(path.clone())]);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        // Settings are left out this time.
        activate(&mut ui, &mut s, "Include settings");
        activate(&mut ui, &mut s, "Export profiles");
        match next_command(&rx) {
            UiCommand::ExportProfiles {
                include_settings,
                reply,
            } => {
                assert!(!include_settings);
                reply
                    .send(Ok("{\"format\":\"resonance-profiles\"}".to_owned()))
                    .unwrap();
            }
            _ => panic!("the export asks the backend for the document"),
        }
        settle(&mut ui, &mut s, |s| s.transfer.busy.is_none());

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"format\":\"resonance-profiles\"}"
        );
        assert_eq!(
            shown_status(&s),
            Some(transfer::Status::Done("Saved to backup.json.".to_owned()))
        );
        let suggested = dialogs.suggested.lock().unwrap().clone();
        assert_eq!(suggested.len(), 1);
        assert!(suggested[0].starts_with("resonance-profiles-") && suggested[0].ends_with(".json"));
        assert!(drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == "Saved to backup.json."));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cancelled_dialog_sends_nothing_and_says_nothing() {
        let (mut s, rx, _dialogs) = profiles_state(vec![Answer::Cancel, Answer::Cancel]);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        activate(&mut ui, &mut s, "Export profiles");
        settle(&mut ui, &mut s, |s| s.transfer.busy.is_none());
        activate(&mut ui, &mut s, "Import profiles");
        settle(&mut ui, &mut s, |s| s.transfer.busy.is_none());

        assert!(rx.try_iter().next().is_none());
        assert_eq!(s.transfer.status, None);
        assert_eq!(s.view, View::Profiles);
    }

    #[test]
    fn a_failing_dialog_is_reported() {
        let (mut s, rx, _dialogs) = profiles_state(vec![Answer::Fail("no shell".into())]);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        activate(&mut ui, &mut s, "Export profiles");
        settle(&mut ui, &mut s, |s| s.transfer.busy.is_none());

        assert!(rx.try_iter().next().is_none());
        assert_eq!(
            shown_status(&s),
            Some(transfer::Status::Failed(
                "Could not open the Save dialog.".to_owned()
            ))
        );
    }

    /// Picks `contents` as the file to import and answers its preview with
    /// `preview`.
    fn open_import(
        ui: &mut Headless,
        s: &mut OverlayState,
        rx: &crossbeam_channel::Receiver<UiCommand>,
        contents: &str,
        preview: Result<ImportSummary, ImportProblem>,
    ) {
        activate(ui, s, "Import profiles");
        match next_command(rx) {
            UiCommand::PreviewImport { document, reply } => {
                assert_eq!(&*document, contents);
                reply.send(preview).unwrap();
            }
            _ => panic!("the import asks the backend for a preview"),
        }
        settle(ui, s, |s| s.transfer.busy.is_none());
    }

    #[test]
    fn an_import_is_previewed_then_confirmed_and_its_settings_applied() {
        let dir = scratch("import");
        let path = dir.join("profiles.json");
        // Written with a byte-order mark, as some editors save.
        std::fs::write(&path, "\u{feff}{\"endpoints\":{}}").unwrap();
        let (mut s, rx, _dialogs) = profiles_state(vec![Answer::Path(path)]);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        open_import(
            &mut ui,
            &mut s,
            &rx,
            "{\"endpoints\":{}}",
            Ok(summary(true)),
        );
        assert_eq!(s.view, View::ImportPreview);
        let texts = drawn_texts(&mut ui, &mut s);
        for expected in [
            "profiles.json",
            "2",
            "devices",
            "5",
            "entries",
            "3",
            "new",
            "replaced",
        ] {
            assert!(
                texts.iter().any(|t| t == expected),
                "{expected} in {texts:?}"
            );
        }
        assert!(texts.iter().any(|t| t == "Add to what is saved"));

        activate(&mut ui, &mut s, "Replace");
        activate(&mut ui, &mut s, "Also import settings");
        assert!(drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == "Replace what is saved"));
        activate(&mut ui, &mut s, "Import");

        let settings = ImportedSettings {
            hotkey: combo(0x50),
            cycle_hotkey: Some(combo(0x4E)),
            device_hotkeys: Vec::new(),
            autostart: true,
            widget_visible: false,
            theme_mode: ThemeMode::Light,
            theme_id: ThemeId::Forest,
            accent_override: Some(AccentId::Gold),
            language: Language::System,
            check_for_updates: false,
        };
        match next_command(&rx) {
            UiCommand::ImportProfiles {
                mode,
                import_settings,
                reply,
                ..
            } => {
                assert_eq!(mode, ImportMode::Replace);
                assert!(import_settings);
                reply
                    .send(Ok(ImportOutcome {
                        summary: summary(true),
                        settings: Some(settings.clone()),
                    }))
                    .unwrap();
            }
            _ => panic!("confirming imports"),
        }
        settle(&mut ui, &mut s, |s| s.view == View::Profiles);

        assert_eq!(
            shown_status(&s),
            Some(transfer::Status::Done(
                "Imported 5 entries and settings (3 new, 2 replaced).".to_owned()
            ))
        );
        // The settings themselves are applied from the snapshot, outside
        // the panel (see `lib.rs`), and never sent back.
        assert_eq!(s.shared.appearance.theme(), ThemeId::Violet);
        assert!(rx.try_iter().next().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_export_never_writes_over_the_store() {
        let dir = scratch("protected-export");
        let store = dir.join("profiles.json");
        std::fs::write(&store, "the live store").unwrap();
        let (mut s, rx, _dialogs) = profiles_state(vec![Answer::Path(store.clone())]);
        s.set_protected_files(vec![store.clone()]);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        activate(&mut ui, &mut s, "Export profiles");
        match next_command(&rx) {
            UiCommand::ExportProfiles { reply, .. } => reply.send(Ok("{}".to_owned())).unwrap(),
            _ => panic!("the export asks the backend for the document"),
        }
        settle(&mut ui, &mut s, |s| s.transfer.busy.is_none());

        assert_eq!(std::fs::read_to_string(&store).unwrap(), "the live store");
        assert_eq!(
            shown_status(&s),
            Some(transfer::Status::Failed(
                "profiles.json is Resonance’s own profile file. Choose another name.".to_owned()
            ))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_export_too_large_to_import_again_is_refused() {
        let dir = scratch("too-large-export");
        let path = dir.join("big.json");
        let (mut s, rx, _dialogs) = profiles_state(vec![Answer::Path(path.clone())]);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        activate(&mut ui, &mut s, "Export profiles");
        match next_command(&rx) {
            UiCommand::ExportProfiles { reply, .. } => {
                reply.send(Err(ImportProblem::TooLarge)).unwrap();
            }
            _ => panic!("the export asks the backend for the document"),
        }
        settle(&mut ui, &mut s, |s| s.transfer.busy.is_none());

        assert!(!path.exists());
        assert_eq!(
            shown_status(&s),
            Some(transfer::Status::Failed(
                "Too many saved levels to fit in one file.".to_owned()
            ))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_preview_names_the_outputs_it_would_change() {
        let (mut s, _rx, _dialogs) = profiles_state(vec![]);
        s.transfer.pending = Some(transfer::PendingImport::for_preview(
            "routes.json",
            ImportSummary {
                entries: 0,
                new_entries: 0,
                replaced_entries: 0,
                changed_routes: 1,
                replace_routes: 4,
                ..summary(false)
            },
        ));
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        assert_eq!(s.view, View::ImportPreview);
        let texts = drawn_texts(&mut ui, &mut s).join(" ");
        assert!(
            texts.contains("1 app will play on another output."),
            "{texts}"
        );

        // Replace also releases the preferences the file leaves out.
        if let Some(pending) = s.transfer.pending.as_mut() {
            pending.mode = ImportMode::Replace;
        }
        // A frame first, so the new text's glyphs reach the font atlas.
        ui.frame(&mut s, Vec::new());
        let texts = drawn_texts(&mut ui, &mut s).join(" ");
        assert!(
            texts.contains("4 apps will play on another output."),
            "{texts}"
        );
    }

    #[test]
    fn an_import_that_could_not_be_saved_is_not_reported_as_done() {
        let dir = scratch("not-saved");
        let path = dir.join("profiles.json");
        std::fs::write(&path, "{}").unwrap();
        let (mut s, rx, _dialogs) = profiles_state(vec![Answer::Path(path)]);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        open_import(&mut ui, &mut s, &rx, "{}", Ok(summary(false)));
        activate(&mut ui, &mut s, "Import");
        match next_command(&rx) {
            UiCommand::ImportProfiles { reply, .. } => {
                reply.send(Err(ImportProblem::NotSaved)).unwrap();
            }
            _ => panic!("confirming imports"),
        }
        settle(&mut ui, &mut s, |s| s.transfer.busy.is_none());
        assert_eq!(
            shown_status(&s),
            Some(transfer::Status::Failed(
                "Import not saved yet; Resonance keeps trying.".to_owned()
            ))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_without_settings_cannot_import_them() {
        let dir = scratch("no-settings");
        let path = dir.join("levels.json");
        std::fs::write(&path, "{}").unwrap();
        let (mut s, rx, _dialogs) = profiles_state(vec![Answer::Path(path)]);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        open_import(&mut ui, &mut s, &rx, "{}", Ok(summary(false)));
        assert!(drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == "Not in this file"));
        assert!(!ui.tab_to(&mut s, "Also import settings"));
        activate(&mut ui, &mut s, "Import");
        match next_command(&rx) {
            UiCommand::ImportProfiles {
                mode,
                import_settings,
                ..
            } => {
                assert_eq!(mode, ImportMode::Merge, "merge unless asked");
                assert!(!import_settings);
            }
            _ => panic!("confirming imports"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancelling_a_preview_imports_nothing() {
        let dir = scratch("cancel");
        let path = dir.join("profiles.json");
        std::fs::write(&path, "{}").unwrap();
        let (mut s, rx, _dialogs) = profiles_state(vec![Answer::Path(path)]);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        open_import(&mut ui, &mut s, &rx, "{}", Ok(summary(true)));
        assert_eq!(s.view, View::ImportPreview);
        ui.press(&mut s, egui::Key::Escape);

        assert_eq!(s.view, View::Profiles);
        assert!(s.transfer.pending.is_none());
        assert!(rx.try_iter().next().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_import_the_backend_refuses_says_why() {
        let dir = scratch("refused");
        let path = dir.join("future.json");
        std::fs::write(&path, "{}").unwrap();
        let (mut s, rx, _dialogs) = profiles_state(vec![Answer::Path(path)]);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        open_import(
            &mut ui,
            &mut s,
            &rx,
            "{}",
            Err(ImportProblem::UnsupportedVersion(3)),
        );

        assert_eq!(s.view, View::Profiles, "nothing to preview");
        let text = "This file needs a newer Resonance (format 3).";
        assert_eq!(
            shown_status(&s),
            Some(transfer::Status::Failed(text.to_owned()))
        );
        assert!(drawn_texts(&mut ui, &mut s).iter().any(|t| t == text));
        for (problem, text) in [
            (ImportProblem::NotJson, "This file is not valid JSON."),
            (
                ImportProblem::WrongFormat,
                "This is not a Resonance profile file.",
            ),
            (ImportProblem::Empty, "This file holds no usable profiles."),
            (
                ImportProblem::TooLarge,
                "This file is too large to be a profile file.",
            ),
        ] {
            assert_eq!(transfer::problem_text(Lang::En, problem), text);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_reported_without_asking_the_backend() {
        let dir = scratch("unreadable");
        let big = dir.join("huge.json");
        let file = std::fs::File::create(&big).unwrap();
        file.set_len(resonance_core::messages::MAX_DOCUMENT_BYTES as u64 + 1)
            .unwrap();
        let (mut s, rx, _dialogs) = profiles_state(vec![
            Answer::Path(dir.join("missing.json")),
            Answer::Path(big),
        ]);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        activate(&mut ui, &mut s, "Import profiles");
        settle(&mut ui, &mut s, |s| s.transfer.busy.is_none());
        assert_eq!(
            shown_status(&s),
            Some(transfer::Status::Failed(
                "Could not read missing.json.".to_owned()
            ))
        );
        activate(&mut ui, &mut s, "Import profiles");
        settle(&mut ui, &mut s, |s| s.transfer.busy.is_none());
        assert_eq!(
            shown_status(&s),
            Some(transfer::Status::Failed(
                "huge.json is too large to be a profile file.".to_owned()
            ))
        );
        assert!(rx.try_iter().next().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_shorter_age_that_removes_entries_waits_for_confirmation() {
        let (mut s, rx, _dialogs) = profiles_state(vec![]);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        assert!(drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == "1 entry to remove"));

        // 60 days would remove the 200-day entry, so it asks.
        activate(&mut ui, &mut s, "Remove entries sooner");
        assert_eq!(s.cleanup_confirm, Some(60));
        assert!(drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == "Remove 1 entry?"));
        ui.press(&mut s, egui::Key::Escape);
        assert_eq!(s.cleanup_confirm, None, "Escape keeps the entries");
        assert_eq!(s.view, View::Profiles);
        assert!(rx.try_iter().next().is_none());

        // Stepping on from a pending age goes on from it: 60, then 30.
        activate(&mut ui, &mut s, "Remove entries sooner");
        activate(&mut ui, &mut s, "Remove entries sooner");
        assert_eq!(s.cleanup_confirm, Some(30));
        assert!(drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == "Remove 2 entries?"));
        activate(&mut ui, &mut s, "Remove 2 entries");

        let sent: Vec<u32> = rx
            .try_iter()
            .filter_map(|command| match command {
                UiCommand::SetPruneAfterDays(days) => Some(days),
                _ => None,
            })
            .collect();
        assert_eq!(sent, vec![30]);
        assert_eq!(s.prune_after_days(), 30);
    }

    #[test]
    fn an_age_that_removes_nothing_applies_at_once() {
        let (mut s, rx, _dialogs) = profiles_state(vec![]);
        let mut snap = s.snapshot.clone().unwrap();
        snap.prune_after_days = 180;
        s.set_snapshot(snap);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        activate(&mut ui, &mut s, "Keep entries longer");
        activate(&mut ui, &mut s, "Keep entries longer");
        assert_eq!(s.cleanup_confirm, None);
        let sent: Vec<u32> = rx
            .try_iter()
            .filter_map(|command| match command {
                UiCommand::SetPruneAfterDays(days) => Some(days),
                _ => None,
            })
            .collect();
        assert_eq!(sent, vec![365, 0], "a year, then never");
        assert!(drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == "Saved levels are kept until you forget them."));
        assert!(
            !ui.tab_to(&mut s, "Keep entries longer"),
            "never is the end"
        );
    }

    #[test]
    fn clean_up_now_removes_what_is_due_after_confirmation() {
        let (mut s, rx, _dialogs) = profiles_state(vec![]);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        activate(&mut ui, &mut s, "Clean up now");
        assert_eq!(s.cleanup_confirm, Some(90));
        assert!(rx.try_iter().next().is_none(), "nothing before confirming");
        activate(&mut ui, &mut s, "Keep the entries");
        assert_eq!(s.cleanup_confirm, None);

        activate(&mut ui, &mut s, "Clean up now");
        activate(&mut ui, &mut s, "Remove 1 entry");
        assert!(rx
            .try_iter()
            .any(|command| matches!(command, UiCommand::SetPruneAfterDays(90))));
    }

    #[test]
    fn with_nothing_due_clean_up_is_not_offered() {
        let (mut s, _rx, _dialogs) = profiles_state(vec![]);
        let mut snap = s.snapshot.clone().unwrap();
        snap.stored_entries = Arc::from(vec![transfer::unix_now()]);
        s.set_snapshot(snap);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        assert!(drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == "Nothing to remove"));
        assert!(!ui.tab_to(&mut s, "Clean up now"));
    }

    #[test]
    fn a_saved_row_says_when_its_app_was_last_seen() {
        let (mut s, _rx) = state_with_channel();
        let mut snap = snapshot(vec![endpoint("a", "Speakers")], Some("a"), vec![]);
        snap.saved = Arc::from(vec![SavedEntryView {
            endpoint: Arc::from("a"),
            process: Arc::from("vlc.exe"),
            volume: 0.3,
            muted: false,
            locked: false,
            seen_at: Some(transfer::unix_now() - 3 * DAY),
        }]);
        s.set_snapshot(snap);
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        assert!(drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == "Seen 3 days ago"));
    }

    /// Renders the settings view, the profiles view in its states and the
    /// import preview, for a person to look at. Off by default; run with
    /// `RESONANCE_PREVIEW_DIR=<dir> cargo test -p resonance-ui profiles_previews -- --ignored`.
    #[test]
    #[ignore = "writes preview images; run by hand"]
    fn profiles_previews() {
        let Some(dir) = std::env::var_os("RESONANCE_PREVIEW_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("preview directory");
        let backdrop = Color32::from_rgb(0x5A, 0x6B, 0x7C);

        for (theme_name, mode, theme_id, accent) in [
            ("violet-dark", ThemeMode::Dark, ThemeId::Violet, None),
            (
                "forest-gold-light",
                ThemeMode::Light,
                ThemeId::Forest,
                Some(AccentId::Gold),
            ),
        ] {
            let (mut s, _rx, _dialogs) = profiles_state(vec![]);
            s.shared.appearance.set_mode(mode);
            s.shared.appearance.set_theme(theme_id);
            s.shared.appearance.set_accent(accent);
            let mut snap = s.snapshot.clone().unwrap();
            let now = transfer::unix_now();
            let mut entries: Vec<u64> = (0..21).map(|i| now - i * 3 * DAY).collect();
            entries.extend([now - 200 * DAY, now - 240 * DAY, now - 400 * DAY]);
            snap.stored_entries = entries.into();
            snap.stored_devices = 3;
            s.set_snapshot(snap);
            let mut preview = Preview::new(&s);
            let mut shot = |s: &mut OverlayState, name: &str| {
                preview.write(s, backdrop, &dir.join(format!("{name}-{theme_name}.bmp")));
            };

            s.view = View::Settings;
            shot(&mut s, "settings");

            s.view = View::Profiles;
            s.transfer.status = Some(transfer::Status::Done(transfer::Message::SavedTo(
                "resonance-profiles-2026-12-07.json".to_owned(),
            )));
            shot(&mut s, "profiles");

            s.cleanup_confirm = Some(30);
            s.transfer.status = Some(transfer::Status::Failed(transfer::Message::Problem(
                ImportProblem::WrongFormat,
            )));
            shot(&mut s, "profiles-confirm");
            s.cleanup_confirm = None;
            s.transfer.status = None;

            s.transfer.pending = Some(transfer::PendingImport::for_preview(
                "resonance-profiles-2026-11-30.json",
                ImportSummary {
                    endpoints: 3,
                    entries: 24,
                    new_entries: 18,
                    replaced_entries: 6,
                    has_settings: true,
                    changed_routes: 2,
                    replace_routes: 3,
                },
            ));
            s.view = View::ImportPreview;
            shot(&mut s, "import-merge");
            if let Some(pending) = s.transfer.pending.as_mut() {
                pending.mode = ImportMode::Replace;
                pending.import_settings = true;
            }
            shot(&mut s, "import-replace");
            if let Some(pending) = s.transfer.pending.as_mut() {
                pending.summary.has_settings = false;
                pending.mode = ImportMode::Merge;
            }
            shot(&mut s, "import-no-settings");
            s.transfer.pending = None;

            // Saved rows with when each was last seen.
            let mut quiet = rules_snapshot(true);
            quiet.live_sessions = quiet.live_sessions[..1].to_vec().into();
            let seen = [3 * DAY, 45 * DAY, 400 * DAY];
            quiet.saved = quiet
                .saved
                .iter()
                .enumerate()
                .map(|(index, entry)| SavedEntryView {
                    seen_at: Some(now - seen[index % seen.len()]),
                    ..entry.clone()
                })
                .collect::<Vec<_>>()
                .into();
            s.set_snapshot(quiet);
            s.view = View::Apps;
            shot(&mut s, "saved-seen");
        }
    }

    // ------------------------------------------------- device priority

    fn device(id: &str, name: &str, present: bool) -> PriorityDevice {
        PriorityDevice {
            id: Arc::from(id),
            name: Arc::from(name),
            present,
        }
    }

    /// Speakers, headphones (the default) and a monitor present; an output
    /// list of a USB headset that is unplugged, the headphones and the
    /// speakers; two microphones on the input side, nothing listed.
    fn priority_snapshot(enabled: bool) -> Snapshot {
        use resonance_core::messages::PrioritySnapshot;
        let mut snap = snapshot(
            vec![
                endpoint("a", "Speakers (Realtek(R) Audio)"),
                endpoint("b", "Headphones (WH-1000XM4)"),
                endpoint("c", "LG HDR 4K (NVIDIA High Definition Audio)"),
            ],
            Some("b"),
            vec![],
        );
        snap.priority = Arc::new(PrioritySnapshot {
            outputs: PriorityView {
                enabled,
                devices: vec![
                    device("u", "USB Headset (Logitech G Pro X)", false),
                    device("b", "Headphones (WH-1000XM4)", true),
                    device("a", "Speakers (Realtek(R) Audio)", true),
                ],
                others: vec![
                    device("c", "LG HDR 4K (NVIDIA High Definition Audio)", true),
                    device("d", "Dock (USB Audio Device)", false),
                ],
                status: if enabled {
                    PriorityStatus::Following(Arc::from("b"))
                } else {
                    PriorityStatus::Off
                },
            },
            inputs: PriorityView {
                enabled: false,
                devices: Vec::new(),
                others: vec![
                    device("m", "Microphone (Realtek(R) Audio)", true),
                    device("h", "Headset Microphone (WH-1000XM4)", true),
                ],
                status: PriorityStatus::Off,
            },
            last_event: None,
            sequence: 0,
        });
        snap
    }

    fn priority_state(
        enabled: bool,
    ) -> (
        OverlayState,
        crossbeam_channel::Receiver<UiCommand>,
        Headless,
    ) {
        let (mut s, rx) = state_with_channel();
        s.set_snapshot(priority_snapshot(enabled));
        s.view = View::Priority;
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        (s, rx, ui)
    }

    /// The list the next command sends, if it is a priority command.
    fn sent_list(
        rx: &crossbeam_channel::Receiver<UiCommand>,
    ) -> Option<(DataFlow, bool, Vec<String>)> {
        rx.try_iter().last().and_then(|command| match command {
            UiCommand::SetDevicePriority {
                flow,
                enabled,
                devices,
            } => Some((
                flow,
                enabled,
                devices.iter().map(|d| d.to_string()).collect(),
            )),
            _ => None,
        })
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn the_settings_offer_device_priority_only_while_switching_is_available() {
        let (mut s, _rx) = state_with_channel();
        s.view = View::Settings;
        let mut ui = Headless::new();
        let mut off = priority_snapshot(false);
        off.switching_available = false;
        s.set_snapshot(off);
        ui.frame(&mut s, Vec::new());
        assert!(!drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == "Device priority"));

        s.set_snapshot(priority_snapshot(true));
        assert!(drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == "Device priority"));
        ui.frame(&mut s, Vec::new());
        assert!(ui.tab_to(&mut s, "Device priority, Outputs"));
        ui.press(&mut s, egui::Key::Enter);
        assert_eq!(s.view, View::Priority);

        // Escape returns to the row that opened it, the card scrolled to
        // keep it in sight.
        let gained = ui.press(&mut s, egui::Key::Escape);
        assert_eq!(s.view, View::Settings);
        assert!(
            gained
                .iter()
                .any(|label| label == "Device priority, Outputs"),
            "focus lands on the Device priority row, got {gained:?}"
        );
        // Everything below it is still reachable from the keyboard.
        assert!(ui.tab_to(&mut s, "Opaque mode"));
    }

    #[test]
    fn the_switch_turns_the_rule_on_for_the_list_shown() {
        let (mut s, rx, mut ui) = priority_state(false);
        assert!(ui.tab_to(&mut s, "Switch outputs automatically"));
        ui.press(&mut s, egui::Key::Space);
        assert_eq!(
            sent_list(&rx),
            Some((DataFlow::Render, true, ids(&["u", "b", "a"])))
        );

        // The inputs have a switch and a list of their own.
        s.priority_flow = DataFlow::Capture;
        ui.frame(&mut s, Vec::new());
        assert!(ui.tab_to(&mut s, "Switch inputs automatically"));
        ui.press(&mut s, egui::Key::Space);
        assert_eq!(sent_list(&rx), Some((DataFlow::Capture, true, Vec::new())));
    }

    #[test]
    fn rows_move_with_their_buttons_and_from_the_keyboard() {
        let (mut s, rx, mut ui) = priority_state(true);
        // The first row cannot move up, the last cannot move down.
        assert!(!ui.tab_to(&mut s, "Move USB Headset up"));
        assert!(ui.tab_to(&mut s, "Move USB Headset down"));
        ui.press(&mut s, egui::Key::Enter);
        assert_eq!(
            sent_list(&rx),
            Some((DataFlow::Render, true, ids(&["b", "u", "a"])))
        );

        // A second move starts from the first one's result, though no
        // snapshot has carried it yet; Ctrl+Down moves the focused row.
        let ctrl_down = |pressed| egui::Event::Key {
            key: egui::Key::ArrowDown,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::CTRL,
        };
        ui.frame(&mut s, vec![ctrl_down(true), ctrl_down(false)]);
        ui.frame(&mut s, Vec::new());
        assert_eq!(
            sent_list(&rx),
            Some((DataFlow::Render, true, ids(&["b", "a", "u"])))
        );
        // At the bottom now, its focus moved to the arrow that still works.
        let focused = ui.focused();
        ui.frame(&mut s, Vec::new());
        assert_eq!(ui.focused(), focused);
        let gained = ui.press(&mut s, egui::Key::Enter);
        assert!(gained.is_empty() || !gained.iter().any(|l| l.contains("down")));
        assert_eq!(
            sent_list(&rx),
            Some((DataFlow::Render, true, ids(&["b", "u", "a"])))
        );

        // A snapshot that carries the change takes over from it.
        let mut carried = priority_snapshot(true);
        let mut priority = (*carried.priority).clone();
        priority.outputs.devices = vec![
            device("b", "Headphones (WH-1000XM4)", true),
            device("u", "USB Headset (Logitech G Pro X)", false),
            device("a", "Speakers (Realtek(R) Audio)", true),
        ];
        carried.priority = Arc::new(priority);
        s.set_snapshot(carried);
        assert!(s.priority_sent.iter().all(Option::is_none));
    }

    /// Two edits sent before either is carried: the snapshot carrying the
    /// first does not hide the second, and a third edit builds on it.
    #[test]
    fn quick_edits_build_on_each_other_until_the_last_is_carried() {
        let (mut s, rx, _ui) = priority_state(true);
        let with_outputs = |devices: Vec<PriorityDevice>| {
            let mut snap = priority_snapshot(true);
            let mut priority = (*snap.priority).clone();
            priority.outputs.devices = devices;
            snap.priority = Arc::new(priority);
            snap
        };
        let (u, b, a) = (
            device("u", "USB Headset (Logitech G Pro X)", false),
            device("b", "Headphones (WH-1000XM4)", true),
            device("a", "Speakers (Realtek(R) Audio)", true),
        );
        s.move_priority(DataFlow::Render, &Arc::from("u"), 1);
        s.move_priority(DataFlow::Render, &Arc::from("u"), 1);
        assert_eq!(
            sent_list(&rx),
            Some((DataFlow::Render, true, ids(&["b", "a", "u"])))
        );

        // The backend has handled the first edit only.
        s.set_snapshot(with_outputs(vec![b.clone(), u.clone(), a.clone()]));
        let shown = |s: &OverlayState| {
            let (_, devices) = list_of(&s.priority_view(DataFlow::Render).unwrap());
            devices.iter().map(|d| d.to_string()).collect::<Vec<_>>()
        };
        assert_eq!(shown(&s), ids(&["b", "a", "u"]));
        s.remove_priority(DataFlow::Render, &Arc::from("b"));
        assert_eq!(
            sent_list(&rx),
            Some((DataFlow::Render, true, ids(&["a", "u"])))
        );

        // Carried at last: the snapshot takes over.
        s.set_snapshot(with_outputs(vec![a, u]));
        assert_eq!(shown(&s), ids(&["a", "u"]));
        assert!(s.priority_sent.iter().all(Option::is_none));
    }

    /// A snapshot showing a list that was neither sent nor there before
    /// means the backend made something else of the edit: it is shown as
    /// the backend has it.
    #[test]
    fn a_list_the_backend_changed_otherwise_is_shown_as_it_is() {
        let (mut s, _rx, _ui) = priority_state(true);
        s.move_priority(DataFlow::Render, &Arc::from("u"), 1);
        let mut other = priority_snapshot(true);
        let mut priority = (*other.priority).clone();
        priority.outputs.devices.truncate(1);
        other.priority = Arc::new(priority);
        s.set_snapshot(other);
        assert!(s.priority_sent.iter().all(Option::is_none));
        assert_eq!(s.priority_view(DataFlow::Render).unwrap().devices.len(), 1);
    }

    #[test]
    fn a_device_is_added_at_the_end_and_removed_from_its_row() {
        let (mut s, rx, mut ui) = priority_state(true);
        assert!(ui.tab_to(&mut s, "Add LG HDR 4K to the list"));
        ui.press(&mut s, egui::Key::Enter);
        assert_eq!(
            sent_list(&rx),
            Some((DataFlow::Render, true, ids(&["u", "b", "a", "c"])))
        );

        assert!(ui.tab_to(&mut s, "Remove Headphones from the list"));
        ui.press(&mut s, egui::Key::Enter);
        assert_eq!(
            sent_list(&rx),
            Some((DataFlow::Render, true, ids(&["u", "a", "c"])))
        );
    }

    /// A device that is unplugged keeps its place and says so; the default
    /// is marked; what the rule does is spelled out under its switch.
    #[test]
    fn absent_devices_and_the_default_are_marked() {
        let (mut s, _rx, mut ui) = priority_state(true);
        let texts = drawn_texts(&mut ui, &mut s);
        assert_eq!(
            texts.iter().filter(|t| *t == "Not connected").count(),
            2,
            "the unplugged headset in the list and the dock to add: {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "Default"));
        assert!(texts
            .iter()
            .any(|t| t.starts_with("Headphones is the first one connected")));
    }

    #[test]
    fn without_switching_the_view_explains_instead_of_listing() {
        let (mut s, rx, mut ui) = priority_state(true);
        let mut off = priority_snapshot(true);
        off.switching_available = false;
        s.set_snapshot(off);
        let texts = drawn_texts(&mut ui, &mut s);
        assert!(texts.iter().any(|t| t == "Switching is unavailable"));
        assert!(!ui.tab_to(&mut s, "Switch outputs automatically"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn every_status_reads_as_a_sentence() {
        let mut view = priority_snapshot(true).priority.outputs.clone();
        for (status, start) in [
            (PriorityStatus::Off, "Off."),
            (PriorityStatus::Empty, "Add the devices"),
            (PriorityStatus::NoneConnected, "None of these"),
            (PriorityStatus::Following(Arc::from("b")), "Headphones is"),
            (
                PriorityStatus::Following(Arc::from("a")),
                "Switching to Speakers",
            ),
            (
                PriorityStatus::Manual(Arc::from("a")),
                "Speakers was chosen by hand",
            ),
            (
                PriorityStatus::Manual(Arc::from("zz")),
                "Another output was chosen",
            ),
            (PriorityStatus::Paused, "Paused:"),
        ] {
            view.status = status;
            let text =
                priority_status_text(Lang::En, &view, DataFlow::Render, Some(&Arc::from("b")));
            assert!(text.starts_with(start), "{text}");
            assert!(text.ends_with('.'), "{text}");
        }
    }

    /// Renders the settings view and the device priority view in their
    /// states, for a person to look at. Off by default; run with
    /// `RESONANCE_PREVIEW_DIR=<dir> cargo test -p resonance-ui priority_previews -- --ignored`.
    #[test]
    #[ignore = "writes preview images; run by hand"]
    fn priority_previews() {
        let Some(dir) = std::env::var_os("RESONANCE_PREVIEW_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("preview directory");
        let backdrop = Color32::from_rgb(0x5A, 0x6B, 0x7C);

        for (theme_name, mode, theme_id, accent) in [
            ("violet-dark", ThemeMode::Dark, ThemeId::Violet, None),
            (
                "forest-gold-light",
                ThemeMode::Light,
                ThemeId::Forest,
                Some(AccentId::Gold),
            ),
        ] {
            let (mut s, _rx) = state_with_channel();
            s.shared.appearance.set_mode(mode);
            s.shared.appearance.set_theme(theme_id);
            s.shared.appearance.set_accent(accent);
            let mut preview = Preview::new(&s);
            let mut shot = |s: &mut OverlayState, name: &str| {
                preview.write(s, backdrop, &dir.join(format!("{name}-{theme_name}.bmp")));
            };

            s.set_snapshot(priority_snapshot(true));
            s.view = View::Settings;
            shot(&mut s, "settings-priority");

            s.view = View::Priority;
            shot(&mut s, "priority-outputs");

            s.set_snapshot(priority_snapshot(false));
            shot(&mut s, "priority-off");

            let mut manual = priority_snapshot(true);
            let mut priority = (*manual.priority).clone();
            priority.outputs.status = PriorityStatus::Manual(Arc::from("a"));
            manual.priority = Arc::new(priority);
            s.set_snapshot(manual);
            shot(&mut s, "priority-manual");

            s.set_snapshot(priority_snapshot(true));
            s.priority_flow = DataFlow::Capture;
            shot(&mut s, "priority-inputs-empty");
            s.priority_flow = DataFlow::Render;
        }
    }

    // ------------------------------------------------------- languages

    /// The setting that pins `lang`.
    fn setting_for(lang: Lang) -> Language {
        match lang {
            Lang::En => Language::English,
            Lang::Tr => Language::Turkish,
            Lang::De => Language::German,
            Lang::Fr => Language::French,
            Lang::Es => Language::Spanish,
        }
    }

    /// Hardware names and file names that only the fixtures' long device
    /// names and files carry. A line holding one may be cut short by design:
    /// it is the user's own data, not the interface's words.
    const FIXTURE_DATA: &[&str] = &[
        "Realtek",
        "WH-1000XM4",
        "NVIDIA",
        "Logitech",
        "USB Audio Device",
        "resonance-profiles-",
    ];

    /// Device names standing alone, as a shortcut row names its device: the
    /// user's data, which a long combination beside it may cut short.
    const FIXTURE_NAMES: &[&str] = &["Speakers", "Headphones", "LG HDR 4K", "USB Dock"];

    /// Walks every view, and every state of one whose words differ, calling
    /// `shot` with a name for each. The `key` views are the ones worth
    /// looking at in every language and theme.
    fn tour(s: &mut OverlayState, shot: &mut dyn FnMut(&mut OverlayState, &str, bool)) {
        let now = transfer::unix_now();

        // The apps: playing, a muted app, rules, the list of outputs.
        let mut playing = rules_snapshot(true);
        let mut sessions = playing.live_sessions.to_vec();
        sessions[2].muted = true;
        sessions[2].state = SessionState::Inactive;
        playing.live_sessions = sessions.into();
        s.view = View::Apps;
        s.set_snapshot(playing.clone());
        shot(s, "apps", true);
        s.toggle_rules(RulesRow::Session(Arc::from("s1")));
        shot(s, "apps-rules", true);
        s.output_list_open = true;
        shot(s, "apps-outputs", false);
        s.output_list_open = false;
        s.set_snapshot(rules_snapshot(false));
        s.toggle_rules(RulesRow::Session(Arc::from("s2")));
        shot(s, "apps-routing-unavailable", false);
        s.rules_open = None;

        // Saved rows of apps not playing, with when each was last seen.
        let mut quiet = rules_snapshot(true);
        quiet.live_sessions = quiet.live_sessions[..1].to_vec().into();
        let seen = [0, DAY, 6 * DAY, 21 * DAY, 95 * DAY, 400 * DAY];
        quiet.saved = quiet
            .saved
            .iter()
            .enumerate()
            .map(|(index, entry)| SavedEntryView {
                seen_at: Some(now - seen[index % seen.len()]),
                ..entry.clone()
            })
            .collect::<Vec<_>>()
            .into();
        s.set_snapshot(quiet.clone());
        shot(s, "apps-saved", false);
        for days in [DAY, 21 * DAY, 400 * DAY] {
            let mut aged = quiet.clone();
            aged.saved = aged
                .saved
                .iter()
                .map(|entry| SavedEntryView {
                    seen_at: Some(now - days),
                    ..entry.clone()
                })
                .collect::<Vec<_>>()
                .into();
            s.set_snapshot(aged);
            shot(s, &format!("apps-saved-{}", days / DAY), false);
        }

        // Nothing playing, with saved levels waiting; a non-default tab.
        let mut empty = rules_snapshot(true);
        empty.live_sessions = Arc::from(Vec::new());
        s.set_snapshot(empty);
        shot(s, "apps-empty", false);
        s.select(Arc::from("b"));
        shot(s, "apps-other-device", false);
        s.selected_endpoint = None;

        // Profile-only mode.
        let mut profile_only = playing.clone();
        profile_only.switching_available = false;
        s.set_snapshot(profile_only.clone());
        shot(s, "apps-profile-only", false);

        // The inputs: two apps recording, an idle microphone, none at all.
        s.set_snapshot(input_snapshot());
        s.set_flow(DataFlow::Capture);
        shot(s, "apps-input", true);
        s.select(Arc::from("m2"));
        shot(s, "apps-input-idle", false);
        let mut one = input_snapshot();
        one.live_sessions = one
            .live_sessions
            .iter()
            .filter(|session| session.instance.as_ref() != "i2")
            .cloned()
            .collect::<Vec<_>>()
            .into();
        s.selected_input = None;
        s.set_snapshot(one);
        shot(s, "apps-input-one", false);
        s.set_snapshot(rules_snapshot(true));
        shot(s, "apps-no-inputs", false);
        s.set_flow(DataFlow::Render);
        s.set_snapshot(snapshot(Vec::new(), None, Vec::new()));
        shot(s, "apps-no-outputs", false);
        s.snapshot = None;
        shot(s, "apps-starting", false);

        // Settings, with device priority offered and without.
        s.set_snapshot(priority_snapshot(true));
        s.view = View::Settings;
        shot(s, "settings", true);
        s.set_snapshot(profile_only);
        shot(s, "settings-profile-only", false);
        for (name, status) in update_statuses() {
            s.shared.updates.set_status(status);
            shot(s, &format!("settings-updates-{name}"), false);
        }
        s.shared.updates.set_status(update::Status::Idle);

        // Shortcuts: key caps with named keys, the recorder, every notice.
        let mut keys = priority_snapshot(true);
        let mut known = keys.endpoints.to_vec();
        known.push(EndpointView {
            id: Arc::from("z"),
            friendly_name: Arc::from("USB Dock"),
            state: EndpointState::NotPresent,
            flow: Some(DataFlow::Render),
        });
        keys.known_endpoints = known.into();
        s.set_snapshot(keys.clone());
        s.view = View::Shortcuts;
        s.start_recording(ShortcutAction::CycleDevice);
        s.store_recorded(HotkeyConfig {
            ctrl: true,
            alt: true,
            shift: false,
            win: false,
            key: 0x4E,
        });
        s.start_recording(to("b"));
        s.store_recorded(HotkeyConfig {
            ctrl: true,
            alt: false,
            shift: true,
            win: false,
            key: 0x7B,
        });
        shot(s, "shortcuts", true);
        s.start_recording(to("a"));
        shot(s, "shortcuts-recording", false);
        for (name, text) in [
            (
                "unsupported",
                NoticeText::Fixed(Key::ShortcutKeyNotSupported),
            ),
            ("modifier", NoticeText::Fixed(Key::ShortcutModifierRequired)),
            ("in-use", NoticeText::Fixed(Key::ShortcutInUseByApp)),
            ("nothing", NoticeText::Fixed(Key::ShortcutNothingReceived)),
            ("failed", NoticeText::Fixed(Key::ShortcutUpdateFailed)),
            (
                "used-for-panel",
                NoticeText::UsedFor(ShortcutAction::OpenPanel),
            ),
            (
                "used-for-next",
                NoticeText::UsedFor(ShortcutAction::CycleDevice),
            ),
            ("used-for-device", NoticeText::UsedFor(to("b"))),
        ] {
            s.notice = Some(Notice {
                action: to("a"),
                text,
            });
            shot(s, &format!("shortcuts-{name}"), name == "nothing");
        }
        s.cancel_recording();
        let mut no_switching = keys;
        no_switching.switching_available = false;
        s.set_snapshot(no_switching);
        shot(s, "shortcuts-profile-only", false);

        // Appearance, with the theme's own accent and a named one.
        s.view = View::Appearance;
        let accent = s.shared.appearance.accent();
        s.shared.appearance.set_accent(None);
        shot(s, "appearance", true);
        for theme in ThemeId::ALL {
            s.shared.appearance.set_theme(theme);
            shot(s, "appearance-theme", false);
        }
        s.shared.appearance.set_theme(ThemeId::Violet);
        for choice in AccentId::ALL {
            s.shared.appearance.set_accent(Some(choice));
            shot(s, "appearance-accent", false);
        }
        s.shared.appearance.set_accent(accent);

        // Profiles: every report, a cleanup to confirm, no cleanup at all.
        let mut stored = snapshot(vec![endpoint("a", "Speakers")], Some("a"), vec![]);
        let mut entries: Vec<u64> = (0..21).map(|i| now - i * 3 * DAY).collect();
        entries.extend([now - 200 * DAY, now - 240 * DAY, now - 400 * DAY]);
        stored.stored_entries = entries.into();
        stored.stored_devices = 3;
        s.set_snapshot(stored.clone());
        s.view = View::Profiles;
        s.transfer.status = Some(transfer::Status::Done(transfer::Message::SavedTo(
            "backup.json".to_owned(),
        )));
        shot(s, "profiles", true);
        for (index, message) in [
            transfer::Message::Imported {
                entries: 1,
                new: 1,
                replaced: 0,
                settings: false,
            },
            transfer::Message::Imported {
                entries: 12,
                new: 3,
                replaced: 9,
                settings: true,
            },
            transfer::Message::SaveDialogFailed,
            transfer::Message::OpenDialogFailed,
            transfer::Message::NothingToExport,
            transfer::Message::TooManyToExport,
            transfer::Message::ProtectedFile("profiles.json".to_owned()),
            transfer::Message::CouldNotSave("backup.json".to_owned()),
            transfer::Message::CouldNotRead("backup.json".to_owned()),
            transfer::Message::FileTooLarge("backup.json".to_owned()),
            transfer::Message::CouldNotStart,
            transfer::Message::NoAnswer,
            transfer::Message::Problem(ImportProblem::NotJson),
            transfer::Message::Problem(ImportProblem::WrongFormat),
            transfer::Message::Problem(ImportProblem::UnsupportedVersion(4)),
            transfer::Message::Problem(ImportProblem::UnsupportedVersion(u32::MAX)),
            transfer::Message::Problem(ImportProblem::Empty),
            transfer::Message::Problem(ImportProblem::TooLarge),
            transfer::Message::Problem(ImportProblem::NotSaved),
        ]
        .into_iter()
        .enumerate()
        {
            s.transfer.status = Some(transfer::Status::Failed(message));
            shot(s, &format!("profiles-status-{index}"), false);
        }
        s.transfer.status = None;
        s.cleanup_confirm = Some(30);
        shot(s, "profiles-confirm", true);
        s.cleanup_confirm = Some(7);
        shot(s, "profiles-confirm-many", false);
        s.cleanup_confirm = None;
        for days in [0, 7, 365] {
            s.prune_days_sent = Some(days);
            shot(s, &format!("profiles-cleanup-{days}"), false);
        }
        s.prune_days_sent = None;
        let mut single = stored.clone();
        single.stored_entries = Arc::from(vec![now - 400 * DAY]);
        single.stored_devices = 1;
        s.set_snapshot(single);
        shot(s, "profiles-one", false);
        let mut nothing = stored;
        nothing.stored_entries = Arc::from(Vec::new());
        nothing.stored_devices = 0;
        s.set_snapshot(nothing);
        shot(s, "profiles-none", false);

        // An import's preview: merge, replace with settings, no settings.
        s.transfer.pending = Some(transfer::PendingImport::for_preview(
            "backup.json",
            ImportSummary {
                endpoints: 3,
                entries: 24,
                new_entries: 18,
                replaced_entries: 6,
                has_settings: true,
                changed_routes: 1,
                replace_routes: 3,
            },
        ));
        s.view = View::ImportPreview;
        shot(s, "import-merge", false);
        if let Some(pending) = s.transfer.pending.as_mut() {
            pending.mode = ImportMode::Replace;
            pending.import_settings = true;
        }
        shot(s, "import-replace", true);
        if let Some(pending) = s.transfer.pending.as_mut() {
            pending.summary = ImportSummary {
                endpoints: 1,
                entries: 1,
                new_entries: 0,
                replaced_entries: 1,
                has_settings: false,
                changed_routes: 0,
                replace_routes: 0,
            };
            pending.mode = ImportMode::Merge;
        }
        shot(s, "import-no-settings", false);
        s.transfer.busy = Some(Busy::Importing);
        shot(s, "import-busy", false);
        s.transfer.busy = None;
        s.transfer.pending = None;

        // Device priority: every status of the outputs, the inputs, and
        // no switching at all.
        s.view = View::Priority;
        s.set_snapshot(priority_snapshot(true));
        shot(s, "priority", true);
        for (name, status) in [
            ("off", PriorityStatus::Off),
            ("empty", PriorityStatus::Empty),
            ("none", PriorityStatus::NoneConnected),
            ("switching", PriorityStatus::Following(Arc::from("a"))),
            ("manual", PriorityStatus::Manual(Arc::from("a"))),
            ("manual-gone", PriorityStatus::Manual(Arc::from("zz"))),
            ("paused", PriorityStatus::Paused),
        ] {
            let mut snap = priority_snapshot(name != "off");
            let mut priority = (*snap.priority).clone();
            priority.outputs.status = status;
            snap.priority = Arc::new(priority);
            s.set_snapshot(snap);
            shot(s, &format!("priority-{name}"), name == "manual");
        }
        let mut one = priority_snapshot(true);
        let mut priority = (*one.priority).clone();
        priority.outputs.devices.truncate(1);
        priority.outputs.others.clear();
        one.priority = Arc::new(priority);
        s.set_snapshot(one);
        shot(s, "priority-one", false);
        s.set_snapshot(priority_snapshot(true));
        s.priority_flow = DataFlow::Capture;
        shot(s, "priority-inputs", false);
        s.priority_flow = DataFlow::Render;
        let mut unavailable = priority_snapshot(true);
        unavailable.switching_available = false;
        s.set_snapshot(unavailable);
        shot(s, "priority-unavailable", false);

        // The language view.
        s.view = View::Language;
        shot(s, "language", true);
        s.view = View::Apps;
    }

    /// Every view, in every state whose words differ, keeps each line of the
    /// interface's own words whole in every language: nothing is cut short
    /// with an ellipsis. Drawn with the embedded face, which runs wider than
    /// the system's, so what fits here fits on screen.
    #[test]
    fn every_view_fits_in_every_language() {
        let mut cut = Vec::new();
        for lang in Lang::ALL {
            let (mut s, _rx) = state_with_channel();
            s.shared.set_language(setting_for(lang));
            let mut ui = Headless::new();
            tour(&mut s, &mut |s, name, _| {
                ui.frame(s, Vec::new());
                CUT_SHORT.with(|cut| cut.borrow_mut().clear());
                ui.frame(s, Vec::new());
                let found = CUT_SHORT.with(|cut| std::mem::take(&mut *cut.borrow_mut()));
                cut.extend(
                    found
                        .into_iter()
                        .filter(|text| !FIXTURE_DATA.iter().any(|data| text.contains(data)))
                        .filter(|text| !FIXTURE_NAMES.contains(&text.as_str()))
                        .map(|text| format!("{lang:?} {name}: {text}")),
                );
            });
        }
        cut.sort();
        cut.dedup();
        assert!(cut.is_empty(), "cut short:\n{}", cut.join("\n"));
    }

    // --------------------------------------------------------- updates

    /// Every state the updates card can be in, by name.
    fn update_statuses() -> Vec<(&'static str, update::Status)> {
        let next = update::Version::parse("v12.40.100").expect("a version");
        vec![
            ("idle", update::Status::Idle),
            ("checking", update::Status::Checking),
            ("up-to-date", update::Status::UpToDate),
            (
                "available",
                update::Status::Available(update::Release {
                    version: next,
                    page: update::LATEST_RELEASE_PAGE.to_owned(),
                }),
            ),
            ("offline", update::Status::Failed(Failure::Offline)),
            ("rate-limited", update::Status::Failed(Failure::RateLimited)),
            ("unexpected", update::Status::Failed(Failure::Unexpected)),
        ]
    }

    thread_local! {
        static OPENED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Stands in for the browser.
    fn record_opened(page: &str) {
        OPENED.with(|opened| opened.borrow_mut().push(page.to_owned()));
    }

    /// A settings view whose update check asks `fetch` instead of GitHub.
    fn updates_state(
        fetch: update::fake::Canned,
    ) -> (
        OverlayState,
        crossbeam_channel::Receiver<UiCommand>,
        Arc<update::fake::Canned>,
    ) {
        let (mut s, rx) = state_with_channel();
        let fetch = Arc::new(fetch);
        s.set_update_checker(Checker::with_fetch(
            Arc::clone(&s.shared),
            s.tx.clone(),
            Arc::new(std::sync::Mutex::new(None)),
            None,
            fetch.clone(),
        ));
        s.open_page = record_opened;
        s.set_snapshot(rules_snapshot(true));
        s.view = View::Settings;
        (s, rx, fetch)
    }

    /// The automatic check is off until it is turned on, and the switch is
    /// shared and stored.
    #[test]
    fn the_update_switch_is_off_until_turned_on_and_is_stored() {
        let (mut s, rx, fetch) = updates_state(update::fake::Canned::release("v0.0.1"));
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        assert!(!s.shared.updates.enabled());

        activate(&mut ui, &mut s, "Check for updates");
        assert!(s.shared.updates.enabled());
        assert!(rx
            .try_iter()
            .any(|command| matches!(command, UiCommand::SetCheckForUpdates(true))));
        // Turning it on asks nothing by itself: the check runs at startup.
        assert_eq!(fetch.calls.load(Ordering::Relaxed), 0);

        activate(&mut ui, &mut s, "Check for updates");
        assert!(!s.shared.updates.enabled());
        assert!(rx
            .try_iter()
            .any(|command| matches!(command, UiCommand::SetCheckForUpdates(false))));
    }

    /// "Check now" asks once, on its own thread, and says what it found.
    #[test]
    fn check_now_says_what_it_found() {
        let (mut s, rx, fetch) = updates_state(update::fake::Canned::release("v0.0.1"));
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        activate(&mut ui, &mut s, "Check for updates now");
        settle(&mut ui, &mut s, |s| {
            s.shared.updates.status() == update::Status::UpToDate
        });
        assert_eq!(fetch.calls.load(Ordering::Relaxed), 1);
        assert!(rx
            .try_iter()
            .any(|command| matches!(command, UiCommand::UpdateChecked(_))));
        let installed = update::Version::current().to_string();
        let expected = format!("Up to date (version {installed})");
        assert!(
            drawn_texts(&mut ui, &mut s).contains(&expected),
            "{expected}"
        );
    }

    /// A newer release is named, hinted at on the gear, and its page opens
    /// in the browser, closing the panel that would stay above it.
    #[test]
    fn a_newer_release_is_named_and_its_page_opens() {
        let (mut s, rx, _fetch) = updates_state(update::fake::Canned::release("v999.0.0"));
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());
        activate(&mut ui, &mut s, "Check for updates now");
        settle(&mut ui, &mut s, |s| {
            matches!(s.shared.updates.status(), update::Status::Available(_))
        });
        assert!(rx
            .try_iter()
            .any(|command| matches!(command, UiCommand::UpdateFound(ref v) if v == "999.0.0")));
        assert!(drawn_texts(&mut ui, &mut s).contains(&"Version 999.0.0 is available".to_owned()));

        activate(&mut ui, &mut s, "Open release page");
        assert_eq!(
            OPENED.with(|opened| opened.borrow().clone()),
            [update::LATEST_RELEASE_PAGE]
        );
        assert!(s.take_close_request());

        s.view = View::Apps;
        ui.frame(&mut s, Vec::new());
        assert!(ui.tab_to(&mut s, "Settings, update available"));
    }

    /// Every failure says which it was.
    #[test]
    fn a_failed_check_says_why() {
        let (mut s, _rx, _fetch) = updates_state(update::fake::Canned::release("v0.0.1"));
        let mut ui = Headless::new();
        for (failure, text) in [
            (Failure::Offline, "Could not reach GitHub"),
            (Failure::RateLimited, "GitHub limit reached; try later"),
            (Failure::Unexpected, "Unexpected answer from GitHub"),
        ] {
            s.shared.updates.set_status(update::Status::Failed(failure));
            assert!(
                drawn_texts(&mut ui, &mut s).contains(&text.to_owned()),
                "{text}"
            );
        }
    }

    /// Draws the settings view scrolled to its updates card, in every state,
    /// in English and Turkish, light and dark, for a person to look at. Off
    /// by default; run with
    /// `RESONANCE_PREVIEW_DIR=<dir> cargo test -p resonance-ui update_previews -- --ignored`.
    #[test]
    #[ignore = "writes preview images; run by hand"]
    fn update_previews() {
        let Some(dir) = std::env::var_os("RESONANCE_PREVIEW_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("preview directory");
        let backdrop = Color32::from_rgb(0x5A, 0x6B, 0x7C);
        for lang in [Lang::En, Lang::Tr, Lang::De] {
            for (variant, mode) in [("dark", ThemeMode::Dark), ("light", ThemeMode::Light)] {
                let (mut s, _rx) = state_with_channel();
                s.shared.set_language(setting_for(lang));
                s.shared.appearance.set_mode(mode);
                s.shared.updates.set_enabled(true);
                s.set_snapshot(priority_snapshot(true));
                let code = format!("{lang:?}").to_lowercase();
                for (name, status) in update_statuses() {
                    let mut preview = Preview::new(&s);
                    s.view = View::Settings;
                    s.shared.updates.set_status(status);
                    // Scrolled to the bottom, where the card is.
                    let wheel = egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: vec2(0.0, -2000.0),
                        modifiers: egui::Modifiers::NONE,
                        phase: egui::TouchPhase::Move,
                    };
                    let at = egui::Event::PointerMoved(pos2(170.0, 300.0));
                    for _ in 0..3 {
                        preview.frame(&mut s, vec![at.clone(), wheel.clone()]);
                    }
                    let file = format!("{code}-updates-{name}-{variant}.bmp");
                    preview.write(&mut s, backdrop, &dir.join(file));
                }
                // The gear's hint, on the apps view.
                let (_, available) = update_statuses().swap_remove(3);
                s.shared.updates.set_status(available);
                let mut preview = Preview::new(&s);
                s.view = View::Apps;
                s.set_snapshot(rules_snapshot(true));
                preview.write(
                    &mut s,
                    backdrop,
                    &dir.join(format!("{code}-updates-gear-{variant}.bmp")),
                );
            }
        }
    }

    /// Picking a language applies it at once — this frame's words and
    /// every other part of the interface — and asks the backend to keep it.
    #[test]
    fn a_language_picked_in_the_panel_applies_at_once() {
        let (mut s, rx) = state_with_channel();
        s.set_snapshot(rules_snapshot(true));
        s.view = View::Settings;
        let mut ui = Headless::new();
        ui.frame(&mut s, Vec::new());

        activate(&mut ui, &mut s, "Language, English");
        assert_eq!(s.view, View::Language);
        activate(&mut ui, &mut s, "Türkçe");

        assert_eq!(s.shared.language(), Language::Turkish);
        assert_eq!(s.lang(), Lang::Tr);
        assert!(
            rx.try_iter()
                .any(|command| matches!(command, UiCommand::SetLanguage(Language::Turkish))),
            "the choice is stored"
        );
        let texts = drawn_texts(&mut ui, &mut s);
        assert!(texts.iter().any(|t| t == "Dil"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Windows ile aynı"), "{texts:?}");

        // Escape lands back on the row, which now reads in Turkish.
        ui.press(&mut s, egui::Key::Escape);
        assert_eq!(s.view, View::Settings);
        let texts = drawn_texts(&mut ui, &mut s);
        assert!(texts.iter().any(|t| t == "Kısayollar"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Türkçe"), "{texts:?}");

        // Back to following Windows, which the tests take as English.
        s.view = View::Language;
        ui.frame(&mut s, Vec::new());
        activate(&mut ui, &mut s, "Windows ile aynı");
        assert_eq!(s.shared.language(), Language::System);
        assert_eq!(s.lang(), Lang::En);
        assert!(rx
            .try_iter()
            .any(|command| matches!(command, UiCommand::SetLanguage(Language::System))));
        ui.frame(&mut s, Vec::new());
        assert!(drawn_texts(&mut ui, &mut s).iter().any(|t| t == "Language"));
    }

    /// A report already on screen is reworded when the language changes,
    /// rather than staying in the one it was made in.
    #[test]
    fn a_report_follows_a_language_change() {
        let (mut s, _rx, _dialogs) = profiles_state(vec![]);
        s.transfer.status = Some(transfer::Status::Done(transfer::Message::SavedTo(
            "backup.json".to_owned(),
        )));
        let mut ui = Headless::new();
        assert!(drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == "Saved to backup.json."));
        s.set_language(Language::German);
        assert!(drawn_texts(&mut ui, &mut s)
            .iter()
            .any(|t| t == "In backup.json gespeichert."));
    }

    /// Draws the key views in every language, light and dark, for a person
    /// to look at; with `RESONANCE_PREVIEW_ALL` set, every state the fit
    /// test walks. Off by default; run with
    /// `RESONANCE_PREVIEW_DIR=<dir> cargo test -p resonance-ui language_previews -- --ignored`.
    #[test]
    #[ignore = "writes preview images; run by hand"]
    fn language_previews() {
        let Some(dir) = std::env::var_os("RESONANCE_PREVIEW_DIR") else {
            return;
        };
        let all = std::env::var_os("RESONANCE_PREVIEW_ALL").is_some();
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("preview directory");
        let backdrop = Color32::from_rgb(0x5A, 0x6B, 0x7C);

        for lang in Lang::ALL {
            for (variant, mode) in [("dark", ThemeMode::Dark), ("light", ThemeMode::Light)] {
                let (mut s, _rx) = state_with_channel();
                s.shared.set_language(setting_for(lang));
                s.shared.appearance.set_mode(mode);
                let mut preview = Preview::new(&s);
                let code = format!("{lang:?}").to_lowercase();
                let mut seen = std::collections::HashSet::new();
                tour(&mut s, &mut |s, name, key| {
                    if (key || all) && seen.insert(name.to_owned()) {
                        let file = format!("{code}-{name}-{variant}.bmp");
                        preview.write(s, backdrop, &dir.join(file));
                    }
                });
            }
        }
    }

    /// One saved level, one new entry: the panel's counted words read in
    /// the singular in French and Spanish.
    #[test]
    fn one_of_anything_reads_in_the_singular_in_the_panel() {
        assert_eq!(
            footer_summary(Lang::Fr, (0, 0, 1), "Enceintes"),
            "1 enregistré sur Enceintes"
        );
        assert_eq!(
            footer_summary(Lang::Es, (1, 1, 1), "Altavoces"),
            "1 de 1 guardado en Altavoces"
        );
        assert_eq!(
            footer_summary(Lang::Fr, (3, 0, 2), "Enceintes"),
            "0 sur 3 enregistré sur Enceintes"
        );

        let (mut s, _rx, _dialogs) = profiles_state(vec![]);
        let mut snap = s.snapshot.clone().unwrap();
        snap.stored_entries = Arc::from(vec![transfer::unix_now()]);
        s.set_snapshot(snap);
        let mut ui = Headless::new();
        for (language, saved, new, replaced) in [
            (Language::French, "1 enregistré", "nouvelle", "remplacée"),
            (Language::Spanish, "1 guardado", "nueva", "reemplazadas"),
        ] {
            s.shared.set_language(language);
            s.view = View::Settings;
            let texts = drawn_texts(&mut ui, &mut s);
            assert!(texts.iter().any(|t| t == saved), "{texts:?}");

            s.transfer.pending = Some(transfer::PendingImport::for_preview(
                "backup.json",
                ImportSummary {
                    endpoints: 1,
                    entries: 1,
                    new_entries: 1,
                    replaced_entries: 0,
                    has_settings: false,
                    changed_routes: 0,
                    replace_routes: 0,
                },
            ));
            s.view = View::ImportPreview;
            let texts = drawn_texts(&mut ui, &mut s);
            assert!(texts.iter().any(|t| t == new), "{texts:?}");
            assert!(texts.iter().any(|t| t == replaced), "{texts:?}");
            s.transfer.pending = None;
        }
    }

    // --------------------------------------------------- README screenshots

    /// The name Windows gives the README machine's device `id`, in the
    /// language a Windows set to `lang` would.
    fn readme_device(lang: Lang, id: &str) -> &'static str {
        match (lang, id) {
            (Lang::Tr, "spk") => "Hoparlörler (High Definition Audio Aygıtı)",
            (Lang::Tr, "hp") => "Kulaklık (Bluetooth)",
            (Lang::Tr, "usb") => "USB Kulaklık Seti (USB Ses Aygıtı)",
            (Lang::Tr, "mic") => "Mikrofon (High Definition Audio Aygıtı)",
            (Lang::Tr, "usbmic") => "Kulaklık Seti Mikrofonu (USB Ses Aygıtı)",
            (Lang::Tr, "tv") => "TV (HDMI Ses)",
            (_, "spk") => "Speakers (High Definition Audio Device)",
            (_, "hp") => "Headphones (Bluetooth)",
            (_, "usb") => "USB Headset (USB Audio Device)",
            (_, "mic") => "Microphone (High Definition Audio Device)",
            (_, "usbmic") => "Headset Microphone (USB Audio Device)",
            (_, "tv") => "TV (HDMI Audio)",
            _ => unreachable!("no such device: {id}"),
        }
    }

    /// Where the README machine's app `process` may be installed on this
    /// machine, most common first: the places its icon is read from. The
    /// screenshots therefore depend on what the rendering machine has
    /// installed; an app found nowhere keeps its initial tile.
    fn readme_installs(process: &str) -> Vec<Install> {
        let env = |name: &str| std::env::var_os(name).map(std::path::PathBuf::from);
        let under = |root: &str, rest: &str| env(root).map(|root| root.join(rest));
        let mut paths = Vec::new();
        let mut packaged = Vec::new();
        match process {
            "spotify.exe" => {
                paths.push(under("APPDATA", r"Spotify\Spotify.exe"));
                // The Microsoft Store build.
                packaged.push("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify");
            }
            "chrome.exe" => {
                let chrome = r"Google\Chrome\Application\chrome.exe";
                paths.push(under("ProgramFiles", chrome));
                paths.push(under("ProgramFiles(x86)", chrome));
                // Installed for one user only.
                paths.push(under("LOCALAPPDATA", chrome));
            }
            // Discord keeps each version in its own `app-<version>` folder.
            "discord.exe" => {
                let version = |name: &str| -> Option<Vec<u32>> {
                    name.strip_prefix("app-")?
                        .split('.')
                        .map(|part| part.parse().ok())
                        .collect()
                };
                let newest = under("LOCALAPPDATA", "Discord")
                    .and_then(|root| std::fs::read_dir(root).ok())
                    .into_iter()
                    .flatten()
                    .filter_map(Result::ok)
                    .filter_map(|entry| {
                        let name = entry.file_name().into_string().ok()?;
                        Some((version(&name)?, entry.path()))
                    })
                    .max_by(|a, b| a.0.cmp(&b.0))
                    .map(|(_, folder)| folder.join("Discord.exe"));
                paths.push(newest);
            }
            _ => {}
        }
        paths
            .into_iter()
            .flatten()
            .filter(|path| path.is_file())
            .map(|path| Install::Executable(path.to_string_lossy().into_owned()))
            .chain(packaged.into_iter().map(Install::Packaged))
            .collect()
    }

    /// The machine the README's screenshots show: three outputs and two
    /// microphones with plausible names, a few common apps, and nobody's
    /// real device or file.
    fn readme_snapshot(lang: Lang) -> Snapshot {
        use resonance_core::messages::PrioritySnapshot;
        let now = transfer::unix_now();
        let name = |id: &str| readme_device(lang, id);
        let mut snap = snapshot(
            vec![
                endpoint("spk", name("spk")),
                endpoint("hp", name("hp")),
                endpoint("usb", name("usb")),
            ],
            Some("hp"),
            vec![
                SessionView {
                    volume: 0.42,
                    pid: 1204,
                    ..session("s1", "spotify.exe", "hp")
                },
                SessionView {
                    volume: 0.8,
                    pid: 2310,
                    ..session("s2", "discord.exe", "hp")
                },
                SessionView {
                    volume: 0.65,
                    pid: 3388,
                    ..session("s3", "chrome.exe", "hp")
                },
            ],
        );
        let saved = |process: &str, volume: f32, locked: bool, seen: Option<u64>| SavedEntryView {
            endpoint: Arc::from("hp"),
            process: Arc::from(process),
            volume,
            muted: false,
            locked,
            seen_at: seen,
        };
        // Spotify's level is locked; Zoom is saved and not playing, so its row
        // shows the initial tile and needs no installed program.
        snap.saved = Arc::from(vec![
            saved("spotify.exe", 0.42, true, Some(now)),
            saved("discord.exe", 0.8, false, Some(now)),
            saved("zoom.exe", 0.55, false, Some(now - 2 * DAY)),
        ]);
        snap.routing_available = true;

        let microphone = |id: &str, name: &str| EndpointView {
            flow: Some(DataFlow::Capture),
            ..endpoint(id, name)
        };
        snap.capture_endpoints = Arc::from(vec![
            microphone("mic", name("mic")),
            microphone("usbmic", name("usbmic")),
        ]);
        snap.capture_default = Some(Arc::from("mic"));
        snap.capture_role_defaults = all_roles(Some("mic"));
        // Windows ties every app's microphone level to the microphone's own,
        // so the two read the same.
        let mut sessions = snap.live_sessions.to_vec();
        sessions.extend([
            SessionView {
                volume: 0.72,
                pid: 2310,
                ..session("i1", "discord.exe", "mic")
            },
            SessionView {
                volume: 0.72,
                pid: 3388,
                ..session("i2", "chrome.exe", "mic")
            },
        ]);
        snap.live_sessions = sessions.into();

        snap.priority = Arc::new(PrioritySnapshot {
            outputs: PriorityView {
                enabled: true,
                devices: vec![
                    device("hp", name("hp"), true),
                    device("usb", name("usb"), true),
                    device("spk", name("spk"), true),
                ],
                others: vec![device("tv", name("tv"), false)],
                status: PriorityStatus::Following(Arc::from("hp")),
            },
            inputs: PriorityView {
                enabled: false,
                devices: Vec::new(),
                others: vec![
                    device("mic", name("mic"), true),
                    device("usbmic", name("usbmic"), true),
                ],
                status: PriorityStatus::Off,
            },
            last_event: None,
            sequence: 0,
        });

        let mut entries: Vec<u64> = (0..14).map(|i| now - i * 2 * DAY).collect();
        entries.extend([now - 120 * DAY, now - 150 * DAY]);
        snap.stored_entries = entries.into();
        snap.stored_devices = 3;
        snap
    }

    /// A panel in `lang`, in `theme`'s `mode`, showing the README's machine
    /// fully opaque, with its device shortcuts set.
    fn readme_state(lang: Lang, mode: ThemeMode, theme: ThemeId) -> OverlayState {
        let (mut s, _rx) = state_with_channel();
        s.shared.set_language(setting_for(lang));
        s.shared.appearance.set_mode(mode);
        s.shared.appearance.set_theme(theme);
        s.shared.appearance.set_accent(None);
        s.set_opacity(1.0);
        s.set_snapshot(readme_snapshot(lang));
        s.start_recording(ShortcutAction::CycleDevice);
        s.store_recorded(HotkeyConfig {
            ctrl: true,
            alt: true,
            shift: false,
            win: false,
            key: 0x4E,
        });
        for (id, key) in [("hp", 0x31), ("spk", 0x32)] {
            s.start_recording(to(id));
            s.store_recorded(HotkeyConfig {
                ctrl: true,
                alt: true,
                shift: false,
                win: false,
                key,
            });
        }
        s
    }

    /// Draws the images the README shows: every view in light and dark, in
    /// English and Turkish, at twice the size of a 100% display; the six
    /// presets side by side; and the picture at the top. Off by default;
    /// run with
    /// `RESONANCE_PREVIEW_DIR=<dir> cargo test -p resonance-ui readme_previews -- --ignored`.
    #[test]
    #[ignore = "writes preview images; run by hand"]
    fn readme_previews() {
        let Some(dir) = std::env::var_os("RESONANCE_PREVIEW_DIR") else {
            return;
        };
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("preview directory");
        const SCALE: f32 = 2.0;

        for lang in [Lang::En, Lang::Tr] {
            let suffix = match lang {
                Lang::En => String::new(),
                other => format!("-{}", format!("{other:?}").to_lowercase()),
            };
            for (variant, mode) in [("light", ThemeMode::Light), ("dark", ThemeMode::Dark)] {
                let mut s = readme_state(lang, mode, ThemeId::Violet);
                let mut preview = Preview::scaled(&s, SCALE).with_sample_icons(&s);
                let mut shot = |s: &mut OverlayState, name: &str| {
                    let file = format!("{name}{suffix}-{variant}.png");
                    preview.write_png(s, &dir.join(file));
                };

                s.view = View::Apps;
                shot(&mut s, "panel-outputs");
                s.toggle_rules(RulesRow::Session(Arc::from("s1")));
                s.output_list_open = true;
                shot(&mut s, "app-rules");
                s.rules_open = None;
                s.output_list_open = false;
                s.set_flow(DataFlow::Capture);
                shot(&mut s, "panel-inputs");
                s.set_flow(DataFlow::Render);

                s.view = View::Settings;
                shot(&mut s, "settings");
                s.view = View::Shortcuts;
                shot(&mut s, "shortcuts");
                s.view = View::Appearance;
                shot(&mut s, "appearance");
                s.view = View::Profiles;
                s.transfer.status = Some(transfer::Status::Done(transfer::Message::SavedTo(
                    "resonance-profiles-2026-12-01.json".to_owned(),
                )));
                shot(&mut s, "profiles");
                s.transfer.status = None;
                s.view = View::Priority;
                shot(&mut s, "device-priority");
                s.view = View::Language;
                shot(&mut s, "language");

                // The settings scrolled down to the updates card, with a
                // newer release found.
                s.shared.updates.set_enabled(true);
                s.shared
                    .updates
                    .set_status(update::Status::Available(update::Release {
                        version: update::Version::parse("v0.2.0").expect("a version"),
                        page: update::LATEST_RELEASE_PAGE.to_owned(),
                    }));
                s.view = View::Settings;
                let mut preview = Preview::scaled(&s, SCALE);
                let wheel = egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(0.0, -2000.0),
                    modifiers: egui::Modifiers::NONE,
                    phase: egui::TouchPhase::Move,
                };
                let at = egui::Event::PointerMoved(pos2(170.0, 300.0));
                for _ in 0..3 {
                    preview.frame(&mut s, vec![at.clone(), wheel.clone()]);
                }
                preview.write_png(&mut s, &dir.join(format!("updates{suffix}-{variant}.png")));
            }
        }

        // The six presets, two to a row, in each variant.
        for (variant, mode) in [("light", ThemeMode::Light), ("dark", ThemeMode::Dark)] {
            let rasters: Vec<Raster> = ThemeId::ALL
                .iter()
                .map(|&theme| {
                    let mut s = readme_state(Lang::En, mode, theme);
                    Preview::new(&s)
                        .with_sample_icons(&s)
                        .rasterise(&mut s, None)
                })
                .collect();
            let (w, h, gap) = (rasters[0].width, rasters[0].height, 16);
            let placed: Vec<(usize, usize, &Raster)> = rasters
                .iter()
                .enumerate()
                .map(|(i, r)| ((i % 2) * (w + gap), (i / 2) * (h + gap), r))
                .collect();
            let rows = rasters.len().div_ceil(2);
            write_rasters_png(
                &dir.join(format!("themes-{variant}.png")),
                2 * w + gap,
                rows * h + (rows - 1) * gap,
                &placed,
            );
        }

        // The picture at the top: the outputs in dark beside an app's rules
        // in light, about 900 pixels wide.
        const HERO_SCALE: f32 = 1.25;
        for (lang, suffix) in [(Lang::En, ""), (Lang::Tr, "-tr")] {
            let mut dark = readme_state(lang, ThemeMode::Dark, ThemeId::Violet);
            let left = Preview::scaled(&dark, HERO_SCALE)
                .with_sample_icons(&dark)
                .rasterise(&mut dark, None);
            let mut light = readme_state(lang, ThemeMode::Light, ThemeId::Violet);
            light.toggle_rules(RulesRow::Session(Arc::from("s1")));
            light.output_list_open = true;
            let right = Preview::scaled(&light, HERO_SCALE)
                .with_sample_icons(&light)
                .rasterise(&mut light, None);
            let gap = 24;
            write_rasters_png(
                &dir.join(format!("hero-panel{suffix}.png")),
                left.width + gap + right.width,
                left.height,
                &[(0, 0, &left), (left.width + gap, 0, &right)],
            );
        }
    }
}
