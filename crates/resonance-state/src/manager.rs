//! State Manager — reducer, restore algorithm and write-behind debounce
//! for the audio session profile manager.
//!
//! [`StateManager`] is a pure state machine: it owns the authoritative
//! in-memory [`ProfileStore`], a non-persisted live view of the endpoints and
//! sessions the core currently sees, and it turns `AudioEvent` / `UiCommand`
//! traffic into [`Dispatch`]es (commands for the audio core) plus
//! [`PersistRequest`]s (work for the persistence thread).
//!
//! It owns no threads, no timers and no I/O:
//!
//! - the debounce deadline is evaluated against an `Instant` passed in by the
//!   caller ([`StateManager::take_persist_request`]), so the 300 ms window is
//!   testable without sleeping and without a background timer thread;
//! - the repository is only touched once, in [`StateManager::new`], to load the
//!   initial store. Saving is the persistence thread's job — this type merely
//!   hands out a cheap `Arc<ProfileStore>` snapshot when the window elapses.
//!
//! Two shapes deliberately differ from a literal reading of the spec:
//!
//! - the restore algorithm reads and writes a "current default endpoint", but
//!   the persisted `ProfileStore` has no such field: the current default is a
//!   property of the running machine, not of the saved profile. It therefore
//!   lives on the manager and is deliberately not persisted.
//! - `switch_generation` is kept entirely inside this type. `CoreCommand` has
//!   no generation field, so every emitted command is wrapped in a
//!   [`Dispatch`] carrying the generation it was produced under. Dropping
//!   stale work is the core's decision; this module only produces the
//!   information needed to make it.

use crate::priority::{Cause, Decision, PriorityRule, PRIORITY_COOLDOWN};
use crate::profile_transfer::{self, ImportError, ImportPreview, MergeMode};
use crate::repository::{ProfileRepository, RepoError};
use crate::rules::{LoopGuard, Reapply, RuleNotice, LOCK_COOLDOWN, LOCK_TOLERANCE};
use crate::store::{
    EndpointProfile, PriorityEntry, PriorityList, ProfileStore, SessionEntry, Settings,
    MAX_VERSION_TEXT, SCHEMA_VERSION, SEEN_SCHEMA_VERSION,
};
use crossbeam_channel::Sender;
use resonance_core::messages::{
    clamp_prune_days, has_stable_identity, AppRoute, AudioEvent, CoreCommand, DataFlow, EndpointId,
    EndpointState, EndpointView, HotkeyConfig, ImportMode, ImportOutcome, ImportProblem,
    ImportSummary, ImportedSettings, PriorityDevice, PriorityEvent, PrioritySnapshot,
    PriorityStatus, PriorityView, ProcessKey, Role, RoleDefaults, SavedEntryView,
    SessionInstanceId, SessionState, SessionView, ShortcutAction, Snapshot, UiCommand,
    MAX_DOCUMENT_BYTES, MAX_PRIORITY_DEVICES, PRUNE_DAYS_OFF,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Write-behind debounce window: bursts of mutations collapse into one save.
pub const PERSIST_DEBOUNCE: Duration = Duration::from_millis(300);

/// Seconds in a day, used by [`StateManager::prune`].
const SECONDS_PER_DAY: u64 = 86_400;

/// How stale a saved entry's time may grow before seeing its application
/// again refreshes it. Coarse on purpose: the time only decides a cleanup
/// counted in days, and a finer one would write the store each time an
/// application opens a stream.
const SEEN_REFRESH: Duration = Duration::from_secs(SECONDS_PER_DAY);

/// How long after a saved level is sent a resync's reading of the session
/// is taken to predate it. The core runs the resync and the restore back to
/// back, so their events arrive well within this.
const RESTORE_WINDOW: Duration = Duration::from_secs(2);

/// Volume assumed for a profile entry whose volume is not known from any
/// source (no stored entry, no live session): full scale, i.e. "do not
/// attenuate".
const DEFAULT_VOLUME: f32 = 1.0;

/// A `CoreCommand` together with the switch generation it was produced under.
///
/// The core compares `generation` against the newest generation it has seen
/// and may drop anything older, which is what makes a rapid double switch
/// safe: the second switch supersedes the first, and the commands belonging
/// to the first are recognisably obsolete. This crate never drops anything
/// itself — it has no view of what the core has already executed.
pub struct Dispatch {
    pub generation: u64,
    pub command: CoreCommand,
}

impl Dispatch {
    fn new(generation: u64, command: CoreCommand) -> Self {
        Self {
            generation,
            command,
        }
    }

    /// True when a newer switch has superseded this command.
    pub fn is_stale(&self, current_generation: u64) -> bool {
        self.generation < current_generation
    }

    pub fn command(&self) -> &CoreCommand {
        &self.command
    }
}

/// Work handed to the persistence thread.
///
/// `ProfileStore` is cloned once into an `Arc` so the persistence thread can
/// serialise it without holding any lock on the manager.
pub struct PersistRequest(pub Arc<ProfileStore>);

/// Outcome reported back by the persistence thread.
pub enum PersistResult {
    Saved,
    Failed(RepoError),
}

/// Authoritative state machine of the State Manager thread.
pub struct StateManager {
    /// Authoritative, in-memory; disk is write-behind.
    store: ProfileStore,
    /// Current default render endpoint. Not persisted (see module docs).
    default_endpoint: Option<EndpointId>,
    /// Current default capture endpoint (multimedia role), likewise not
    /// persisted.
    capture_default: Option<EndpointId>,
    /// The default capture endpoint per role, as Windows last reported it.
    capture_role_defaults: RoleDefaults,
    /// Sessions a saved level was just sent to, and when. A resync's reading
    /// of one describes it before that write lands, so it is not recorded:
    /// it would replace the saved level with the very one the restore is
    /// undoing. Cleared by the session's next change (ours or not), by a
    /// seed or a forget of its entry, and ignored once older than
    /// [`RESTORE_WINDOW`], so a write that never echoes cannot hide a later
    /// reading for good.
    restoring: HashMap<SessionInstanceId, Instant>,
    /// The default render endpoint per role, as Windows last reported it.
    /// Only multimedia drives restores; all three tell whether a switch to a
    /// device still has something to do.
    role_defaults: RoleDefaults,
    /// Counts the changes to `role_defaults`; published with them.
    role_sequence: u64,
    /// Live, non-persisted view feeding [`Snapshot`].
    live_endpoints: HashMap<EndpointId, EndpointView>,
    /// Endpoints reported removed and not added since. Their state changes
    /// can still arrive late and must not bring them back.
    removed: HashSet<EndpointId>,
    live_sessions: HashMap<SessionInstanceId, SessionView>,
    revision: u64,
    /// Instant of the *first* mutation since the last persist request. Later
    /// mutations do not push it forward, so a burst of slider drags collapses
    /// into one write instead of starving the writer.
    dirty_since: Option<Instant>,
    switch_generation: u64,
    /// Failure of the initial `repository.load()`, if any. Kept instead of
    /// logged so this crate needs no logging dependency; the wiring layer
    /// reports it.
    load_error: Option<RepoError>,
    /// Most recent persistence failure reported through
    /// [`StateManager::on_persist_result`].
    persist_error: Option<RepoError>,
    /// Whether the audio core can change the default endpoint. A property of
    /// the running machine and build, reported once at startup; not
    /// persisted.
    switching_available: bool,
    /// Counts the re-applies of each live session's locked level, so an
    /// application that keeps moving it cannot make the two fight in a
    /// tight loop.
    lock_guards: HashMap<SessionInstanceId, LoopGuard>,
    /// What the wiring layer should log; see [`StateManager::take_notices`].
    notices: Vec<RuleNotice>,
    /// Whether the audio core can set an application's output. Reported once
    /// at startup, like `switching_available`; not persisted.
    routing_available: bool,
    /// The id of each application's current intent: bumped whenever its
    /// preference changes, carried by every command that carries it out, and
    /// the only id whose result counts. A newer intent always supersedes an
    /// older one, however their results arrive.
    intents: HashMap<ProcessKey, u64>,
    /// The last id handed out; ids only grow.
    last_request: u64,
    /// What each process instance (pid and program) was last sent, so a
    /// process is routed once per intent rather than on every session it
    /// opens. An entry stands only for the intent it carries, so it never
    /// suppresses a later one. Dropped when the process has no unexpired
    /// session left, since its pid may be reused.
    requests: HashMap<(u32, ProcessKey), RouteRequest>,
    /// The next persist request skips the debounce: an import or a cleanup
    /// is written at once rather than with the next burst of changes.
    persist_now: bool,
    /// Writes that are due before anything else: the state an import is
    /// about to replace, so the backup the import's own write rotates holds
    /// every change made before it.
    ready: VecDeque<PersistRequest>,
    /// Persist requests handed out, and results received. The persistence
    /// thread answers in order, so the n-th result is the n-th request's.
    persist_sent: u64,
    persist_acked: u64,
    /// Imports waiting for their write to be confirmed before they are
    /// answered.
    import_replies: Vec<ImportReply>,
    /// Imports waiting for the write of the changes made before them; one
    /// whose earlier write fails is refused rather than applied.
    deferred_imports: Vec<DeferredImport>,
    /// The store was written before entry times meant "last seen", and has
    /// just been brought forward; the startup cleanup is skipped in this run
    /// (a cleanup the user confirms still runs).
    upgraded: bool,
    /// The settings the last import put into effect, and how many imports
    /// have put settings into effect.
    imported_settings: Option<Arc<ImportedSettings>>,
    settings_sequence: u64,
    /// The device priority rules as they run, one per flow (see
    /// [`crate::priority`]); their lists are in the settings.
    output_rule: PriorityRule,
    input_rule: PriorityRule,
    /// Whether the rules may act yet. Off until the wiring layer has seeded
    /// the devices and defaults Windows reported at startup, so the seeding
    /// itself is never mistaken for devices arriving one by one.
    priority_armed: bool,
    /// What a rule last did, and how many times one has.
    priority_event: Option<PriorityEvent>,
    priority_sequence: u64,
}

/// An import that waits for the changes made before it to be written.
struct DeferredImport {
    /// The persist request carrying those changes.
    request: u64,
    document: Arc<str>,
    mode: ImportMode,
    import_settings: bool,
    reply: Sender<Result<ImportOutcome, ImportProblem>>,
}

/// An import whose answer waits for its write.
struct ImportReply {
    /// The persist request that carries the import, once it is handed out.
    request: Option<u64>,
    reply: Sender<Result<ImportOutcome, ImportProblem>>,
    outcome: ImportOutcome,
}

/// One command sent for a process instance.
#[derive(Debug, Clone)]
struct RouteRequest {
    request: u64,
    /// Whether the core reported it applied.
    confirmed: bool,
    /// Whether a session of the process arrived while it was in flight, and
    /// was skipped for it: if it fails, that session is routed again.
    retry: bool,
}

impl StateManager {
    /// Loads the initial store from `repository`.
    ///
    /// A failing or corrupt repository is not fatal: the manager starts from
    /// `ProfileStore::default()` and the error is retained (see
    /// [`StateManager::load_error`]). Falling back to `.bak` is the
    /// repository's responsibility, not this type's.
    ///
    /// A document laid out differently from what this build writes is
    /// written back at once, as a migration is (see
    /// [`ProfileRepository::needs_rewrite`]).
    pub fn new(repository: &dyn ProfileRepository) -> Self {
        let (store, load_error) = match repository.load() {
            Ok(store) => (store, None),
            Err(err) => (ProfileStore::default(), Some(err)),
        };
        let mut manager = Self::from_store(store);
        if load_error.is_none() && repository.needs_rewrite() {
            manager.mark_dirty();
        }
        manager.load_error = load_error;
        manager
    }

    /// Builds a manager directly around `store`, without touching a
    /// repository. Useful for tests and for a caller that has already loaded.
    ///
    /// Shortcuts that break the one-combination-per-shortcut rule — only a
    /// hand-edited document can hold them — are dropped here, keeping the
    /// first of each, so nothing downstream ever sees two shortcuts competing
    /// for one combination.
    ///
    /// A store written before entry times meant "last seen" (schema 1) only
    /// knows when each level was last set. Every entry is counted as seen
    /// now instead, and nothing is pruned in this run, so the first start of
    /// this version never removes a level in daily use.
    ///
    /// A store written before recording devices were supported (schema 2 or
    /// older) only ever held playback devices: each of its devices is one.
    ///
    /// A store brought forward is written back at the current version.
    pub fn from_store(mut store: ProfileStore) -> Self {
        let mut shortcuts = store.settings.shortcuts();
        if shortcuts.drop_conflicts() {
            store.settings.set_shortcuts(shortcuts);
        }
        let version = store.schema_version;
        let upgraded = version < SEEN_SCHEMA_VERSION;
        if upgraded {
            let now = SystemTime::now();
            for entry in store
                .endpoints
                .values_mut()
                .flat_map(|profile| profile.sessions.values_mut())
            {
                entry.updated_at = now;
            }
        }
        let mut changed = version < SCHEMA_VERSION;
        if version < SCHEMA_VERSION {
            for profile in store.endpoints.values_mut() {
                profile.flow = DataFlow::Render;
            }
            store.schema_version = SCHEMA_VERSION;
        }
        // A microphone holds no saved level (see `record_entry`); one found
        // in a document is dropped rather than ever applied.
        for profile in store.endpoints.values_mut() {
            if profile.flow == DataFlow::Capture && !profile.sessions.is_empty() {
                profile.sessions.clear();
                changed = true;
            }
        }
        let mut manager = Self {
            store,
            default_endpoint: None,
            capture_default: None,
            capture_role_defaults: RoleDefaults::default(),
            restoring: HashMap::new(),
            role_defaults: RoleDefaults::default(),
            role_sequence: 0,
            live_endpoints: HashMap::new(),
            removed: HashSet::new(),
            live_sessions: HashMap::new(),
            revision: 0,
            dirty_since: None,
            switch_generation: 0,
            load_error: None,
            persist_error: None,
            switching_available: false,
            lock_guards: HashMap::new(),
            notices: Vec::new(),
            routing_available: false,
            intents: HashMap::new(),
            last_request: 0,
            requests: HashMap::new(),
            persist_now: false,
            ready: VecDeque::new(),
            persist_sent: 0,
            persist_acked: 0,
            import_replies: Vec::new(),
            deferred_imports: Vec::new(),
            upgraded,
            imported_settings: None,
            settings_sequence: 0,
            output_rule: PriorityRule::default(),
            input_rule: PriorityRule::default(),
            priority_armed: false,
            priority_event: None,
            priority_sequence: 0,
        };
        if changed {
            manager.mark_dirty();
        }
        manager
    }

    /// Records whether the audio core can set an application's output. While
    /// it cannot, no preference is stored or sent, and none is published as
    /// in effect.
    pub fn set_routing_available(&mut self, available: bool) {
        if self.routing_available != available {
            self.routing_available = available;
            self.revision += 1;
        }
    }

    /// Records whether the audio core can change the default endpoint, which
    /// is published in every [`Snapshot`] so the UI can drop the controls
    /// that would ask for it.
    pub fn set_switching_available(&mut self, available: bool) {
        if self.switching_available != available {
            self.switching_available = available;
            self.revision += 1;
        }
    }

    // ---------------------------------------------------------------- reads

    pub fn store(&self) -> &ProfileStore {
        &self.store
    }

    pub fn settings(&self) -> &Settings {
        &self.store.settings
    }

    pub fn default_endpoint(&self) -> Option<&EndpointId> {
        self.default_endpoint.as_ref()
    }

    /// Newest switch generation. Anything a [`Dispatch`] carries below this
    /// value belongs to a superseded switch.
    pub fn current_switch_generation(&self) -> u64 {
        self.switch_generation
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn live_session(&self, instance: &SessionInstanceId) -> Option<&SessionView> {
        self.live_sessions.get(instance)
    }

    pub fn live_session_count(&self) -> usize {
        self.live_sessions.len()
    }

    pub fn load_error(&self) -> Option<&RepoError> {
        self.load_error.as_ref()
    }

    pub fn persist_error(&self) -> Option<&RepoError> {
        self.persist_error.as_ref()
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty_since.is_some()
    }

    /// Takes what happened to the rules since the last call, for the wiring
    /// layer to log.
    pub fn take_notices(&mut self) -> Vec<RuleNotice> {
        std::mem::take(&mut self.notices)
    }

    /// Current UI read model.
    ///
    /// Both lists are sorted so that repeated snapshots of unchanged state are
    /// identical: `HashMap` iteration order is not stable, and an unstable
    /// order would make the overlay's rows jump on every repaint.
    pub fn snapshot(&self) -> Snapshot {
        // Recording devices are listed apart; a device whose flow is unknown
        // stays with the playback ones, where it is shown but never used.
        let (mut capture_endpoints, mut endpoints): (Vec<EndpointView>, Vec<EndpointView>) = self
            .live_endpoints
            .values()
            .cloned()
            .partition(|endpoint| endpoint.flow == Some(DataFlow::Capture));
        endpoints.sort_by(|a, b| a.friendly_name.cmp(&b.friendly_name).then(a.id.cmp(&b.id)));
        capture_endpoints
            .sort_by(|a, b| a.friendly_name.cmp(&b.friendly_name).then(a.id.cmp(&b.id)));

        let mut live_sessions: Vec<SessionView> = self.live_sessions.values().cloned().collect();
        live_sessions.sort_by(|a, b| a.process.cmp(&b.process).then(a.instance.cmp(&b.instance)));

        // Saved entries are only listed for endpoints that are present: an
        // entry for an unplugged device has nowhere to be shown.
        let mut saved: Vec<SavedEntryView> = self
            .store
            .endpoints
            .iter()
            .filter(|(endpoint, _)| self.live_endpoints.contains_key(*endpoint))
            .flat_map(|(endpoint, profile)| {
                profile
                    .sessions
                    .iter()
                    // A `pid:` key is never saved by this build, but a profile
                    // written by an older one may hold such an entry. Its pid
                    // may belong to another program by now, so it is never
                    // shown as a saved application.
                    .filter(|(process, _)| !process.starts_with("pid:"))
                    .map(move |(process, entry)| SavedEntryView {
                        endpoint: endpoint.clone(),
                        process: process.clone(),
                        volume: clamp_volume(entry.volume),
                        muted: entry.muted,
                        locked: entry.locked,
                        seen_at: Some(unix_seconds(entry.updated_at)).filter(|secs| *secs > 0),
                    })
            })
            .collect();
        saved.sort_by(|a, b| {
            a.endpoint
                .cmp(&b.endpoint)
                .then_with(|| a.process.cmp(&b.process))
        });

        // Present devices as they are, then every remembered one that is not
        // present, marked as such. Playback devices only: this is the list
        // device shortcuts are bound from.
        let mut known_endpoints = endpoints.clone();
        known_endpoints.extend(
            self.store
                .endpoints
                .iter()
                .filter(|(_, profile)| profile.flow == DataFlow::Render)
                .map(|(id, _)| id)
                // A device bound to a shortcut stays listed even without a
                // profile, so its shortcut can still be seen and cleared.
                .chain(
                    self.store
                        .settings
                        .device_hotkeys
                        .iter()
                        .map(|device| &device.endpoint_id)
                        .filter(|id| !self.store.endpoints.contains_key(*id)),
                )
                .filter(|id| !self.live_endpoints.contains_key(*id))
                .map(|id| EndpointView {
                    id: id.clone(),
                    friendly_name: self.known_friendly_name(id),
                    state: EndpointState::NotPresent,
                    // Shortcuts are only ever bound to playback devices.
                    flow: Some(DataFlow::Render),
                }),
        );
        known_endpoints.sort_by(|a, b| a.friendly_name.cmp(&b.friendly_name).then(a.id.cmp(&b.id)));

        // Preferences are published only while they can take effect.
        let mut routes: Vec<AppRoute> = if self.routing_available {
            self.store
                .apps
                .iter()
                .filter(|(process, _)| has_stable_identity(process))
                .filter_map(|(process, rules)| {
                    rules.preferred_endpoint.as_ref().map(|endpoint| AppRoute {
                        process: process.clone(),
                        endpoint: endpoint.clone(),
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        routes.sort_by(|a, b| a.process.cmp(&b.process));

        // Every named entry on every device, present or not, for the cleanup
        // to count against; one it never removes counts as unknown. The order
        // carries no meaning.
        let mut stored_entries = Vec::new();
        let mut stored_devices = 0;
        let live = self.playing();
        for (endpoint, profile) in &self.store.endpoints {
            let before = stored_entries.len();
            stored_entries.extend(
                profile
                    .sessions
                    .iter()
                    .filter(|(process, _)| has_stable_identity(process))
                    .map(|(process, entry)| {
                        if self.kept_by_cleanup(&live, endpoint, process, entry) {
                            0
                        } else {
                            unix_seconds(entry.updated_at)
                        }
                    }),
            );
            if stored_entries.len() > before {
                stored_devices += 1;
            }
        }
        stored_entries.sort_unstable();

        Snapshot {
            endpoints: endpoints.into(),
            capture_endpoints: capture_endpoints.into(),
            known_endpoints: known_endpoints.into(),
            default_endpoint: self.default_endpoint.clone(),
            capture_default: self.capture_default.clone(),
            capture_role_defaults: self.capture_role_defaults.clone(),
            role_defaults: self.role_defaults.clone(),
            role_sequence: self.role_sequence,
            switch_roles: self.store.settings.switch_roles,
            live_sessions: live_sessions.into(),
            saved: saved.into(),
            switching_available: self.switching_available,
            routes: routes.into(),
            routing_available: self.routing_available,
            prune_after_days: self.store.settings.prune_after_days,
            stored_entries: stored_entries.into(),
            stored_devices,
            imported_settings: self.imported_settings.clone(),
            settings_sequence: self.settings_sequence,
            priority: Arc::new(PrioritySnapshot {
                outputs: self.priority_view(DataFlow::Render),
                inputs: self.priority_view(DataFlow::Capture),
                last_event: self.priority_event.clone(),
                sequence: self.priority_sequence,
            }),
            revision: self.revision,
        }
    }

    // --------------------------------------------------------- audio events

    /// Folds one `AudioEvent` into the state and returns the commands the core
    /// must execute, in order.
    pub fn handle_audio_event(&mut self, event: AudioEvent) -> Vec<Dispatch> {
        self.handle_audio_event_at(event, Instant::now())
    }

    /// [`StateManager::handle_audio_event`] with the time supplied by the
    /// caller, which the volume lock's loop limit is counted against.
    pub fn handle_audio_event_at(&mut self, event: AudioEvent, now: Instant) -> Vec<Dispatch> {
        match event {
            AudioEvent::DefaultEndpointChanged { flow, role, id } => {
                self.on_default_endpoint_changed(flow, role, id, now)
            }
            // Recording devices are listed beside the playback ones; a
            // route only ever waits for a playback device, so asking for
            // one here is harmless. A device that arrives or leaves may
            // change what a priority rule wants.
            AudioEvent::EndpointStateChanged { id, state, flow } => {
                let before = self.present_devices();
                self.on_endpoint_state_changed(id.clone(), state, flow);
                let mut dispatches = self.route_waiting_for(&id);
                dispatches.extend(self.on_devices_changed(before, now));
                dispatches
            }
            AudioEvent::EndpointAdded {
                id,
                friendly_name,
                flow,
                state,
            } => {
                let before = self.present_devices();
                self.on_endpoint_added(id.clone(), friendly_name, flow, state);
                let mut dispatches = self.route_waiting_for(&id);
                dispatches.extend(self.on_devices_changed(before, now));
                dispatches
            }
            AudioEvent::EndpointRemoved(id) => {
                let before = self.present_devices();
                self.on_endpoint_removed(id);
                self.on_devices_changed(before, now)
            }
            AudioEvent::SessionCreated { endpoint, session } => {
                let view = SessionView {
                    instance: session.instance.clone(),
                    process: session.process.clone(),
                    pid: session.pid,
                    endpoint: endpoint.clone(),
                    volume: clamp_volume(session.volume),
                    muted: session.muted,
                    state: session.state,
                };
                self.live_sessions
                    .insert(session.instance.clone(), view.clone());
                self.revision += 1;
                let generation = self.switch_generation;
                let mut dispatches: Vec<Dispatch> = self
                    .restore_or_seed(&view, generation)
                    .into_iter()
                    .collect();
                dispatches.extend(self.route_session(&session.instance));
                dispatches
            }
            AudioEvent::SessionVolumeChanged {
                instance,
                volume,
                muted,
                own_change,
            } => self
                .on_session_volume_changed(&instance, volume, muted, own_change, now)
                .into_iter()
                .collect(),
            AudioEvent::SessionVolumeRead {
                instance,
                volume,
                muted,
            } => {
                self.on_session_volume_read(&instance, volume, muted, now);
                Vec::new()
            }
            // An expired session is gone: the core releases it at once, so no
            // disconnect will follow, and a row left behind would be dead.
            AudioEvent::SessionStateChanged {
                instance,
                state: SessionState::Expired,
            } => {
                self.end_session(&instance);
                Vec::new()
            }
            AudioEvent::SessionStateChanged { instance, state } => {
                let Some(session) = self.live_sessions.get_mut(&instance) else {
                    return Vec::new();
                };
                session.state = state;
                self.revision += 1;
                // A session that starts playing again may be the first chance
                // to route its process.
                self.route_session(&instance).into_iter().collect()
            }
            AudioEvent::ProcessRouteResult {
                pid,
                process,
                endpoint,
                request,
                applied,
            } => self.on_route_result(pid, &process, endpoint, request, applied),
            AudioEvent::SessionDisconnected { instance, .. } => {
                self.end_session(&instance);
                Vec::new()
            }
            // Not state-affecting: reported by the wiring layer, which owns
            // the logging subscriber.
            AudioEvent::CoreError(_) => Vec::new(),
        }
    }

    /// The restore path.
    ///
    /// Windows raises `OnDefaultDeviceChanged` once per role, and in practice
    /// more than once for the same role on some hardware. The roles are
    /// coalesced here by using `eMultimedia` as the single trigger and by
    /// ignoring a change to the endpoint that is already the default, so one
    /// physical switch performs exactly one restore. A recording device's
    /// change goes the same way on its own default (see
    /// [`StateManager::on_capture_default_changed`]).
    ///
    /// A role that actually moved is also news for the flow's priority rule
    /// (see [`StateManager::on_priority_default`]).
    fn on_default_endpoint_changed(
        &mut self,
        flow: DataFlow,
        role: Role,
        id: Option<EndpointId>,
        now: Instant,
    ) -> Vec<Dispatch> {
        if flow == DataFlow::Capture {
            return self.on_capture_default_changed(role, id, now);
        }
        let moved = self.role_defaults.set(role, id.clone());
        if moved {
            self.role_sequence += 1;
            self.revision += 1;
        }
        let mut dispatches = self.restore_on_default(role, id.clone());
        if moved {
            dispatches.extend(self.on_priority_default(DataFlow::Render, role, id, now));
        }
        dispatches
    }

    /// The restore half of [`StateManager::on_default_endpoint_changed`].
    fn restore_on_default(&mut self, role: Role, id: Option<EndpointId>) -> Vec<Dispatch> {
        if role != Role::Multimedia {
            return Vec::new();
        }
        if self.default_endpoint.as_deref() == id.as_deref() {
            return Vec::new();
        }

        self.default_endpoint = id.clone();
        self.switch_generation += 1;
        self.revision += 1;
        let generation = self.switch_generation;

        // No default endpoint at all (last render device removed): nothing to
        // resync or restore.
        let Some(new_id) = id else {
            return Vec::new();
        };
        self.restore_endpoint(&new_id, generation)
    }

    /// The default recording device changed. Every role is tracked, so the
    /// panel can tell a device that holds some of them from one that holds
    /// all; the multimedia role is the default input shown. Nothing is
    /// restored: a session's capture level is the microphone's own level
    /// (see `record_entry`), and the change does not start a new switch
    /// generation either. The device is remembered as a recording device,
    /// even when this news arrives before the device itself.
    fn on_capture_default_changed(
        &mut self,
        role: Role,
        id: Option<EndpointId>,
        now: Instant,
    ) -> Vec<Dispatch> {
        let moved = self.capture_role_defaults.set(role, id.clone());
        if moved {
            self.revision += 1;
        }
        if role == Role::Multimedia && self.capture_default.as_deref() != id.as_deref() {
            self.capture_default = id.clone();
            self.revision += 1;
            if let Some(id) = &id {
                self.touch_endpoint_as(id, Some(DataFlow::Capture), SystemTime::now());
                self.mark_dirty();
            }
        }
        if !moved {
            return Vec::new();
        }
        self.on_priority_default(DataFlow::Capture, role, id, now)
    }

    /// Resyncs a device that just became the default and restores (or
    /// seeds) the saved level of each session on it.
    fn restore_endpoint(&mut self, endpoint: &EndpointId, generation: u64) -> Vec<Dispatch> {
        // The endpoint is being used right now, so its profile is "seen" —
        // this also creates the profile on first switch, which is what makes
        // the unconditional `mark_dirty()` below honest.
        let now = SystemTime::now();
        self.touch_endpoint(endpoint, now);

        let mut dispatches = vec![Dispatch::new(
            generation,
            CoreCommand::ResyncEndpoint(endpoint.clone()),
        )];

        let sessions: Vec<SessionView> = self
            .live_sessions
            .values()
            .filter(|s| &s.endpoint == endpoint)
            .cloned()
            .collect();
        for session in sessions {
            dispatches.extend(self.restore_or_seed(&session, generation));
        }

        self.mark_dirty();
        dispatches
    }

    /// Lookup-or-seed for a single session.
    ///
    /// A known process key on that endpoint is restored from the profile; a
    /// first sighting seeds the profile with whatever the session currently
    /// has. The live view is intentionally *not* updated to the restored
    /// value here: the core will echo the write back as
    /// `SessionVolumeChanged { own_change: true }`, and until that arrives the
    /// live view should keep reporting what the session actually is.
    ///
    /// A `pid:` session is never restored: an entry under its key could only
    /// have been stored by an older build, for whatever program had that pid
    /// then.
    fn restore_or_seed(&mut self, session: &SessionView, generation: u64) -> Option<Dispatch> {
        if !has_stable_identity(&session.process) || self.is_capture(&session.endpoint) {
            return None;
        }
        let stored = self
            .store
            .endpoints
            .get(&session.endpoint)
            .and_then(|profile| profile.sessions.get(&session.process))
            .copied();

        match stored {
            Some(entry) => {
                self.mark_seen(&session.endpoint, &session.process, SystemTime::now());
                self.restoring
                    .insert(session.instance.clone(), Instant::now());
                Some(Dispatch::new(
                    generation,
                    CoreCommand::ApplySessionVolume {
                        instance: session.instance.clone(),
                        volume: clamp_volume(entry.volume),
                        muted: entry.muted,
                    },
                ))
            }
            None => {
                // Nothing saved is being restored: a reading is real again.
                self.restoring.remove(&session.instance);
                self.record_entry(
                    &session.endpoint,
                    &session.process,
                    session.volume,
                    session.muted,
                );
                None
            }
        }
    }

    /// A session's level changed. Our own write is only reflected in the
    /// live view. Another application's change is recorded — unless the
    /// entry is locked, in which case the saved level is put back instead,
    /// within the loop limit of [`LoopGuard`].
    fn on_session_volume_changed(
        &mut self,
        instance: &SessionInstanceId,
        volume: f32,
        muted: bool,
        own_change: bool,
        now: Instant,
    ) -> Option<Dispatch> {
        let session = self.live_sessions.get_mut(instance)?;
        session.volume = clamp_volume(volume);
        session.muted = muted;
        let endpoint = session.endpoint.clone();
        let process = session.process.clone();
        self.revision += 1;
        self.restoring.remove(instance);

        // Echo of our own write: the live view is up to date either way, but
        // recording it would overwrite the profile with the value we just
        // restored from it.
        if own_change {
            return None;
        }

        let Some(held) = self.held_level(&endpoint, &process) else {
            self.record_entry(&endpoint, &process, volume, muted);
            return None;
        };

        let drifted = (clamp_volume(volume) - clamp_volume(held.volume)).abs() > LOCK_TOLERANCE
            || muted != held.muted;
        if !drifted {
            return None;
        }
        let guard = self.lock_guards.entry(instance.clone()).or_default();
        match guard.check(now) {
            Reapply::Allowed => Some(Dispatch::new(
                self.switch_generation,
                CoreCommand::ApplySessionVolume {
                    instance: instance.clone(),
                    volume: clamp_volume(held.volume),
                    muted: held.muted,
                },
            )),
            Reapply::GiveUp => {
                self.notices.push(RuleNotice::LockPaused {
                    endpoint,
                    process,
                    instance: instance.clone(),
                    cooldown: LOCK_COOLDOWN,
                });
                None
            }
            Reapply::Paused => None,
        }
    }

    /// The locked entry for `process` on `endpoint`, if it is locked. A `pid:`
    /// entry — only an older build could have stored one — never is: its pid
    /// may belong to another program by now.
    fn held_level(&self, endpoint: &EndpointId, process: &ProcessKey) -> Option<SessionEntry> {
        if !has_stable_identity(process) {
            return None;
        }
        self.store
            .endpoints
            .get(endpoint)
            .and_then(|profile| profile.sessions.get(process))
            .filter(|entry| entry.locked)
            .copied()
    }

    /// A level read back by a resync. It updates the live view and, for an
    /// unlocked entry, the profile, as a change from outside would; a locked
    /// level is not put back here and does not use up the lock's allowance,
    /// since the restore queued with the resync already applies it.
    fn on_session_volume_read(
        &mut self,
        instance: &SessionInstanceId,
        volume: f32,
        muted: bool,
        now: Instant,
    ) {
        let Some(session) = self.live_sessions.get_mut(instance) else {
            return;
        };
        session.volume = clamp_volume(volume);
        session.muted = muted;
        let endpoint = session.endpoint.clone();
        let process = session.process.clone();
        self.revision += 1;
        let restoring = self
            .restoring
            .remove(instance)
            .is_some_and(|sent| now.saturating_duration_since(sent) < RESTORE_WINDOW);
        if restoring {
            // Still in flight: the echo, or the window, clears it later.
            self.restoring.insert(instance.clone(), now);
            return;
        }
        if self.held_level(&endpoint, &process).is_none() {
            self.record_entry(&endpoint, &process, volume, muted);
        }
    }

    /// The name is taken from the event rather than looked up: the core reads
    /// it from the device itself, which is the only source that knows it for an
    /// endpoint this store has never seen before.
    ///
    /// A device that comes back after being removed is announced as added,
    /// which lifts its removal. It is listed in the state the core read from
    /// it: Windows announces a device when it is installed or paired, whether
    /// or not it is connected.
    fn on_endpoint_added(
        &mut self,
        id: EndpointId,
        friendly_name: Arc<str>,
        flow: Option<DataFlow>,
        state: EndpointState,
    ) {
        self.correct_stored_flow(&id, flow);
        self.removed.remove(&id);
        self.rename_priority_entry(&id, &friendly_name);
        self.live_endpoints.insert(
            id.clone(),
            EndpointView {
                id,
                friendly_name,
                state,
                flow,
            },
        );
        self.revision += 1;
    }

    /// The device is gone. A state change for it that arrives afterwards
    /// describes the device before it went, and is ignored until the device
    /// is added again.
    fn on_endpoint_removed(&mut self, id: EndpointId) {
        self.drop_endpoint(&id);
        self.removed.insert(id);
    }

    /// A session ended (expired or disconnected): it leaves the live view
    /// with everything kept for it.
    fn end_session(&mut self, instance: &SessionInstanceId) {
        self.lock_guards.remove(instance);
        self.restoring.remove(instance);
        if self.live_sessions.remove(instance).is_some() {
            self.revision += 1;
            self.forget_ended_processes();
        }
    }

    /// Whether each recording device on this machine, present or not, and
    /// each present device whose flow is not known yet: the devices an
    /// import gives no level.
    fn recording_or_unknown(&self) -> HashSet<EndpointId> {
        self.live_endpoints
            .values()
            .filter(|view| view.flow != Some(DataFlow::Render))
            .map(|view| view.id.clone())
            .chain(
                self.store
                    .endpoints
                    .iter()
                    .filter(|(_, profile)| profile.flow == DataFlow::Capture)
                    .map(|(id, _)| id.clone()),
            )
            .collect()
    }

    /// Forgets what was kept for a device that turns out to record: its
    /// levels and locks, and the lock's loop limit of its sessions.
    fn clear_recording_levels(&mut self, id: &EndpointId) {
        let Some(profile) = self.store.endpoints.get_mut(id) else {
            return;
        };
        if profile.flow != DataFlow::Capture || profile.sessions.is_empty() {
            return;
        }
        profile.sessions.clear();
        let live = &self.live_sessions;
        self.lock_guards
            .retain(|instance, _| live.get(instance).is_none_or(|s| &s.endpoint != id));
        self.mark_dirty();
        self.revision += 1;
    }

    /// The device itself says which flow it is; a remembered device whose
    /// stored flow disagrees (one stored before the news reached the store,
    /// or by a build that did not know recording devices) takes the device's
    /// word. A device that turns out to record keeps no saved level.
    fn correct_stored_flow(&mut self, id: &EndpointId, flow: Option<DataFlow>) {
        let Some(flow) = flow else {
            return;
        };
        let Some(profile) = self.store.endpoints.get_mut(id) else {
            return;
        };
        if profile.flow != flow {
            profile.flow = flow;
            self.mark_dirty();
            self.revision += 1;
        }
        // Whichever way it got its tag, a recording device holds no level.
        self.clear_recording_levels(id);
    }

    fn drop_endpoint(&mut self, id: &EndpointId) {
        let mut changed = self.live_endpoints.remove(id).is_some();
        // A removed device cannot host live sessions. The core also emits
        // `SessionDisconnected` for them, but dropping them here keeps the
        // snapshot from briefly showing sessions on a device that is gone.
        let before = self.live_sessions.len();
        self.live_sessions.retain(|_, s| &s.endpoint != id);
        let live = &self.live_sessions;
        self.lock_guards
            .retain(|instance, _| live.contains_key(instance));
        self.restoring
            .retain(|instance, _| live.contains_key(instance));
        self.forget_ended_processes();
        changed |= self.live_sessions.len() != before;
        if changed {
            self.revision += 1;
        }
    }

    fn on_endpoint_state_changed(
        &mut self,
        id: EndpointId,
        state: EndpointState,
        flow: Option<DataFlow>,
    ) {
        if self.removed.contains(&id) {
            return;
        }
        self.correct_stored_flow(&id, flow);
        match self.live_endpoints.get_mut(&id) {
            Some(view) => {
                view.state = state;
                if flow.is_some() {
                    view.flow = flow;
                }
            }
            None => {
                let friendly_name = self.known_friendly_name(&id);
                self.live_endpoints.insert(
                    id.clone(),
                    EndpointView {
                        id,
                        friendly_name,
                        state,
                        flow,
                    },
                );
            }
        }
        self.revision += 1;
    }

    // ----------------------------------------------------------- UI commands

    /// Folds one `UiCommand` into the state and returns the resulting core
    /// commands.
    pub fn handle_ui_command(&mut self, command: UiCommand) -> Vec<Dispatch> {
        let generation = self.switch_generation;
        match command {
            // The generation is *not* bumped here: the switch becomes real
            // when the resulting `DefaultEndpointChanged` comes back from the
            // core, and that is where the restore (and the bump) happens.
            // Only a present device of a known flow can be made the default
            // (of its own flow): a device whose flow is unknown may be either.
            UiCommand::SwitchEndpoint(id)
                if !self
                    .live_endpoints
                    .get(&id)
                    .is_some_and(|endpoint| endpoint.can_play() || endpoint.can_record()) =>
            {
                Vec::new()
            }
            // A switch asked for in Resonance is a choice made by hand: the
            // flow's priority rule leaves it alone from now on, until a
            // listed device arrives or leaves.
            UiCommand::SwitchEndpoint(id) => {
                if let Some(flow) = self.live_endpoints.get(&id).and_then(|view| view.flow) {
                    self.rule_mut(flow).choose(id.clone());
                    self.revision += 1;
                }
                vec![Dispatch::new(
                    generation,
                    CoreCommand::SetDefaultEndpoint {
                        id,
                        roles: self.store.settings.switch_roles,
                    },
                )]
            }
            UiCommand::SetSessionVolume {
                endpoint,
                process,
                volume,
            } => self.set_profile_and_apply(&endpoint, &process, Some(volume), None, generation),
            UiCommand::SetSessionMute {
                endpoint,
                process,
                muted,
            } => self.set_profile_and_apply(&endpoint, &process, None, Some(muted), generation),
            UiCommand::ForgetProfileEntry { endpoint, process } => {
                let removed = self
                    .store
                    .endpoints
                    .get_mut(&endpoint)
                    .and_then(|profile| profile.sessions.remove(&process))
                    .is_some();
                // Nothing of it is being restored any more.
                let live = &self.live_sessions;
                self.restoring.retain(|instance, _| {
                    live.get(instance)
                        .is_none_or(|s| s.endpoint != endpoint || s.process != process)
                });
                if removed {
                    self.mark_dirty();
                    // The saved set is part of the published snapshot.
                    self.revision += 1;
                }
                Vec::new()
            }
            // Shortcuts are persisted preferences, not something the audio
            // core needs to know about. The interface registers them itself
            // and checks for conflicts before sending; the same check runs
            // again here so a combination two shortcuts share is never stored.
            UiCommand::SetHotkey(config) => {
                self.set_shortcut(&ShortcutAction::OpenPanel, Some(config));
                Vec::new()
            }
            UiCommand::SetCycleHotkey(config) => {
                self.set_shortcut(&ShortcutAction::CycleDevice, config);
                Vec::new()
            }
            UiCommand::SetDeviceHotkey { endpoint, hotkey } => {
                self.set_shortcut(&ShortcutAction::SwitchTo(endpoint), hotkey);
                Vec::new()
            }
            // Likewise an autostart toggle is a persisted preference; the
            // actual registry write happens in the platform layer.
            UiCommand::SetAutostart(enabled) => {
                self.store.settings.autostart = enabled;
                self.mark_dirty();
                Vec::new()
            }
            // The theme is a persisted preference as well; resolving "follow
            // the system" against the actual Windows setting is the UI's job.
            UiCommand::SetThemeMode(mode) => {
                self.store.settings.theme_mode = mode;
                self.mark_dirty();
                Vec::new()
            }
            // So are the preset and the accent; the tables they name live in
            // the UI.
            UiCommand::SetTheme(theme) => {
                self.store.settings.theme_id = theme;
                self.mark_dirty();
                Vec::new()
            }
            UiCommand::SetAccent(accent) => {
                self.store.settings.accent_override = accent;
                self.mark_dirty();
                Vec::new()
            }
            // The language too; resolving "follow the system" against the
            // Windows display language is the UI's job.
            UiCommand::SetLanguage(language) => {
                self.store.settings.language = language;
                self.mark_dirty();
                Vec::new()
            }
            // The update check is a persisted preference too, and so is what
            // it last did; the request itself is made by the UI, on a thread
            // of its own.
            UiCommand::SetCheckForUpdates(enabled) => {
                self.store.settings.check_for_updates = enabled;
                self.mark_dirty();
                Vec::new()
            }
            UiCommand::UpdateChecked(at) => {
                self.store.settings.last_update_check = Some(at);
                self.mark_dirty();
                Vec::new()
            }
            UiCommand::UpdateFound(version) => {
                if !version.trim().is_empty() && version.len() <= MAX_VERSION_TEXT {
                    self.store.settings.known_update = Some(version);
                    self.mark_dirty();
                }
                Vec::new()
            }
            // Whether the corner widget is on screen is likewise a persisted
            // preference; the native window it refers to is owned by the UI
            // layer, which shows or hides it before sending this.
            UiCommand::SetWidgetVisible(enabled) => {
                self.store.settings.widget_visible = enabled;
                self.mark_dirty();
                Vec::new()
            }
            // Sent once when a drag ends, not while it is in progress, so this
            // records a resting place rather than every intermediate position.
            UiCommand::SetWidgetPosition(x, y) => {
                self.store.settings.widget_position = Some((x, y));
                self.mark_dirty();
                Vec::new()
            }
            UiCommand::SetDevicePriority {
                flow,
                enabled,
                devices,
            } => self.set_device_priority(flow, enabled, devices, Instant::now()),
            UiCommand::SetVolumeLock {
                endpoint,
                process,
                locked,
            } => self.set_volume_lock(&endpoint, &process, locked),
            UiCommand::SetPreferredEndpoint { process, endpoint } => {
                self.set_preferred_endpoint(&process, endpoint)
            }
            // A new age is applied at once, so the cleanup the panel counted
            // and confirmed is the one that happens.
            UiCommand::SetPruneAfterDays(days) => {
                self.set_prune_after_days(days, SystemTime::now());
                Vec::new()
            }
            // The store is serialized here, where it lives; writing the file
            // is the interface's job.
            UiCommand::ExportProfiles {
                include_settings,
                reply,
            } => {
                let _ = reply.send(self.export_profiles(include_settings, SystemTime::now()));
                Vec::new()
            }
            // Answered once the import's write is confirmed, or at once when
            // the document is refused.
            UiCommand::PreviewImport { document, reply } => {
                let _ = reply.send(self.preview_import(&document));
                Vec::new()
            }
            UiCommand::ImportProfiles {
                document,
                mode,
                import_settings,
                reply,
            } => {
                if let Err(err) = profile_transfer::parse_import(&document) {
                    let _ = reply.send(Err(problem(err)));
                    return Vec::new();
                }
                // Changes still waiting for the debounce are written first,
                // so the backup the import's own write rotates holds them;
                // the import waits for that write and is refused if it fails.
                if self.dirty_since.take().is_some() {
                    self.persist_now = false;
                    self.ready
                        .push_back(PersistRequest(Arc::new(self.store.clone())));
                }
                let pending = self.persist_sent + self.ready.len() as u64;
                if pending > self.persist_acked || !self.deferred_imports.is_empty() {
                    let request = self
                        .deferred_imports
                        .last()
                        .map_or(pending, |last| last.request.max(pending));
                    self.deferred_imports.push(DeferredImport {
                        request,
                        document,
                        mode,
                        import_settings,
                        reply,
                    });
                    return Vec::new();
                }
                self.run_import(&document, mode, import_settings, reply)
            }
            // Overlay lifetime and process exit belong to the UI/app layer.
            UiCommand::ToggleOverlay | UiCommand::Quit => Vec::new(),
        }
    }

    /// Locks or unlocks an application's level on a device. Locking an
    /// application with no saved level first saves the one it has now; a
    /// process without a stable name gets no rule. Locking puts every live
    /// session of it on the device back to the saved level at once, and a
    /// lock that changes starts those sessions' loop limit afresh.
    fn set_volume_lock(
        &mut self,
        endpoint: &EndpointId,
        process: &ProcessKey,
        locked: bool,
    ) -> Vec<Dispatch> {
        if !has_stable_identity(process) {
            return Vec::new();
        }
        let saved = self
            .store
            .endpoints
            .get(endpoint)
            .is_some_and(|profile| profile.sessions.contains_key(process));
        if !saved {
            if !locked {
                return Vec::new();
            }
            let (volume, muted) = self.resolve_entry(endpoint, process);
            self.record_entry(endpoint, process, volume, muted);
        }
        let Some(entry) = self
            .store
            .endpoints
            .get_mut(endpoint)
            .and_then(|profile| profile.sessions.get_mut(process))
        else {
            return Vec::new();
        };
        if entry.locked == locked {
            return Vec::new();
        }
        entry.locked = locked;
        let held = *entry;
        self.mark_dirty();
        // The saved set, which carries the lock, is part of the snapshot.
        self.revision += 1;
        let live = &self.live_sessions;
        self.lock_guards.retain(|instance, _| {
            live.get(instance)
                .is_none_or(|s| &s.endpoint != endpoint || &s.process != process)
        });
        if !locked {
            return Vec::new();
        }
        let generation = self.switch_generation;
        let mut drifted: Vec<&SessionView> = self
            .live_sessions
            .values()
            .filter(|s| &s.endpoint == endpoint && &s.process == process)
            .filter(|s| {
                (s.volume - clamp_volume(held.volume)).abs() > LOCK_TOLERANCE
                    || s.muted != held.muted
            })
            .collect();
        drifted.sort_by(|a, b| a.instance.cmp(&b.instance));
        drifted
            .into_iter()
            .map(|s| {
                Dispatch::new(
                    generation,
                    CoreCommand::ApplySessionVolume {
                        instance: s.instance.clone(),
                        volume: clamp_volume(held.volume),
                        muted: held.muted,
                    },
                )
            })
            .collect()
    }

    // ------------------------------------------------------------- routing

    /// Whether `id` is a present playback device: the only kind a process
    /// is ever routed to.
    fn is_playback_present(&self, id: &EndpointId) -> bool {
        self.live_endpoints
            .get(id)
            .is_some_and(EndpointView::can_play)
    }

    /// Whether `id` is known to be a recording device, present or
    /// remembered.
    fn is_capture(&self, id: &EndpointId) -> bool {
        match self.live_endpoints.get(id).and_then(|view| view.flow) {
            Some(flow) => flow == DataFlow::Capture,
            None => self
                .store
                .endpoints
                .get(id)
                .is_some_and(|profile| profile.flow == DataFlow::Capture),
        }
    }

    /// Whether a live session may be routed: it is playing (an inactive or
    /// expired session's pid may already be gone), belongs to a named
    /// program, is not the system's own sounds (pid 0), and plays rather
    /// than records: an application's output is chosen for its playback
    /// sessions only.
    fn routable(&self, session: &SessionView) -> bool {
        session.state == SessionState::Active
            && session.pid != 0
            && has_stable_identity(&session.process)
            && !self.is_capture(&session.endpoint)
    }

    /// The processes of `process` with a routable session, by pid, each once.
    fn live_pids(&self, process: &ProcessKey) -> Vec<u32> {
        let mut pids: Vec<u32> = self
            .live_sessions
            .values()
            .filter(|s| &s.process == process && self.routable(s))
            .map(|s| s.pid)
            .collect();
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    /// The id of `process`'s current intent, giving it one if it has none
    /// yet (a preference loaded from disk).
    fn intent(&mut self, process: &ProcessKey) -> u64 {
        if let Some(id) = self.intents.get(process) {
            return *id;
        }
        self.new_intent(process)
    }

    /// A new intent for `process`, superseding every earlier one.
    fn new_intent(&mut self, process: &ProcessKey) -> u64 {
        self.last_request += 1;
        self.intents.insert(process.clone(), self.last_request);
        self.last_request
    }

    /// What one live session's process needs for its application's
    /// preference: sent to the preferred device once it is present, or
    /// released while a cleared preference is pending in Windows. Nothing
    /// while routing is unavailable, nothing for a session that is not
    /// routable, and nothing the process was already sent for this intent;
    /// a session that arrives while that is in flight is remembered, so it
    /// is routed again if the request fails.
    fn route_session(&mut self, instance: &SessionInstanceId) -> Option<Dispatch> {
        let session = self.live_sessions.get(instance)?;
        if !self.routing_available || !self.routable(session) {
            return None;
        }
        let (pid, process) = (session.pid, session.process.clone());
        let rules = self.store.apps.get(&process)?;
        let wanted = match &rules.preferred_endpoint {
            Some(target) if self.is_playback_present(target) => Some(target.clone()),
            Some(_) => return None,
            None if rules.clear_pending => None,
            None => return None,
        };
        let request = self.intent(&process);
        if let Some(sent) = self
            .requests
            .get_mut(&(pid, process.clone()))
            .filter(|sent| sent.request == request)
        {
            if !sent.confirmed {
                sent.retry = true;
            }
            return None;
        }
        Some(self.route_command(pid, process, wanted, request))
    }

    /// Records the request for the process instance and builds its command.
    fn route_command(
        &mut self,
        pid: u32,
        process: ProcessKey,
        endpoint: Option<EndpointId>,
        request: u64,
    ) -> Dispatch {
        self.requests.insert(
            (pid, process.clone()),
            RouteRequest {
                request,
                confirmed: false,
                retry: false,
            },
        );
        let command = match endpoint {
            Some(endpoint) => CoreCommand::SetProcessEndpoint {
                pid,
                process,
                endpoint,
                request,
            },
            None => CoreCommand::ClearProcessEndpoint {
                pid,
                process,
                request,
            },
        };
        Dispatch::new(self.switch_generation, command)
    }

    /// Routes the live sessions waiting for `endpoint` to become a present
    /// playback device.
    fn route_waiting_for(&mut self, endpoint: &EndpointId) -> Vec<Dispatch> {
        if !self.routing_available || !self.is_playback_present(endpoint) {
            return Vec::new();
        }
        let mut waiting: Vec<SessionInstanceId> = self
            .live_sessions
            .values()
            .filter(|s| {
                self.store
                    .apps
                    .get(&s.process)
                    .and_then(|rules| rules.preferred_endpoint.as_ref())
                    == Some(endpoint)
            })
            .map(|s| s.instance.clone())
            .collect();
        waiting.sort();
        waiting
            .iter()
            .filter_map(|instance| self.route_session(instance))
            .collect()
    }

    /// What the core did with a route. Only the result of the application's
    /// current intent counts: an older request's, applied or not, is
    /// superseded and ignored. One the core did not apply is forgotten; if a
    /// session of the process arrived meanwhile it is routed again now,
    /// otherwise the process's next session asks again. A release it applied
    /// (both roles cleared) is what lets a pending clear go; until then it
    /// stays stored and is retried.
    fn on_route_result(
        &mut self,
        pid: u32,
        process: &ProcessKey,
        endpoint: Option<EndpointId>,
        request: u64,
        applied: bool,
    ) -> Vec<Dispatch> {
        if self.intents.get(process) != Some(&request) {
            return Vec::new();
        }
        let key = (pid, process.clone());
        let Some(sent) = self
            .requests
            .get_mut(&key)
            .filter(|sent| sent.request == request)
        else {
            return Vec::new();
        };
        if !applied {
            let retry = sent.retry;
            self.requests.remove(&key);
            if !retry {
                return Vec::new();
            }
            let mut sessions: Vec<SessionInstanceId> = self
                .live_sessions
                .values()
                .filter(|s| s.pid == pid && &s.process == process)
                .map(|s| s.instance.clone())
                .collect();
            sessions.sort();
            return sessions
                .iter()
                .filter_map(|instance| self.route_session(instance))
                .collect();
        }
        sent.confirmed = true;
        if endpoint.is_none() {
            let released = self
                .store
                .apps
                .get(process)
                .is_some_and(|rules| rules.preferred_endpoint.is_none() && rules.clear_pending);
            if released {
                self.store.apps.remove(process);
                self.mark_dirty();
            }
        }
        Vec::new()
    }

    /// Stores where an application plays and asks the core to apply it to
    /// each of its routable processes. `None` returns it to the default: the
    /// release stays pending, and is retried at the application's next
    /// session, until the core confirms one.
    ///
    /// Refused (nothing stored, nothing sent) while routing is unavailable,
    /// for a process without a stable name and for a device that is not a
    /// present playback device.
    fn set_preferred_endpoint(
        &mut self,
        process: &ProcessKey,
        endpoint: Option<EndpointId>,
    ) -> Vec<Dispatch> {
        if !self.routing_available || !has_stable_identity(process) {
            return Vec::new();
        }
        let endpoint = endpoint.filter(|id| !id.is_empty());
        if endpoint
            .as_ref()
            .is_some_and(|id| !self.is_playback_present(id))
        {
            return Vec::new();
        }
        let current = self
            .store
            .apps
            .get(process)
            .and_then(|rules| rules.preferred_endpoint.clone());
        if current == endpoint {
            return Vec::new();
        }

        let rules = self.store.apps.entry(process.clone()).or_default();
        rules.preferred_endpoint = endpoint.clone();
        rules.clear_pending = endpoint.is_none();
        let request = self.new_intent(process);
        let dispatches = self
            .live_pids(process)
            .into_iter()
            .map(|pid| self.route_command(pid, process.clone(), endpoint.clone(), request))
            .collect();
        self.mark_dirty();
        // The preferences are part of the published snapshot.
        self.revision += 1;
        dispatches
    }

    /// Drops what was asked for a process that has no live, unexpired
    /// session left: its pid may be handed to another program.
    fn forget_ended_processes(&mut self) {
        let live = &self.live_sessions;
        self.requests.retain(|(pid, process), _| {
            live.values()
                .any(|s| s.pid == *pid && &s.process == process && s.state != SessionState::Expired)
        });
    }

    /// Binds or unbinds one shortcut. A combination another shortcut already
    /// uses is refused and the store is left alone; so is a change that
    /// changes nothing.
    ///
    /// Binding a present device also records its profile, so the device —
    /// and its name — is remembered once it is unplugged.
    fn set_shortcut(&mut self, action: &ShortcutAction, combo: Option<HotkeyConfig>) {
        // Device shortcuts switch the output; a recording device gets none.
        if let (ShortcutAction::SwitchTo(id), Some(_)) = (action, combo) {
            if self.is_capture(id) {
                return;
            }
        }
        let mut shortcuts = self.store.settings.shortcuts();
        if let Ok(true) = shortcuts.set(action, combo) {
            self.store.settings.set_shortcuts(shortcuts);
            if let (ShortcutAction::SwitchTo(id), Some(_)) = (action, combo) {
                if self.live_endpoints.contains_key(id) && !self.store.endpoints.contains_key(id) {
                    self.touch_endpoint(id, SystemTime::now());
                }
            }
            self.mark_dirty();
            // The remembered devices are part of the published snapshot.
            self.revision += 1;
        }
    }

    /// Applies a user-initiated volume and/or mute change.
    ///
    /// This is a deliberate user action, so it is recorded in the profile
    /// unconditionally (the `own_change` echo rule only exists to stop our own
    /// *restores* from being mistaken for user intent). The live view is
    /// updated immediately so the overlay slider does not snap back while the
    /// core round-trip is in flight.
    ///
    /// A process key may own several live sessions
    /// (browser tabs, Discord); the change is applied to every live session
    /// with that key on that endpoint — "last write wins", applied to all.
    fn set_profile_and_apply(
        &mut self,
        endpoint: &EndpointId,
        process: &ProcessKey,
        volume: Option<f32>,
        muted: Option<bool>,
        generation: u64,
    ) -> Vec<Dispatch> {
        let (current_volume, current_muted) = self.resolve_entry(endpoint, process);
        let volume = clamp_volume(volume.unwrap_or(current_volume));
        let muted = muted.unwrap_or(current_muted);

        self.record_entry(endpoint, process, volume, muted);

        let mut dispatches = Vec::new();
        for session in self.live_sessions.values_mut() {
            if &session.endpoint != endpoint || &session.process != process {
                continue;
            }
            session.volume = volume;
            session.muted = muted;
            dispatches.push(Dispatch::new(
                generation,
                CoreCommand::ApplySessionVolume {
                    instance: session.instance.clone(),
                    volume,
                    muted,
                },
            ));
        }
        // Always a new revision: even with no live session to apply to, the
        // saved entry the snapshot publishes has changed.
        self.revision += 1;
        dispatches
    }

    /// Best known (volume, muted) for a profile key: the stored entry first,
    /// then any live session with that key, then "unattenuated, unmuted".
    fn resolve_entry(&self, endpoint: &EndpointId, process: &ProcessKey) -> (f32, bool) {
        if let Some(entry) = self
            .store
            .endpoints
            .get(endpoint)
            .and_then(|profile| profile.sessions.get(process))
        {
            return (entry.volume, entry.muted);
        }
        if let Some(session) = self
            .live_sessions
            .values()
            .find(|s| &s.endpoint == endpoint && &s.process == process)
        {
            return (session.volume, session.muted);
        }
        (DEFAULT_VOLUME, false)
    }

    // ---------------------------------------------------------- persistence

    /// Arms the write-behind debounce. Already-dirty state keeps its original
    /// deadline so a continuous burst of mutations cannot postpone the write
    /// indefinitely.
    fn mark_dirty(&mut self) {
        if self.dirty_since.is_none() {
            self.dirty_since = Some(Instant::now());
        }
    }

    /// Returns a persist request once the 300 ms window has elapsed, or at
    /// once after an import or a cleanup. A write queued ahead of an import
    /// comes first. Call it until it returns `None`.
    ///
    /// `now` is supplied by the caller (the manager's event loop, or a test)
    /// rather than read here, so this stays a pure function of its inputs.
    pub fn take_persist_request(&mut self, now: Instant) -> Option<PersistRequest> {
        if let Some(request) = self.ready.pop_front() {
            return Some(self.hand_out(request));
        }
        let dirty_since = self.dirty_since?;
        if !self.persist_now && now.saturating_duration_since(dirty_since) < PERSIST_DEBOUNCE {
            return None;
        }
        self.dirty_since = None;
        self.persist_now = false;
        let request = PersistRequest(Arc::new(self.store.clone()));
        Some(self.hand_out_store(request))
    }

    /// Unconditional flush, ignoring the debounce — the shutdown path. Call
    /// it until it returns `None`: a write queued ahead of an import comes
    /// first.
    pub fn flush_persist_request(&mut self) -> Option<PersistRequest> {
        if let Some(request) = self.ready.pop_front() {
            return Some(self.hand_out(request));
        }
        self.dirty_since.take()?;
        self.persist_now = false;
        let request = PersistRequest(Arc::new(self.store.clone()));
        Some(self.hand_out_store(request))
    }

    /// How many persist requests are handed out and not yet answered.
    pub fn persist_in_flight(&self) -> u64 {
        self.persist_sent - self.persist_acked
    }

    fn hand_out(&mut self, request: PersistRequest) -> PersistRequest {
        self.persist_sent += 1;
        request
    }

    /// Hands out a write of the current store, which carries every import
    /// not yet written.
    fn hand_out_store(&mut self, request: PersistRequest) -> PersistRequest {
        let request = self.hand_out(request);
        let sent = self.persist_sent;
        for waiting in &mut self.import_replies {
            waiting.request.get_or_insert(sent);
        }
        request
    }

    /// Feedback from the persistence thread. A failed save re-arms the
    /// debounce so the next window retries instead of silently losing the
    /// change. An import is answered once the write carrying it is: done
    /// when it was saved, [`ImportProblem::NotSaved`] when it was not.
    ///
    /// An import that was waiting for this write runs now — its commands
    /// are returned — or, when the write failed, is refused as not saved.
    pub fn on_persist_result(&mut self, result: PersistResult) -> Vec<Dispatch> {
        self.persist_acked += 1;
        let acked = self.persist_acked;
        let saved = matches!(result, PersistResult::Saved);
        match result {
            PersistResult::Saved => self.persist_error = None,
            PersistResult::Failed(err) => {
                self.persist_error = Some(err);
                self.mark_dirty();
            }
        }
        let (answered, waiting) = std::mem::take(&mut self.import_replies)
            .into_iter()
            .partition(|waiting| waiting.request.is_some_and(|request| request <= acked));
        self.import_replies = waiting;
        for ImportReply { reply, outcome, .. } in answered {
            let _ = reply.send(if saved {
                Ok(outcome)
            } else {
                Err(ImportProblem::NotSaved)
            });
        }

        let (due, waiting): (Vec<DeferredImport>, Vec<DeferredImport>) =
            std::mem::take(&mut self.deferred_imports)
                .into_iter()
                .partition(|deferred| deferred.request <= acked);
        self.deferred_imports = waiting;
        let mut dispatches = Vec::new();
        for deferred in due {
            if saved {
                dispatches.extend(self.run_import(
                    &deferred.document,
                    deferred.mode,
                    deferred.import_settings,
                    deferred.reply,
                ));
            } else {
                let _ = deferred.reply.send(Err(ImportProblem::NotSaved));
            }
        }
        dispatches
    }

    /// Imports a document and holds its answer until its write is
    /// confirmed.
    fn run_import(
        &mut self,
        document: &str,
        mode: ImportMode,
        import_settings: bool,
        reply: Sender<Result<ImportOutcome, ImportProblem>>,
    ) -> Vec<Dispatch> {
        let (outcome, dispatches) =
            self.import_profiles(document, mode, import_settings, SystemTime::now());
        match outcome {
            Ok(outcome) => self.import_replies.push(ImportReply {
                request: None,
                reply,
                outcome,
            }),
            Err(problem) => {
                let _ = reply.send(Err(problem));
            }
        }
        dispatches
    }

    // -------------------------------------------------------- device priority

    /// Lets the priority rules act, once the devices and defaults Windows
    /// reported at startup are in. Starting counts as every connected device
    /// arriving at once: each rule that is on makes the first connected
    /// device of its list the default, if it is not already (ADR-0008).
    pub fn start_priority_rules(&mut self, now: Instant) -> Vec<Dispatch> {
        self.priority_armed = true;
        let mut dispatches = Vec::new();
        for flow in [DataFlow::Render, DataFlow::Capture] {
            self.rule_mut(flow).devices_changed(now, true);
            dispatches.extend(self.apply_priority(flow, now));
        }
        dispatches
    }

    /// Lets a rule whose cooldown has ended act again. The reducer has no
    /// timer of its own: the wiring layer calls this on its regular tick.
    /// A rule that stood aside drops its pause once the cooldown is over and
    /// applies at once; anything else is left alone.
    pub fn on_priority_tick(&mut self, now: Instant) -> Vec<Dispatch> {
        let mut dispatches = Vec::new();
        for flow in [DataFlow::Render, DataFlow::Capture] {
            if self.rule_mut(flow).resume(now) {
                self.revision += 1;
                dispatches.extend(self.apply_priority(flow, now));
            }
        }
        dispatches
    }

    fn rule(&self, flow: DataFlow) -> &PriorityRule {
        match flow {
            DataFlow::Render => &self.output_rule,
            DataFlow::Capture => &self.input_rule,
        }
    }

    fn rule_mut(&mut self, flow: DataFlow) -> &mut PriorityRule {
        match flow {
            DataFlow::Render => &mut self.output_rule,
            DataFlow::Capture => &mut self.input_rule,
        }
    }

    /// The connected, enabled devices of each flow: playback, then
    /// recording.
    fn present_devices(&self) -> [HashSet<EndpointId>; 2] {
        [
            self.present_for(DataFlow::Render),
            self.present_for(DataFlow::Capture),
        ]
    }

    fn present_for(&self, flow: DataFlow) -> HashSet<EndpointId> {
        self.live_endpoints
            .values()
            .filter(|view| view.is_active_for(flow))
            .map(|view| view.id.clone())
            .collect()
    }

    /// The first connected device of `flow`'s list.
    fn priority_target(&self, flow: DataFlow) -> Option<EndpointId> {
        self.store
            .settings
            .device_priority
            .list(flow)
            .devices
            .iter()
            .find(|entry| {
                self.live_endpoints
                    .get(&entry.id)
                    .is_some_and(|view| view.is_active_for(flow))
            })
            .map(|entry| entry.id.clone())
    }

    /// The device `flow`'s rule keeps the default on: the one chosen by
    /// hand while that choice holds and the device is connected, else the
    /// first connected device of the list. A choice whose device is no
    /// longer connected is dropped here, should no device change have said
    /// so yet.
    fn rule_target(&mut self, flow: DataFlow) -> Option<EndpointId> {
        let choice = self.rule(flow).choice.clone();
        if let Some(choice) = choice {
            let connected = self
                .live_endpoints
                .get(&choice)
                .is_some_and(|view| view.is_active_for(flow));
            if connected {
                return Some(choice);
            }
            self.rule_mut(flow).choice = None;
        }
        self.priority_target(flow)
    }

    /// Whether `id` holds every role a switch changes, as Windows last
    /// reported the defaults of `flow`.
    fn holds_roles(&self, flow: DataFlow, id: &EndpointId) -> bool {
        let roles = self.store.settings.switch_roles;
        let defaults = match flow {
            DataFlow::Render => &self.role_defaults,
            DataFlow::Capture => &self.capture_role_defaults,
        };
        [
            (roles.console, Role::Console),
            (roles.multimedia, Role::Multimedia),
            (roles.communications, Role::Communications),
        ]
        .into_iter()
        .filter(|(selected, _)| *selected)
        .all(|(_, role)| defaults.get(role) == Some(id))
    }

    /// What `flow`'s rule does now: asks for its device (see
    /// [`StateManager::rule_target`]: a choice made by hand while it holds,
    /// else the first connected device of its list), through the same
    /// command a switch from the panel sends, unless that device already
    /// holds every role a switch changes, a request for it is on its way, or
    /// the rule stands aside after hitting its loop limit.
    ///
    /// Only a device change and Windows settling after one bring the rule
    /// here with a choice in place, so the chosen device is put back only
    /// when Windows moved the default in reaction to a device, never when
    /// the user or another tool did.
    ///
    /// Nothing while the rules are not started yet, while switching is
    /// unavailable (built without it, or refused by Windows), while the rule
    /// is off, and while no role is configured for a switch to change.
    fn apply_priority(&mut self, flow: DataFlow, now: Instant) -> Vec<Dispatch> {
        let roles = self.store.settings.switch_roles;
        if !self.priority_armed
            || !self.switching_available
            || roles.is_empty()
            || !self.store.settings.device_priority.list(flow).enabled
        {
            return Vec::new();
        }
        let target = self.rule_target(flow);
        let held = target.as_ref().is_some_and(|id| self.holds_roles(flow, id));
        match self.rule_mut(flow).decide(target.as_ref(), held, now) {
            Decision::Nothing => Vec::new(),
            Decision::Switch(id) => {
                self.notices.push(RuleNotice::PrioritySwitch {
                    flow,
                    endpoint: id.clone(),
                });
                self.revision += 1;
                vec![Dispatch::new(
                    self.switch_generation,
                    CoreCommand::SetDefaultEndpoint { id, roles },
                )]
            }
            Decision::StandAside => {
                self.notices.push(RuleNotice::PriorityPaused {
                    flow,
                    cooldown: PRIORITY_COOLDOWN,
                });
                self.record_priority_event(PriorityEvent::Paused { flow });
                Vec::new()
            }
        }
    }

    /// Devices arrived or left, `before` being the connected devices of
    /// each flow beforehand. For each flow whose connected devices changed,
    /// the rule starts settling — a new default Windows reports in a moment
    /// is its reaction, not a choice — and a choice made by hand is lifted
    /// when a listed device is among them, or the chosen device left. Then
    /// the rule applies.
    fn on_devices_changed(
        &mut self,
        before: [HashSet<EndpointId>; 2],
        now: Instant,
    ) -> Vec<Dispatch> {
        let mut dispatches = Vec::new();
        let [render, capture] = before;
        for (flow, before) in [(DataFlow::Render, render), (DataFlow::Capture, capture)] {
            let after = self.present_for(flow);
            if after == before {
                continue;
            }
            let list = self.store.settings.device_priority.list(flow);
            let choice = self.rule(flow).choice.as_ref();
            let lifts_choice = before
                .symmetric_difference(&after)
                .any(|id| list.contains(id))
                || choice.is_some_and(|choice| before.contains(choice) && !after.contains(choice));
            self.rule_mut(flow).devices_changed(now, lifts_choice);
            self.revision += 1;
            dispatches.extend(self.apply_priority(flow, now));
        }
        dispatches
    }

    /// A role of `flow` moved to `id`. For a role a switch changes, the rule
    /// learns who moved it: its own request (done once every role holds the
    /// device, which is announced), Windows settling after a device change
    /// (the rule applies again), or a choice (which holds the rule back).
    fn on_priority_default(
        &mut self,
        flow: DataFlow,
        role: Role,
        id: Option<EndpointId>,
        now: Instant,
    ) -> Vec<Dispatch> {
        let roles = self.store.settings.switch_roles;
        let watched = match role {
            Role::Console => roles.console,
            Role::Multimedia => roles.multimedia,
            Role::Communications => roles.communications,
        };
        // No default at all is the last device leaving, which the device
        // change itself already handles.
        let Some(id) = id.filter(|_| self.priority_armed && watched) else {
            return Vec::new();
        };
        match self.rule(flow).cause(&id, now) {
            Cause::Rule => {
                if self.holds_roles(flow, &id) {
                    self.rule_mut(flow).pending = None;
                    let name = self.priority_name(&id);
                    self.record_priority_event(PriorityEvent::Switched {
                        flow,
                        endpoint: id,
                        name,
                    });
                }
                Vec::new()
            }
            Cause::Choice => {
                self.rule_mut(flow).choose(id);
                self.revision += 1;
                Vec::new()
            }
            Cause::System => self.apply_priority(flow, now),
        }
    }

    fn record_priority_event(&mut self, event: PriorityEvent) {
        self.priority_event = Some(event);
        self.priority_sequence += 1;
        self.revision += 1;
    }

    /// Stores `flow`'s rule: its switch and its devices, most wanted first.
    /// A repeat, an id that names nothing, a device not known to be of
    /// `flow` (one already listed stays, known or not) and anything past
    /// [`MAX_PRIORITY_DEVICES`] are dropped. A new device that is connected
    /// is remembered, so it can be named once it is unplugged.
    ///
    /// A change starts the rule afresh — a choice made by hand and the loop
    /// limit are forgotten — and applies it at once. A change that changes
    /// nothing does neither.
    fn set_device_priority(
        &mut self,
        flow: DataFlow,
        enabled: bool,
        devices: Vec<EndpointId>,
        now: Instant,
    ) -> Vec<Dispatch> {
        let current = self.store.settings.device_priority.list(flow).clone();
        let mut seen = HashSet::new();
        let devices: Vec<PriorityEntry> = devices
            .into_iter()
            .filter(|id| !id.trim().is_empty())
            .filter(|id| current.contains(id) || self.known_flow(id) == Some(flow))
            .filter(|id| seen.insert(id.clone()))
            .take(MAX_PRIORITY_DEVICES)
            .map(|id| {
                // A name that is only the id says nothing a later read of the
                // real one could not; it is not stored.
                let name = Some(self.priority_name(&id))
                    .filter(|name| **name != *id)
                    .map_or_else(String::new, |name| name.to_string());
                PriorityEntry { id, name }
            })
            .collect();
        let list = PriorityList { enabled, devices };
        if list == current {
            return Vec::new();
        }
        let wall = SystemTime::now();
        for entry in &list.devices {
            if !current.contains(&entry.id) && self.live_endpoints.contains_key(&entry.id) {
                self.touch_endpoint_as(&entry.id, Some(flow), wall);
            }
        }
        *self.store.settings.device_priority.list_mut(flow) = list;
        self.mark_dirty();
        self.revision += 1;
        self.rule_mut(flow).restart();
        self.apply_priority(flow, now)
    }

    /// The flow `id` is known to be: its own word while it is here, else
    /// what the store remembers of it.
    fn known_flow(&self, id: &EndpointId) -> Option<DataFlow> {
        match self.live_endpoints.get(id) {
            Some(view) => view.flow,
            None => self.store.endpoints.get(id).map(|profile| profile.flow),
        }
    }

    /// What to call a device in a priority list: its own name while it is
    /// here, else the one the list stored, else the one the store
    /// remembers, else its id.
    /// A live name that is only the id (the core could not read the real
    /// one) yields to a stored one.
    fn priority_name(&self, id: &EndpointId) -> Arc<str> {
        if let Some(view) = self
            .live_endpoints
            .get(id)
            .filter(|view| view.friendly_name != *id)
        {
            return view.friendly_name.clone();
        }
        self.store
            .settings
            .device_priority
            .outputs
            .devices
            .iter()
            .chain(&self.store.settings.device_priority.inputs.devices)
            .find(|entry| &entry.id == id && !entry.name.is_empty())
            .map_or_else(
                || self.known_friendly_name(id),
                |entry| Arc::from(entry.name.as_str()),
            )
    }

    /// A listed device arrived under a name the list does not have yet. A
    /// name that is only the id — the core falls back to it when the real
    /// one cannot be read — never replaces one.
    fn rename_priority_entry(&mut self, id: &EndpointId, name: &str) {
        if name.is_empty() || name == &**id {
            return;
        }
        let priority = &mut self.store.settings.device_priority;
        let mut renamed = false;
        for entry in priority
            .outputs
            .devices
            .iter_mut()
            .chain(priority.inputs.devices.iter_mut())
            .filter(|entry| &entry.id == id && entry.name != name)
        {
            entry.name = name.to_owned();
            renamed = true;
        }
        if renamed {
            self.mark_dirty();
        }
    }

    /// `flow`'s rule as the interface shows it.
    fn priority_view(&self, flow: DataFlow) -> PriorityView {
        let list = self.store.settings.device_priority.list(flow);
        let present = |id: &EndpointId| {
            self.live_endpoints
                .get(id)
                .is_some_and(|view| view.is_active_for(flow))
        };
        let devices = list
            .devices
            .iter()
            .map(|entry| PriorityDevice {
                id: entry.id.clone(),
                name: self.priority_name(&entry.id),
                present: present(&entry.id),
            })
            .collect();

        let mut others: Vec<PriorityDevice> = self
            .live_endpoints
            .values()
            .filter(|view| view.flow == Some(flow))
            .map(|view| view.id.clone())
            .chain(
                self.store
                    .endpoints
                    .iter()
                    .filter(|(id, profile)| {
                        profile.flow == flow && !self.live_endpoints.contains_key(*id)
                    })
                    .map(|(id, _)| id.clone()),
            )
            .filter(|id| !list.contains(id))
            .map(|id| PriorityDevice {
                name: self.priority_name(&id),
                present: present(&id),
                id,
            })
            .collect();
        others.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));

        let rule = self.rule(flow);
        let target = self.priority_target(flow);
        let status = if !list.enabled {
            PriorityStatus::Off
        } else if list.devices.is_empty() {
            PriorityStatus::Empty
        } else if let Some(choice) = rule
            .choice
            .clone()
            .filter(|choice| Some(choice) != target.as_ref())
        {
            // A choice holds the default whether or not the rule is paused.
            PriorityStatus::Manual(choice)
        } else if rule.stood_aside {
            PriorityStatus::Paused
        } else {
            match target {
                Some(target) => PriorityStatus::Following(target),
                None => PriorityStatus::NoneConnected,
            }
        };
        PriorityView {
            enabled: list.enabled,
            devices,
            others,
            status,
        }
    }

    // --------------------------------------------------------------- pruning

    /// Removes the saved entries not seen for `settings.prune_after_days`,
    /// by each entry's time (when its application was last seen on the
    /// device or its level last set); an entry whose time is unknown stays.
    /// A device left with no entry is forgotten as well once it has not been
    /// seen for as long, unless it is present, the default, bound to a
    /// shortcut, in a priority list (or the default input).
    /// `prune_after_days == 0` turns all of
    /// it off. Returns the
    /// number of entries removed; a cleanup that removed anything is written
    /// at once.
    pub fn prune(&mut self, now: SystemTime) -> usize {
        let days = self.store.settings.prune_after_days;
        if days == PRUNE_DAYS_OFF {
            return 0;
        }
        let (mut pruned, mut removed) =
            profile_transfer::prune_stale(&self.store, unix_seconds(now), days);
        // Put back what a cleanup never removes.
        let live = self.playing();
        for (endpoint, profile) in &self.store.endpoints {
            for (process, entry) in &profile.sessions {
                if !self.kept_by_cleanup(&live, endpoint, process, entry) {
                    continue;
                }
                if let Some(target) = pruned.endpoints.get_mut(endpoint) {
                    if target.sessions.insert(process.clone(), *entry).is_none() {
                        removed -= 1;
                    }
                }
            }
        }

        let max_age = Duration::from_secs(u64::from(days) * SECONDS_PER_DAY);
        let bound: HashSet<&EndpointId> = self
            .store
            .settings
            .device_hotkeys
            .iter()
            .map(|device| &device.endpoint_id)
            .collect();
        let before = pruned.endpoints.len();
        pruned.endpoints.retain(|id, profile| {
            !profile.sessions.is_empty()
                || self.live_endpoints.contains_key(id)
                || self.default_endpoint.as_ref() == Some(id)
                || self.capture_default.as_ref() == Some(id)
                || bound.contains(id)
                || self.store.settings.device_priority.contains(id)
                // A `last_seen` in the future (clock moved backwards) is
                // treated as fresh rather than as an error.
                || now
                    .duration_since(profile.last_seen)
                    .map_or(true, |age| age < max_age)
        });
        let forgotten = before - pruned.endpoints.len();

        if removed + forgotten > 0 {
            self.store = pruned;
            self.mark_dirty();
            self.persist_now = true;
            // The saved entries and remembered devices are published.
            self.revision += 1;
        }
        removed
    }

    /// The cleanup at startup: [`StateManager::prune`], except in the run
    /// that brought an older store forward, whose entry times were only just
    /// set. A cleanup the user confirms is never held back.
    pub fn prune_at_startup(&mut self, now: SystemTime) -> usize {
        if self.upgraded {
            return 0;
        }
        self.prune(now)
    }

    /// Every device and application with an unexpired live session, built
    /// once per pass rather than searched for each saved entry.
    fn playing(&self) -> HashSet<(EndpointId, ProcessKey)> {
        self.live_sessions
            .values()
            .filter(|session| session.state != SessionState::Expired)
            .map(|session| (session.endpoint.clone(), session.process.clone()))
            .collect()
    }

    /// Whether a cleanup leaves this entry alone whatever its age: it is
    /// locked, its application has rules (a preferred output, a release
    /// pending), or it is playing on the device right now (`live`, from
    /// [`StateManager::playing`]).
    fn kept_by_cleanup(
        &self,
        live: &HashSet<(EndpointId, ProcessKey)>,
        endpoint: &EndpointId,
        process: &ProcessKey,
        entry: &SessionEntry,
    ) -> bool {
        entry.locked
            || self
                .store
                .apps
                .get(process)
                .is_some_and(|rules| !rules.is_empty())
            || live.contains(&(endpoint.clone(), process.clone()))
    }

    /// Stores a new cleanup age, brought into bounds, and applies it.
    fn set_prune_after_days(&mut self, days: u32, now: SystemTime) -> usize {
        let days = clamp_prune_days(days);
        if self.store.settings.prune_after_days != days {
            self.store.settings.prune_after_days = days;
            self.mark_dirty();
            self.revision += 1;
        }
        self.prune(now)
    }

    // -------------------------------------------------------- import/export

    /// The saved profiles as an export document, with or without the
    /// settings. Refused when the document could not be imported again.
    pub fn export_profiles(
        &self,
        include_settings: bool,
        now: SystemTime,
    ) -> Result<String, ImportProblem> {
        if !profile_transfer::has_content(&self.store, include_settings) {
            return Err(ImportProblem::Empty);
        }
        if !profile_transfer::fits_import_limits(&self.store, include_settings) {
            return Err(ImportProblem::TooLarge);
        }
        let document =
            profile_transfer::export_document(&self.store, include_settings, unix_seconds(now));
        if document.len() > MAX_DOCUMENT_BYTES {
            return Err(ImportProblem::TooLarge);
        }
        Ok(document)
    }

    /// What importing `document` would do to the profiles saved now. The
    /// entry counts do not depend on the mode; the output changes are
    /// counted for both.
    pub fn preview_import(&self, document: &str) -> Result<ImportSummary, ImportProblem> {
        let imported = profile_transfer::parse_import(document).map_err(problem)?;
        let recording = self.recording_or_unknown();
        let (merged, preview) = profile_transfer::apply_import_with(
            &self.store,
            &imported,
            MergeMode::Merge,
            false,
            &recording,
        );
        if !profile_transfer::brings_content(&preview, &imported) {
            return Err(ImportProblem::Empty);
        }
        let (replaced, _) = profile_transfer::apply_import_with(
            &self.store,
            &imported,
            MergeMode::Replace,
            false,
            &recording,
        );
        Ok(summary(
            preview,
            changed_routes(&self.store, &merged),
            changed_routes(&self.store, &replaced),
        ))
    }

    /// Imports `document` and applies the result to what is playing: each
    /// live session with a saved level gets it, and an application whose
    /// rules changed is routed again. The store is written at once; the
    /// repository rotates the previous document into its backup as usual.
    ///
    /// Imported entries count as seen now, so a cleanup does not remove what
    /// the user has just chosen to bring back. Shortcuts from imported
    /// settings that would share a combination keep the first, as on load.
    pub fn import_profiles(
        &mut self,
        document: &str,
        mode: ImportMode,
        import_settings: bool,
        now: SystemTime,
    ) -> (Result<ImportOutcome, ImportProblem>, Vec<Dispatch>) {
        let mut imported = match profile_transfer::parse_import(document) {
            Ok(imported) => imported,
            Err(err) => return (Err(problem(err)), Vec::new()),
        };
        for profile in imported.endpoints.values_mut() {
            for entry in profile.sessions.values_mut() {
                entry.updated_at = now;
            }
        }
        let mode = match mode {
            ImportMode::Merge => MergeMode::Merge,
            ImportMode::Replace => MergeMode::Replace,
        };
        let recording = self.recording_or_unknown();
        let (mut result, preview) = profile_transfer::apply_import_with(
            &self.store,
            &imported,
            mode,
            import_settings,
            &recording,
        );
        // Judged after the levels of recording devices are left out: a file
        // whose only levels were theirs would leave a Replace erasing every
        // saved output for nothing.
        if !profile_transfer::brings_content(&preview, &imported) {
            return (Err(ImportProblem::Empty), Vec::new());
        }
        let routes = changed_routes(&self.store, &result);
        let settings_applied = import_settings && preview.has_settings;
        if settings_applied {
            let mut shortcuts = result.settings.shortcuts();
            if shortcuts.drop_conflicts() {
                result.settings.set_shortcuts(shortcuts);
            }
        }

        let before = std::mem::replace(&mut self.store, result);
        self.mark_dirty();
        self.persist_now = true;
        self.revision += 1;

        let settings = settings_applied.then(|| imported_settings(&self.store.settings));
        if let Some(settings) = &settings {
            self.imported_settings = Some(Arc::new(settings.clone()));
            self.settings_sequence += 1;
        }
        let outcome = ImportOutcome {
            summary: summary(preview, routes, routes),
            settings,
        };
        let mut dispatches = self.apply_imported(&before, &imported);
        // A priority list the import changed starts its rule afresh, as a
        // change made in the settings would.
        let started = Instant::now();
        for flow in [DataFlow::Render, DataFlow::Capture] {
            let list = self.store.settings.device_priority.list(flow);
            if list != before.settings.device_priority.list(flow) {
                self.rule_mut(flow).restart();
                dispatches.extend(self.apply_priority(flow, started));
            }
        }
        (Ok(outcome), dispatches)
    }

    /// Puts what an import changed into effect for the live sessions.
    ///
    /// Every live session whose level the file carries is sent it, even when
    /// the saved level was already the same: the saved level says nothing
    /// about each session. A resync may have saved that level while an older
    /// restore is still queued in the core, and an outside change may have
    /// moved only one of an application's sessions. The core runs commands
    /// in order, so the import's write lands after anything queued before
    /// it.
    fn apply_imported(&mut self, before: &ProfileStore, imported: &ProfileStore) -> Vec<Dispatch> {
        let generation = self.switch_generation;
        let mut sessions: Vec<SessionView> = self.live_sessions.values().cloned().collect();
        sessions.sort_by(|a, b| a.instance.cmp(&b.instance));

        let mut dispatches = Vec::new();
        for session in &sessions {
            // Only a session on a device known to play gets a level: a
            // recording device's level is the microphone's own, and one of
            // unknown flow may be a microphone.
            let playback = self
                .live_endpoints
                .get(&session.endpoint)
                .is_some_and(|view| view.flow == Some(DataFlow::Render));
            if !has_stable_identity(&session.process) || !playback {
                continue;
            }
            let entry_in = |store: &ProfileStore| {
                store
                    .endpoints
                    .get(&session.endpoint)
                    .and_then(|profile| profile.sessions.get(&session.process))
                    .copied()
            };
            let Some(entry) = entry_in(&self.store) else {
                continue;
            };
            let unchanged = entry_in(before).is_some_and(|old| {
                old.volume == entry.volume && old.muted == entry.muted && old.locked == entry.locked
            });
            if unchanged && entry_in(imported).is_none() {
                continue;
            }
            // Sent whatever the live view says: a restore still in flight
            // may yet move the session, and this command lands after it.
            dispatches.push(Dispatch::new(
                generation,
                CoreCommand::ApplySessionVolume {
                    instance: session.instance.clone(),
                    volume: clamp_volume(entry.volume),
                    muted: entry.muted,
                },
            ));
            // A level or lock that changed starts the session's loop limit
            // afresh; every other session keeps its own.
            if !unchanged {
                self.lock_guards.remove(&session.instance);
            }
            self.restoring
                .insert(session.instance.clone(), Instant::now());
        }

        let mut changed: Vec<ProcessKey> = self
            .store
            .apps
            .keys()
            .chain(before.apps.keys())
            .filter(|process| self.store.apps.get(*process) != before.apps.get(*process))
            .cloned()
            .collect();
        changed.sort();
        changed.dedup();
        for process in changed {
            self.new_intent(&process);
            let instances: Vec<SessionInstanceId> = sessions
                .iter()
                .filter(|s| s.process == process)
                .map(|s| s.instance.clone())
                .collect();
            dispatches.extend(
                instances
                    .iter()
                    .filter_map(|instance| self.route_session(instance)),
            );
        }
        dispatches
    }

    // --------------------------------------------------------------- helpers

    /// Refreshes the time of a saved entry whose application was just seen,
    /// when it has grown older than [`SEEN_REFRESH`]. The time is what the
    /// cleanup goes by, so an application in daily use is never removed just
    /// because its level has not changed in a while.
    fn mark_seen(&mut self, endpoint: &EndpointId, process: &ProcessKey, now: SystemTime) {
        let Some(entry) = self
            .store
            .endpoints
            .get_mut(endpoint)
            .and_then(|profile| profile.sessions.get_mut(process))
        else {
            return;
        };
        let stale = now
            .duration_since(entry.updated_at)
            .is_ok_and(|age| age > SEEN_REFRESH);
        if stale {
            entry.updated_at = now;
            self.mark_dirty();
            self.revision += 1;
        }
    }

    /// Writes one profile entry and arms the debounce.
    ///
    /// A process key of the form `pid:<n>` is a last-resort placeholder for a
    /// process whose real image name could not be recovered; a bare pid is
    /// not a stable identity across restarts, so persisting it would leave
    /// the profile store with an entry that means nothing after reboot and
    /// could even be matched against the wrong process once the pid is
    /// reused. Such an entry is skipped here — the caller has already
    /// updated the live view, so the session is still tracked correctly for
    /// the current run, it just never reaches disk.
    fn record_entry(
        &mut self,
        endpoint: &EndpointId,
        process: &ProcessKey,
        volume: f32,
        muted: bool,
    ) {
        if process.starts_with("pid:") {
            return;
        }
        // Windows ties a shared-mode capture session's level to the
        // microphone's own level: setting one application's level sets it
        // for every application recording from the device. Saving it per
        // application and restoring it would move everyone else's level too,
        // so a microphone keeps no saved level, and with none, no lock.
        if self.is_capture(endpoint) {
            return;
        }
        let now = SystemTime::now();
        // A new level keeps the entry's lock: locking is a choice about the
        // entry, not about the level it holds.
        let locked = self
            .store
            .endpoints
            .get(endpoint)
            .and_then(|profile| profile.sessions.get(process))
            .is_some_and(|entry| entry.locked);
        let entry = SessionEntry {
            volume: clamp_volume(volume),
            muted,
            updated_at: now,
            locked,
        };
        self.touch_endpoint(endpoint, now)
            .sessions
            .insert(process.clone(), entry);
        self.mark_dirty();
    }

    /// Returns the profile for `endpoint`, creating it if needed, refreshing
    /// `last_seen` and filling in a friendly name and the flow once they are
    /// known. A device whose flow is not known yet is taken for playback
    /// until it is.
    fn touch_endpoint(&mut self, endpoint: &EndpointId, now: SystemTime) -> &mut EndpointProfile {
        self.touch_endpoint_as(endpoint, None, now)
    }

    /// [`StateManager::touch_endpoint`] for a device whose flow the caller
    /// knows, whether or not the device has been announced yet.
    fn touch_endpoint_as(
        &mut self,
        endpoint: &EndpointId,
        known_flow: Option<DataFlow>,
        now: SystemTime,
    ) -> &mut EndpointProfile {
        let live = self.live_endpoints.get(endpoint);
        let friendly_name = live
            .map(|view| view.friendly_name.to_string())
            .unwrap_or_default();
        let flow = live.and_then(|view| view.flow).or(known_flow);

        let profile = self
            .store
            .endpoints
            .entry(endpoint.clone())
            .or_insert_with(|| EndpointProfile {
                friendly_name: String::new(),
                flow: flow.unwrap_or_default(),
                last_seen: now,
                sessions: HashMap::new(),
            });
        if !friendly_name.is_empty() {
            profile.friendly_name = friendly_name;
        }
        if let Some(flow) = flow {
            profile.flow = flow;
        }
        profile.last_seen = now;
        if profile.flow == DataFlow::Capture && !profile.sessions.is_empty() {
            self.clear_recording_levels(endpoint);
        }
        self.store
            .endpoints
            .get_mut(endpoint)
            .expect("the profile was just made")
    }

    /// Display name for an endpoint we only know by id: the stored profile
    /// name if we have one, otherwise the id itself (better than a blank row).
    fn known_friendly_name(&self, id: &EndpointId) -> Arc<str> {
        self.store
            .endpoints
            .get(id)
            .map(|profile| profile.friendly_name.as_str())
            .filter(|name| !name.is_empty())
            .map_or_else(|| id.clone(), Arc::from)
    }
}

/// Seconds since the Unix epoch; zero for a time before it.
fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn summary(preview: ImportPreview, changed_routes: usize, replace_routes: usize) -> ImportSummary {
    ImportSummary {
        endpoints: preview.endpoints,
        entries: preview.entries,
        new_entries: preview.new_entries,
        replaced_entries: preview.replaced_entries,
        has_settings: preview.has_settings,
        changed_routes,
        replace_routes,
    }
}

/// How many applications play somewhere else in `after` than in `before`:
/// a preferred output that changes, and a release that newly takes one
/// away.
fn changed_routes(before: &ProfileStore, after: &ProfileStore) -> usize {
    // `Some(Some(device))` routed, `Some(None)` being released, `None`
    // following the default untouched.
    let route = |store: &ProfileStore, process: &ProcessKey| {
        store
            .apps
            .get(process)
            .and_then(|rules| match &rules.preferred_endpoint {
                Some(device) => Some(Some(device.clone())),
                None if rules.clear_pending => Some(None),
                None => None,
            })
    };
    let processes: HashSet<&ProcessKey> = before.apps.keys().chain(after.apps.keys()).collect();
    processes
        .into_iter()
        .filter(|process| route(before, process) != route(after, process))
        .count()
}

fn problem(error: ImportError) -> ImportProblem {
    match error {
        ImportError::NotJson => ImportProblem::NotJson,
        ImportError::WrongFormat => ImportProblem::WrongFormat,
        ImportError::UnsupportedVersion(version) => ImportProblem::UnsupportedVersion(version),
        ImportError::Empty => ImportProblem::Empty,
        ImportError::TooLarge => ImportProblem::TooLarge,
    }
}

fn imported_settings(settings: &Settings) -> ImportedSettings {
    ImportedSettings {
        hotkey: settings.hotkey,
        cycle_hotkey: settings.cycle_hotkey,
        device_hotkeys: settings.device_hotkeys.clone(),
        autostart: settings.autostart,
        widget_visible: settings.widget_visible,
        theme_mode: settings.theme_mode,
        theme_id: settings.theme_id,
        accent_override: settings.accent_override,
        language: settings.language,
        check_for_updates: settings.check_for_updates,
    }
}

/// Keeps every recorded and applied volume inside `0.0..=1.0`. `NaN` collapses
/// to `0.0` because `clamp` panics on a `NaN` bound and `max` propagates it.
fn clamp_volume(volume: f32) -> f32 {
    if volume.is_nan() {
        return 0.0;
    }
    volume.clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::InMemoryRepository;
    use resonance_core::messages::{DisconnectReason, SessionInfo};

    const HEADPHONES: &str = "{headphones}";
    const SPEAKERS: &str = "{speakers}";

    fn id(s: &str) -> EndpointId {
        EndpointId::from(s)
    }

    fn manager() -> StateManager {
        StateManager::from_store(ProfileStore::default())
    }

    fn endpoint_added(endpoint: &str, friendly_name: &str) -> AudioEvent {
        AudioEvent::EndpointAdded {
            id: id(endpoint),
            friendly_name: Arc::from(friendly_name),
            flow: Some(DataFlow::Render),
            state: EndpointState::Active,
        }
    }

    const MICROPHONE: &str = "{microphone}";

    fn microphone_added(endpoint: &str, friendly_name: &str) -> AudioEvent {
        AudioEvent::EndpointAdded {
            id: id(endpoint),
            friendly_name: Arc::from(friendly_name),
            flow: Some(DataFlow::Capture),
            state: EndpointState::Active,
        }
    }

    fn capture_default_changed(endpoint: Option<&str>) -> AudioEvent {
        AudioEvent::DefaultEndpointChanged {
            flow: DataFlow::Capture,
            role: Role::Multimedia,
            id: endpoint.map(id),
        }
    }

    fn default_changed(endpoint: Option<&str>) -> AudioEvent {
        AudioEvent::DefaultEndpointChanged {
            flow: DataFlow::Render,
            role: Role::Multimedia,
            id: endpoint.map(id),
        }
    }

    fn session_created(endpoint: &str, process: &str, instance: &str, volume: f32) -> AudioEvent {
        AudioEvent::SessionCreated {
            endpoint: id(endpoint),
            session: SessionInfo {
                instance: SessionInstanceId::from(instance),
                process: ProcessKey::from(process),
                pid: 4242,
                endpoint: id(endpoint),
                volume,
                muted: false,
                state: SessionState::Active,
            },
        }
    }

    /// (instance, volume, muted) of every `ApplySessionVolume` in `dispatches`.
    fn applies(dispatches: &[Dispatch]) -> Vec<(String, f32, bool)> {
        dispatches
            .iter()
            .filter_map(|d| match &d.command {
                CoreCommand::ApplySessionVolume {
                    instance,
                    volume,
                    muted,
                } => Some((instance.to_string(), *volume, *muted)),
                _ => None,
            })
            .collect()
    }

    fn resyncs(dispatches: &[Dispatch]) -> Vec<String> {
        dispatches
            .iter()
            .filter_map(|d| match &d.command {
                CoreCommand::ResyncEndpoint(endpoint) => Some(endpoint.to_string()),
                _ => None,
            })
            .collect()
    }

    fn stored(manager: &StateManager, endpoint: &str, process: &str) -> Option<SessionEntry> {
        manager
            .store()
            .endpoints
            .get(&id(endpoint))
            .and_then(|p| p.sessions.get(&ProcessKey::from(process)))
            .copied()
    }

    /// Repository whose `load` always fails, for the corrupt-store path.
    struct FailingRepository;

    impl ProfileRepository for FailingRepository {
        fn load(&self) -> Result<ProfileStore, RepoError> {
            Err(RepoError::Deserialize("bad json".into()))
        }
        fn save(&self, _store: &ProfileStore) -> Result<(), RepoError> {
            Ok(())
        }
    }

    #[test]
    fn new_loads_the_store_from_the_repository() {
        let mut seed = ProfileStore::default();
        seed.settings.prune_after_days = 7;
        let repo = InMemoryRepository::seeded(seed.clone());

        let manager = StateManager::new(&repo);

        assert_eq!(manager.store(), &seed);
        assert!(manager.load_error().is_none());
    }

    #[test]
    fn new_falls_back_to_default_store_when_load_fails() {
        let manager = StateManager::new(&FailingRepository);

        assert_eq!(manager.store(), &ProfileStore::default());
        assert!(matches!(
            manager.load_error(),
            Some(RepoError::Deserialize(_))
        ));
    }

    #[test]
    fn a_recording_default_change_is_tracked_but_restores_nothing() {
        let mut m = manager();
        m.handle_audio_event(microphone_added(MICROPHONE, "Microphone"));
        m.handle_audio_event(session_created(MICROPHONE, "discord.exe", "m1", 0.3));

        let out = m.handle_audio_event(capture_default_changed(Some(MICROPHONE)));

        assert!(out.is_empty(), "a microphone level is never restored");
        let snapshot = m.snapshot();
        assert_eq!(snapshot.capture_default.as_deref(), Some(MICROPHONE));
        assert_eq!(
            snapshot.capture_role_defaults.multimedia.as_deref(),
            Some(MICROPHONE)
        );
        assert_eq!(m.store().endpoints[&id(MICROPHONE)].flow, DataFlow::Capture);
        // The playback default and its switch generation are untouched.
        assert!(m.default_endpoint().is_none());
        assert!(snapshot.default_endpoint.is_none());
        assert_eq!(m.current_switch_generation(), 0);

        // The other roles are tracked, and do not move the default input.
        let out = m.handle_audio_event(AudioEvent::DefaultEndpointChanged {
            flow: DataFlow::Capture,
            role: Role::Communications,
            id: Some(id("{other-mic}")),
        });
        assert!(out.is_empty());
        let snapshot = m.snapshot();
        assert_eq!(snapshot.capture_default.as_deref(), Some(MICROPHONE));
        assert_eq!(
            snapshot.capture_role_defaults.communications.as_deref(),
            Some("{other-mic}")
        );

        m.handle_audio_event(capture_default_changed(None));
        assert_eq!(m.snapshot().capture_default, None);
    }

    /// The news of a new default input can reach the reducer before the
    /// device itself; it is still remembered as a recording device, and a
    /// device announced with the other flow corrects what was stored.
    #[test]
    fn a_default_input_announced_early_is_remembered_as_one() {
        let mut m = manager();
        m.handle_audio_event(capture_default_changed(Some(MICROPHONE)));
        assert_eq!(m.store().endpoints[&id(MICROPHONE)].flow, DataFlow::Capture);
        m.handle_audio_event(microphone_added(MICROPHONE, "Microphone"));
        m.handle_audio_event(AudioEvent::EndpointRemoved(id(MICROPHONE)));
        assert!(
            m.snapshot().known_endpoints.is_empty(),
            "never offered for an output shortcut"
        );

        // A microphone stored as an output (by a build that did not know
        // recording devices) takes the device's word once it is seen.
        let mut store = ProfileStore::default();
        store.endpoints.insert(
            id(MICROPHONE),
            profile(&[("obs64.exe", entry_at(0.5, days_ago(1)))]),
        );
        let mut m = clean(StateManager::from_store(store));
        m.handle_audio_event(AudioEvent::EndpointStateChanged {
            id: id(MICROPHONE),
            state: EndpointState::Active,
            flow: Some(DataFlow::Capture),
        });
        let stored = &m.store().endpoints[&id(MICROPHONE)];
        assert_eq!(stored.flow, DataFlow::Capture);
        assert!(stored.sessions.is_empty(), "a microphone keeps no level");
        assert!(m.is_dirty(), "the correction is written");
        m.handle_audio_event(AudioEvent::EndpointRemoved(id(MICROPHONE)));
        assert!(m.snapshot().known_endpoints.is_empty());
    }

    #[test]
    fn console_and_communications_roles_do_not_trigger_a_restore() {
        let mut m = manager();

        for role in [Role::Console, Role::Communications] {
            let out = m.handle_audio_event(AudioEvent::DefaultEndpointChanged {
                flow: DataFlow::Render,
                role,
                id: Some(id(HEADPHONES)),
            });
            assert!(out.is_empty());
        }

        assert!(m.default_endpoint().is_none());
        assert_eq!(m.current_switch_generation(), 0);
    }

    #[test]
    fn repeated_default_change_to_the_same_endpoint_restores_once() {
        let mut m = manager();
        m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s1", 0.5));

        let first = m.handle_audio_event(default_changed(Some(HEADPHONES)));
        let second = m.handle_audio_event(default_changed(Some(HEADPHONES)));

        assert_eq!(resyncs(&first), vec![HEADPHONES.to_string()]);
        assert!(second.is_empty(), "duplicate notification must be a no-op");
        assert_eq!(m.current_switch_generation(), 1);
    }

    #[test]
    fn first_sighting_seeds_the_profile_instead_of_applying() {
        let mut m = manager();

        let out = m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s1", 0.42));

        assert!(applies(&out).is_empty(), "nothing to restore yet");
        let entry = stored(&m, HEADPHONES, "spotify.exe").expect("profile seeded");
        assert_eq!(entry.volume, 0.42);
        assert!(!entry.muted);
        assert!(m.is_dirty());
    }

    #[test]
    fn pid_placeholder_process_key_is_never_persisted() {
        let mut m = manager();

        let out = m.handle_audio_event(session_created(HEADPHONES, "pid:4242", "s1", 0.42));

        assert!(applies(&out).is_empty(), "nothing to restore yet");
        assert!(
            stored(&m, HEADPHONES, "pid:4242").is_none(),
            "a bare pid is not a stable identity and must not reach the profile store"
        );
        let live = m
            .live_session(&SessionInstanceId::from("s1"))
            .expect("the live view is unaffected by the persistence guard");
        assert_eq!(live.volume, 0.42);
        assert!(
            !m.is_dirty(),
            "skipping the pid-keyed write must not arm the debounce"
        );
    }

    #[test]
    fn known_session_is_restored_on_session_created() {
        let mut m = manager();
        m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s1", 0.30));
        m.handle_audio_event(AudioEvent::SessionDisconnected {
            instance: SessionInstanceId::from("s1"),
            reason: DisconnectReason::SessionDisconnected,
        });

        let out = m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s2", 0.90));

        assert_eq!(applies(&out), vec![("s2".to_string(), 0.30, false)]);
        // The seeded value stays authoritative; the fresh session's 0.90 is
        // what we are correcting, not what we record.
        assert_eq!(stored(&m, HEADPHONES, "spotify.exe").unwrap().volume, 0.30);
    }

    #[test]
    fn switch_restores_stored_entries_and_seeds_unknown_ones() {
        let mut m = manager();
        // Learn spotify on speakers at 0.80, then move the session there.
        m.handle_audio_event(session_created(SPEAKERS, "spotify.exe", "s1", 0.80));
        m.handle_audio_event(AudioEvent::SessionDisconnected {
            instance: SessionInstanceId::from("s1"),
            reason: DisconnectReason::DeviceRemoval,
        });
        m.handle_audio_event(session_created(SPEAKERS, "spotify.exe", "s2", 0.10));
        // discord is live on the endpoint but has no profile entry at switch
        // time, which is the seed branch of the restore loop.
        m.handle_audio_event(session_created(SPEAKERS, "discord.exe", "s3", 0.55));
        m.handle_ui_command(UiCommand::ForgetProfileEntry {
            endpoint: id(SPEAKERS),
            process: ProcessKey::from("discord.exe"),
        });

        let out = m.handle_audio_event(default_changed(Some(SPEAKERS)));

        assert_eq!(resyncs(&out), vec![SPEAKERS.to_string()]);
        assert!(
            matches!(
                out.first().map(|d| &d.command),
                Some(CoreCommand::ResyncEndpoint(_))
            ),
            "resync must be dispatched before any apply"
        );
        // spotify has a stored entry: restored. discord has none: seeded from
        // whatever it currently is, with no apply.
        assert_eq!(applies(&out), vec![("s2".to_string(), 0.80, false)]);
        assert_eq!(stored(&m, SPEAKERS, "discord.exe").unwrap().volume, 0.55);
        assert_eq!(m.default_endpoint(), Some(&id(SPEAKERS)));
    }

    #[test]
    fn sessions_on_other_endpoints_are_not_touched_by_a_switch() {
        let mut m = manager();
        m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s1", 0.20));
        m.handle_audio_event(default_changed(Some(SPEAKERS)));

        let out = m.handle_audio_event(default_changed(Some(HEADPHONES)));
        let _ = out;

        let out = m.handle_audio_event(default_changed(Some(SPEAKERS)));
        assert!(applies(&out).is_empty());
    }

    #[test]
    fn own_change_updates_live_view_but_not_the_profile() {
        let mut m = manager();
        m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s1", 0.30));
        let seeded = stored(&m, HEADPHONES, "spotify.exe").unwrap();

        m.handle_audio_event(AudioEvent::SessionVolumeChanged {
            instance: SessionInstanceId::from("s1"),
            volume: 0.77,
            muted: true,
            own_change: true,
        });

        let live = m.live_session(&SessionInstanceId::from("s1")).unwrap();
        assert_eq!(live.volume, 0.77);
        assert!(live.muted);
        assert_eq!(
            stored(&m, HEADPHONES, "spotify.exe").unwrap(),
            seeded,
            "our own write must not be recorded as user intent"
        );
    }

    #[test]
    fn user_change_is_recorded_in_the_profile() {
        let mut m = manager();
        m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s1", 0.30));

        m.handle_audio_event(AudioEvent::SessionVolumeChanged {
            instance: SessionInstanceId::from("s1"),
            volume: 0.65,
            muted: false,
            own_change: false,
        });

        let entry = stored(&m, HEADPHONES, "spotify.exe").unwrap();
        assert_eq!(entry.volume, 0.65);
        assert_eq!(
            m.live_session(&SessionInstanceId::from("s1"))
                .unwrap()
                .volume,
            0.65
        );
    }

    #[test]
    fn volume_changed_for_an_unknown_session_is_ignored() {
        let mut m = manager();

        m.handle_audio_event(AudioEvent::SessionVolumeChanged {
            instance: SessionInstanceId::from("ghost"),
            volume: 0.5,
            muted: false,
            own_change: false,
        });

        assert!(m.store().endpoints.is_empty());
        assert!(!m.is_dirty());
    }

    #[test]
    fn rapid_double_switch_bumps_the_generation_and_marks_the_first_batch_stale() {
        let mut m = manager();
        m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s1", 0.20));
        m.handle_audio_event(session_created(SPEAKERS, "spotify.exe", "s2", 0.80));

        let first = m.handle_audio_event(default_changed(Some(HEADPHONES)));
        let second = m.handle_audio_event(default_changed(Some(SPEAKERS)));

        assert_eq!(m.current_switch_generation(), 2);
        assert!(first.iter().all(|d| d.generation == 1));
        assert!(second.iter().all(|d| d.generation == 2));
        let current = m.current_switch_generation();
        assert!(first.iter().all(|d| d.is_stale(current)));
        assert!(second.iter().all(|d| !d.is_stale(current)));
    }

    #[test]
    fn debounce_holds_for_300ms_and_is_not_extended_by_later_mutations() {
        let mut m = manager();
        let t0 = Instant::now();
        m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s1", 0.20));

        assert!(m
            .take_persist_request(t0 + Duration::from_millis(100))
            .is_none());

        // A second mutation inside the window must not push the deadline out.
        m.handle_audio_event(AudioEvent::SessionVolumeChanged {
            instance: SessionInstanceId::from("s1"),
            volume: 0.25,
            muted: false,
            own_change: false,
        });

        assert!(m
            .take_persist_request(t0 + Duration::from_millis(250))
            .is_none());
        let request = m
            .take_persist_request(t0 + Duration::from_millis(500))
            .expect("window elapsed");
        assert_eq!(
            request.0.endpoints[&id(HEADPHONES)].sessions[&ProcessKey::from("spotify.exe")].volume,
            0.25
        );
        assert!(!m.is_dirty());
        assert!(m
            .take_persist_request(t0 + Duration::from_secs(10))
            .is_none());
    }

    #[test]
    fn flush_returns_pending_state_regardless_of_the_window() {
        let mut m = manager();
        assert!(m.flush_persist_request().is_none());

        m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s1", 0.20));
        assert!(m.flush_persist_request().is_some());
        assert!(!m.is_dirty());
    }

    #[test]
    fn failed_persist_rearms_the_debounce() {
        let mut m = manager();
        m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s1", 0.20));
        let t0 = Instant::now();
        m.take_persist_request(t0 + Duration::from_millis(500))
            .unwrap();
        assert!(!m.is_dirty());

        m.on_persist_result(PersistResult::Failed(RepoError::Io("disk full".into())));

        assert!(m.is_dirty(), "a failed save must be retried");
        assert!(m.persist_error().is_some());

        m.take_persist_request(Instant::now() + Duration::from_millis(500))
            .expect("retry");
        m.on_persist_result(PersistResult::Saved);
        assert!(m.persist_error().is_none());
    }

    #[test]
    fn ui_switch_endpoint_uses_the_configured_roles() {
        let mut store = ProfileStore::default();
        store.settings.switch_roles = resonance_core::messages::RoleSet {
            console: true,
            multimedia: true,
            communications: false,
        };
        let mut m = StateManager::from_store(store);
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));

        let out = m.handle_ui_command(UiCommand::SwitchEndpoint(id(SPEAKERS)));

        match out.as_slice() {
            [Dispatch {
                command: CoreCommand::SetDefaultEndpoint { id: target, roles },
                ..
            }] => {
                assert_eq!(target, &id(SPEAKERS));
                assert!(!roles.communications);
            }
            _ => panic!("expected a single SetDefaultEndpoint"),
        }
        // The switch is not "done" until the core reports it back.
        assert!(m.default_endpoint().is_none());
        assert_eq!(m.current_switch_generation(), 0);
    }

    #[test]
    fn ui_set_session_volume_records_updates_live_view_and_applies_to_all_matching_sessions() {
        let mut m = manager();
        m.handle_audio_event(session_created(HEADPHONES, "chrome.exe", "tab1", 0.50));
        m.handle_audio_event(session_created(HEADPHONES, "chrome.exe", "tab2", 0.50));
        m.handle_audio_event(session_created(SPEAKERS, "chrome.exe", "other", 0.50));

        let out = m.handle_ui_command(UiCommand::SetSessionVolume {
            endpoint: id(HEADPHONES),
            process: ProcessKey::from("chrome.exe"),
            volume: 0.25,
        });

        let mut applied = applies(&out);
        applied.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            applied,
            vec![
                ("tab1".to_string(), 0.25, false),
                ("tab2".to_string(), 0.25, false)
            ]
        );
        assert_eq!(stored(&m, HEADPHONES, "chrome.exe").unwrap().volume, 0.25);
        assert_eq!(stored(&m, SPEAKERS, "chrome.exe").unwrap().volume, 0.50);
        assert_eq!(
            m.live_session(&SessionInstanceId::from("tab1"))
                .unwrap()
                .volume,
            0.25
        );
        assert_eq!(
            m.live_session(&SessionInstanceId::from("other"))
                .unwrap()
                .volume,
            0.50
        );
    }

    #[test]
    fn ui_set_session_mute_keeps_the_recorded_volume() {
        let mut m = manager();
        m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s1", 0.30));

        let out = m.handle_ui_command(UiCommand::SetSessionMute {
            endpoint: id(HEADPHONES),
            process: ProcessKey::from("spotify.exe"),
            muted: true,
        });

        assert_eq!(applies(&out), vec![("s1".to_string(), 0.30, true)]);
        let entry = stored(&m, HEADPHONES, "spotify.exe").unwrap();
        assert_eq!(entry.volume, 0.30);
        assert!(entry.muted);
    }

    #[test]
    fn ui_change_for_an_endpoint_with_no_live_session_still_records() {
        let mut m = manager();

        let out = m.handle_ui_command(UiCommand::SetSessionVolume {
            endpoint: id(SPEAKERS),
            process: ProcessKey::from("spotify.exe"),
            volume: 0.10,
        });

        assert!(out.is_empty(), "nothing live to apply to");
        assert_eq!(stored(&m, SPEAKERS, "spotify.exe").unwrap().volume, 0.10);
    }

    #[test]
    fn ui_forget_profile_entry_removes_the_record() {
        let mut m = manager();
        m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s1", 0.30));
        m.take_persist_request(Instant::now() + Duration::from_millis(500));

        let out = m.handle_ui_command(UiCommand::ForgetProfileEntry {
            endpoint: id(HEADPHONES),
            process: ProcessKey::from("spotify.exe"),
        });

        assert!(out.is_empty());
        assert!(stored(&m, HEADPHONES, "spotify.exe").is_none());
        assert!(m.is_dirty());
    }

    #[test]
    fn ui_forget_unknown_entry_does_not_dirty_the_store() {
        let mut m = manager();

        m.handle_ui_command(UiCommand::ForgetProfileEntry {
            endpoint: id(HEADPHONES),
            process: ProcessKey::from("nothing.exe"),
        });

        assert!(!m.is_dirty());
    }

    #[test]
    fn overlay_and_quit_commands_are_no_ops_in_this_layer() {
        let mut m = manager();
        let revision = m.revision();

        assert!(m.handle_ui_command(UiCommand::ToggleOverlay).is_empty());
        assert!(m.handle_ui_command(UiCommand::Quit).is_empty());
        assert_eq!(m.revision(), revision);
        assert!(!m.is_dirty());
    }

    #[test]
    fn ui_set_hotkey_updates_settings_and_dirties_the_store() {
        let mut m = manager();
        let new_hotkey = resonance_core::messages::HotkeyConfig {
            ctrl: false,
            alt: true,
            shift: true,
            win: false,
            key: 0x20,
        };

        let out = m.handle_ui_command(UiCommand::SetHotkey(new_hotkey));

        assert!(out.is_empty());
        assert_eq!(m.settings().hotkey, new_hotkey);
        assert!(m.is_dirty());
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

    /// A manager whose store has just been written, so `is_dirty` reports
    /// only what the next command does.
    fn clean(mut m: StateManager) -> StateManager {
        while m.flush_persist_request().is_some() {
            m.on_persist_result(PersistResult::Saved);
        }
        m
    }

    #[test]
    fn ui_device_and_cycle_shortcuts_are_stored_and_cleared() {
        let mut m = clean(manager());

        let out = m.handle_ui_command(UiCommand::SetDeviceHotkey {
            endpoint: id(SPEAKERS),
            hotkey: Some(combo(0x31)),
        });
        assert!(out.is_empty());
        assert!(m.is_dirty());
        assert_eq!(m.settings().device_hotkeys.len(), 1);
        assert_eq!(m.settings().device_hotkeys[0].endpoint_id, id(SPEAKERS));

        let mut m = clean(m);
        m.handle_ui_command(UiCommand::SetCycleHotkey(Some(combo(0x4E))));
        assert_eq!(m.settings().cycle_hotkey, Some(combo(0x4E)));
        assert!(m.is_dirty());

        let mut m = clean(m);
        m.handle_ui_command(UiCommand::SetDeviceHotkey {
            endpoint: id(SPEAKERS),
            hotkey: None,
        });
        m.handle_ui_command(UiCommand::SetCycleHotkey(None));
        assert!(m.settings().device_hotkeys.is_empty());
        assert_eq!(m.settings().cycle_hotkey, None);
        assert!(m.is_dirty());
    }

    /// The reducer refuses a combination another shortcut already uses, even
    /// though the interface is expected never to send one.
    #[test]
    fn ui_conflicting_shortcuts_are_refused() {
        let mut m = manager();
        m.handle_ui_command(UiCommand::SetDeviceHotkey {
            endpoint: id(SPEAKERS),
            hotkey: Some(combo(0x31)),
        });
        let mut m = clean(m);
        let before = m.settings().clone();

        m.handle_ui_command(UiCommand::SetDeviceHotkey {
            endpoint: id(HEADPHONES),
            hotkey: Some(combo(0x31)),
        });
        m.handle_ui_command(UiCommand::SetCycleHotkey(Some(combo(0x31))));
        m.handle_ui_command(UiCommand::SetHotkey(combo(0x31)));
        m.handle_ui_command(UiCommand::SetDeviceHotkey {
            endpoint: id(HEADPHONES),
            hotkey: Some(HotkeyConfig::default()),
        });

        assert_eq!(m.settings(), &before);
        assert!(!m.is_dirty(), "a refused change writes nothing");
    }

    #[test]
    fn ui_setting_a_shortcut_to_what_it_already_is_writes_nothing() {
        let mut m = clean(manager());
        m.handle_ui_command(UiCommand::SetHotkey(HotkeyConfig::default()));
        m.handle_ui_command(UiCommand::SetCycleHotkey(None));
        assert!(!m.is_dirty());
    }

    #[test]
    fn conflicting_shortcuts_in_a_loaded_store_keep_the_first() {
        let mut store = ProfileStore::default();
        store.settings.cycle_hotkey = Some(combo(0x31));
        store.settings.device_hotkeys = vec![
            resonance_core::messages::DeviceHotkey {
                endpoint_id: id(SPEAKERS),
                hotkey: combo(0x31),
            },
            resonance_core::messages::DeviceHotkey {
                endpoint_id: id(HEADPHONES),
                hotkey: combo(0x32),
            },
        ];

        let m = StateManager::from_store(store);

        assert_eq!(m.settings().cycle_hotkey, Some(combo(0x31)));
        assert_eq!(m.settings().device_hotkeys.len(), 1);
        assert_eq!(m.settings().device_hotkeys[0].endpoint_id, id(HEADPHONES));
    }

    #[test]
    fn a_device_bound_to_a_shortcut_is_remembered_once_unplugged() {
        let mut m = manager();
        m.handle_audio_event(endpoint_added(HEADPHONES, "Headphones"));
        m.handle_ui_command(UiCommand::SetDeviceHotkey {
            endpoint: id(HEADPHONES),
            hotkey: Some(combo(0x31)),
        });
        // Bound in a document, never seen by this build.
        m.store
            .settings
            .device_hotkeys
            .push(resonance_core::messages::DeviceHotkey {
                endpoint_id: id("{dock}"),
                hotkey: combo(0x32),
            });
        m.handle_audio_event(AudioEvent::EndpointRemoved(id(HEADPHONES)));

        let snapshot = m.snapshot();
        let known: Vec<(&str, EndpointState)> = snapshot
            .known_endpoints
            .iter()
            .map(|endpoint| (&*endpoint.friendly_name, endpoint.state))
            .collect();
        assert_eq!(
            known,
            [
                ("Headphones", EndpointState::NotPresent),
                ("{dock}", EndpointState::NotPresent),
            ]
        );
    }

    /// A hand-edited document with a bare letter bound would take that letter
    /// from every application; it is dropped on load, and refused when sent.
    #[test]
    fn shortcuts_without_a_modifier_are_dropped_on_load_and_refused() {
        let bare = HotkeyConfig {
            ctrl: false,
            alt: false,
            shift: false,
            win: false,
            key: 0x41,
        };
        let mut store = ProfileStore::default();
        store.settings.cycle_hotkey = Some(bare);
        store.settings.device_hotkeys = vec![resonance_core::messages::DeviceHotkey {
            endpoint_id: id(SPEAKERS),
            hotkey: bare,
        }];

        let mut m = clean(StateManager::from_store(store));
        assert_eq!(m.settings().cycle_hotkey, None);
        assert!(m.settings().device_hotkeys.is_empty());

        m.handle_ui_command(UiCommand::SetDeviceHotkey {
            endpoint: id(SPEAKERS),
            hotkey: Some(bare),
        });
        assert!(m.settings().device_hotkeys.is_empty());
        assert!(!m.is_dirty());
    }

    #[test]
    fn snapshot_lists_remembered_devices_that_are_not_present() {
        let mut m = manager();
        m.handle_audio_event(endpoint_added(HEADPHONES, "Headphones"));
        m.handle_ui_command(UiCommand::SetSessionVolume {
            endpoint: id(SPEAKERS),
            process: ProcessKey::from("spotify.exe"),
            volume: 0.2,
        });
        if let Some(profile) = m.store.endpoints.get_mut(&id(SPEAKERS)) {
            profile.friendly_name = "Speakers".to_owned();
        }

        let snapshot = m.snapshot();
        let known: Vec<(&str, EndpointState)> = snapshot
            .known_endpoints
            .iter()
            .map(|endpoint| (&*endpoint.friendly_name, endpoint.state))
            .collect();
        assert_eq!(
            known,
            [
                ("Headphones", EndpointState::Active),
                ("Speakers", EndpointState::NotPresent),
            ]
        );
        assert_eq!(snapshot.endpoints.len(), 1, "only present devices are tabs");
        assert_eq!(
            snapshot.endpoint_name(&id(SPEAKERS)).as_deref(),
            Some("Speakers")
        );
    }

    #[test]
    fn ui_set_autostart_updates_settings_and_dirties_the_store() {
        let mut m = manager();

        let out = m.handle_ui_command(UiCommand::SetAutostart(true));

        assert!(out.is_empty());
        assert!(m.settings().autostart);
        assert!(m.is_dirty());
    }

    #[test]
    fn ui_set_theme_mode_updates_settings_and_dirties_the_store() {
        use resonance_core::messages::ThemeMode;
        let mut m = manager();
        assert_eq!(m.settings().theme_mode, ThemeMode::System);

        let out = m.handle_ui_command(UiCommand::SetThemeMode(ThemeMode::Dark));

        assert!(out.is_empty());
        assert_eq!(m.settings().theme_mode, ThemeMode::Dark);
        assert!(m.is_dirty());
    }

    #[test]
    fn ui_set_theme_updates_settings_and_dirties_the_store() {
        use resonance_core::messages::ThemeId;
        let mut m = manager();
        assert_eq!(m.settings().theme_id, ThemeId::Violet);

        let out = m.handle_ui_command(UiCommand::SetTheme(ThemeId::Ember));

        assert!(out.is_empty());
        assert_eq!(m.settings().theme_id, ThemeId::Ember);
        assert!(m.is_dirty());
    }

    #[test]
    fn ui_set_accent_overrides_and_clears_and_dirties_the_store() {
        use resonance_core::messages::AccentId;
        let mut m = manager();
        assert_eq!(m.settings().accent_override, None);

        let out = m.handle_ui_command(UiCommand::SetAccent(Some(AccentId::Rose)));
        assert!(out.is_empty());
        assert_eq!(m.settings().accent_override, Some(AccentId::Rose));
        assert!(m.is_dirty());

        let out = m.handle_ui_command(UiCommand::SetAccent(None));
        assert!(out.is_empty());
        assert_eq!(m.settings().accent_override, None);
    }

    #[test]
    fn ui_set_language_updates_settings_and_dirties_the_store() {
        use resonance_core::messages::Language;
        let mut m = manager();
        assert_eq!(m.settings().language, Language::System);

        let out = m.handle_ui_command(UiCommand::SetLanguage(Language::Turkish));
        assert!(out.is_empty());
        assert_eq!(m.settings().language, Language::Turkish);
        assert!(m.is_dirty());
    }

    #[test]
    fn ui_update_check_commands_update_settings_and_dirty_the_store() {
        let mut m = manager();
        assert!(!m.settings().check_for_updates);

        assert!(m
            .handle_ui_command(UiCommand::SetCheckForUpdates(true))
            .is_empty());
        assert!(m.settings().check_for_updates);
        assert!(m.is_dirty());

        assert!(m
            .handle_ui_command(UiCommand::UpdateChecked(1_765_000_000))
            .is_empty());
        assert_eq!(m.settings().last_update_check, Some(1_765_000_000));

        assert!(m
            .handle_ui_command(UiCommand::UpdateFound("0.2.0".to_owned()))
            .is_empty());
        assert_eq!(m.settings().known_update.as_deref(), Some("0.2.0"));

        // Text no tag could be is not kept.
        for text in [String::new(), " ".to_owned(), "9".repeat(65)] {
            m.handle_ui_command(UiCommand::UpdateFound(text));
            assert_eq!(m.settings().known_update.as_deref(), Some("0.2.0"));
        }
    }

    #[test]
    fn ui_set_widget_visible_updates_settings_and_dirties_the_store() {
        let mut m = manager();

        // The stored default is `true`, so hiding it is the change that
        // proves the command is actually applied rather than read back.
        let out = m.handle_ui_command(UiCommand::SetWidgetVisible(false));

        assert!(out.is_empty());
        assert!(!m.settings().widget_visible);
        assert!(m.is_dirty());
    }

    #[test]
    fn ui_set_widget_position_updates_settings_and_dirties_the_store() {
        let mut m = manager();

        let out = m.handle_ui_command(UiCommand::SetWidgetPosition(240.0, 96.0));

        assert!(out.is_empty());
        assert_eq!(m.settings().widget_position, Some((240.0, 96.0)));
        assert!(m.is_dirty());
    }

    /// A microphone plugged in while running reaches the reducer as an
    /// endpoint too; it must never become a tab or a switch target.
    #[test]
    fn recording_devices_are_listed_apart_from_playback_ones() {
        let mut m = manager();
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        m.handle_audio_event(AudioEvent::EndpointAdded {
            id: id("{mic}"),
            friendly_name: Arc::from("Microphone"),
            flow: Some(DataFlow::Capture),
            state: EndpointState::Active,
        });
        m.handle_audio_event(AudioEvent::EndpointStateChanged {
            id: id("{mic2}"),
            state: EndpointState::Active,
            flow: Some(DataFlow::Capture),
        });

        let snapshot = m.snapshot();
        let names = |list: &[EndpointView]| -> Vec<String> {
            list.iter()
                .map(|endpoint| endpoint.friendly_name.to_string())
                .collect()
        };
        assert_eq!(names(&snapshot.endpoints), ["Speakers"]);
        assert_eq!(snapshot.capture_endpoints.len(), 2);
        assert!(snapshot
            .capture_endpoints
            .iter()
            .all(|endpoint| endpoint.can_record()));
        assert_eq!(
            names(&snapshot.known_endpoints),
            ["Speakers"],
            "only playback devices are offered for shortcuts"
        );

        // A recording device that goes away leaves its list.
        m.handle_audio_event(AudioEvent::EndpointRemoved(id("{mic}")));
        assert_eq!(m.snapshot().capture_endpoints.len(), 1);
    }

    /// Windows ties a capture session's level to the microphone's own, so
    /// a microphone level is never saved, restored or locked; one set from
    /// the panel is applied to the sessions asked for, and the output level
    /// of the same application is untouched throughout.
    #[test]
    fn a_microphone_level_is_set_by_hand_and_never_saved() {
        let mut m = manager();
        m.handle_audio_event(endpoint_added(SPEAKERS, "Headset Earphone"));
        m.handle_audio_event(microphone_added(MICROPHONE, "Headset Microphone"));
        m.handle_audio_event(session_created(SPEAKERS, "discord.exe", "out", 0.8));
        let out = m.handle_audio_event(session_created(MICROPHONE, "discord.exe", "in", 0.5));
        assert!(applies(&out).is_empty());
        assert!(
            stored(&m, MICROPHONE, "discord.exe").is_none(),
            "not seeded"
        );

        let out = m.handle_ui_command(UiCommand::SetSessionVolume {
            endpoint: id(MICROPHONE),
            process: ProcessKey::from("discord.exe"),
            volume: 0.25,
        });
        assert_eq!(applies(&out), vec![("in".to_owned(), 0.25, false)]);
        assert!(stored(&m, MICROPHONE, "discord.exe").is_none());
        assert_eq!(
            m.live_session(&SessionInstanceId::from("in"))
                .unwrap()
                .volume,
            0.25
        );
        let out = m.handle_ui_command(UiCommand::SetSessionMute {
            endpoint: id(MICROPHONE),
            process: ProcessKey::from("discord.exe"),
            muted: true,
        });
        assert_eq!(applies(&out), vec![("in".to_owned(), 0.25, true)]);

        // Changes from outside are shown, never recorded or put back.
        assert!(m.handle_audio_event(external("in", 0.7, false)).is_empty());
        m.handle_audio_event(AudioEvent::SessionVolumeRead {
            instance: SessionInstanceId::from("in"),
            volume: 0.6,
            muted: false,
        });
        assert!(stored(&m, MICROPHONE, "discord.exe").is_none());
        assert!(m
            .handle_ui_command(lock(MICROPHONE, "discord.exe", true))
            .is_empty());
        assert!(stored(&m, MICROPHONE, "discord.exe").is_none(), "no lock");
        let out = m.handle_audio_event(session_created(MICROPHONE, "discord.exe", "in2", 1.0));
        assert!(applies(&out).is_empty(), "nothing to restore");

        // The output level is the one saved, and restored.
        m.handle_audio_event(external("out", 0.9, false));
        assert_eq!(stored(&m, SPEAKERS, "discord.exe").unwrap().volume, 0.9);
        let out = m.handle_audio_event(session_created(SPEAKERS, "discord.exe", "out2", 1.0));
        assert_eq!(applies(&out), vec![("out2".to_owned(), 0.9, false)]);
        assert!(m
            .snapshot()
            .saved
            .iter()
            .all(|entry| &*entry.endpoint == SPEAKERS));
        assert!(m
            .store()
            .endpoints
            .get(&id(MICROPHONE))
            .is_none_or(|profile| profile.sessions.is_empty()));
    }

    /// However a remembered device learns it records — a default-input
    /// notification first, the device itself later — its levels and locks
    /// go, so no old lock is put back on the microphone.
    #[test]
    fn a_device_retagged_as_a_microphone_loses_its_levels_and_locks() {
        let mut store = ProfileStore::default();
        let mut misread = profile(&[("obs64.exe", entry_at(0.4, days_ago(1)))]);
        misread
            .sessions
            .get_mut(&ProcessKey::from("obs64.exe"))
            .unwrap()
            .locked = true;
        store.endpoints.insert(id(MICROPHONE), misread);
        let mut m = clean(StateManager::from_store(store));

        m.handle_audio_event(capture_default_changed(Some(MICROPHONE)));
        let stored = &m.store().endpoints[&id(MICROPHONE)];
        assert_eq!(stored.flow, DataFlow::Capture);
        assert!(stored.sessions.is_empty());

        m.handle_audio_event(microphone_added(MICROPHONE, "Microphone"));
        m.handle_audio_event(session_created(MICROPHONE, "obs64.exe", "i1", 0.6));
        let out = m.handle_audio_event(external("i1", 0.9, false));
        assert!(applies(&out).is_empty(), "no lock is put back");
        assert!(stored_is_empty(&m, MICROPHONE));
    }

    fn stored_is_empty(m: &StateManager, endpoint: &str) -> bool {
        m.store()
            .endpoints
            .get(&id(endpoint))
            .is_none_or(|profile| profile.sessions.is_empty())
    }

    /// A restore whose write never echoes cannot hide a later reading: the
    /// mark expires, and forgetting the entry or seeding it afresh drops it.
    #[test]
    fn a_restore_without_an_echo_does_not_hide_later_readings() {
        let mut m = manager();
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        m.handle_audio_event(session_created(SPEAKERS, "spotify.exe", "s1", 0.7));
        m.handle_audio_event(default_changed(Some(SPEAKERS)));
        let read = |volume| AudioEvent::SessionVolumeRead {
            instance: SessionInstanceId::from("s1"),
            volume,
            muted: false,
        };

        // Within the window a reading is the restore's past; after it, real.
        let now = Instant::now();
        m.handle_audio_event_at(read(0.3), now);
        assert_eq!(stored(&m, SPEAKERS, "spotify.exe").unwrap().volume, 0.7);
        m.handle_audio_event_at(read(0.5), now + RESTORE_WINDOW + Duration::from_millis(1));
        assert_eq!(stored(&m, SPEAKERS, "spotify.exe").unwrap().volume, 0.5);

        // Forgetting the entry drops a mark a new restore set.
        m.handle_audio_event(default_changed(Some(HEADPHONES)));
        m.handle_audio_event(default_changed(Some(SPEAKERS)));
        m.handle_ui_command(forget(SPEAKERS, "spotify.exe"));
        m.handle_audio_event(read(0.4));
        assert_eq!(stored(&m, SPEAKERS, "spotify.exe").unwrap().volume, 0.4);
    }

    /// An expired session leaves the live view at once: the core releases
    /// it, so no disconnect follows, and a reopened recorder shows one row.
    #[test]
    fn an_expired_session_leaves_the_live_view() {
        let mut m = manager();
        m.handle_audio_event(microphone_added(MICROPHONE, "Microphone"));
        m.handle_audio_event(session_created(MICROPHONE, "obs64.exe", "i1", 0.5));
        m.handle_audio_event(AudioEvent::SessionStateChanged {
            instance: SessionInstanceId::from("i1"),
            state: SessionState::Expired,
        });
        assert!(m.live_session(&SessionInstanceId::from("i1")).is_none());
        m.handle_audio_event(session_created(MICROPHONE, "obs64.exe", "i2", 0.5));
        assert_eq!(m.snapshot().live_sessions.len(), 1);
    }

    /// A store holding levels on a microphone (written by an earlier build
    /// of this branch, or by hand) loses them on load.
    #[test]
    fn levels_stored_on_a_microphone_are_dropped_on_load() {
        let mut store = ProfileStore::default();
        let mut microphone = profile(&[("obs64.exe", entry_at(0.4, days_ago(1)))]);
        microphone.flow = DataFlow::Capture;
        store.endpoints.insert(id(MICROPHONE), microphone);
        let m = StateManager::from_store(store);
        assert!(m.store().endpoints[&id(MICROPHONE)].sessions.is_empty());
        assert!(m.is_dirty());
    }

    /// A resync reads a session before the restore queued behind it lands.
    /// That reading is the level the restore is undoing, not a change to
    /// save; the next genuine reading is saved as usual.
    #[test]
    fn a_resync_reading_does_not_replace_the_level_being_restored() {
        let mut m = manager();
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        m.handle_audio_event(session_created(SPEAKERS, "spotify.exe", "s1", 0.7));
        m.handle_audio_event(external("s1", 0.7, false));
        // The session drifts while the device is not the default.
        m.handle_audio_event(AudioEvent::SessionVolumeChanged {
            instance: SessionInstanceId::from("s1"),
            volume: 0.3,
            muted: false,
            own_change: true,
        });

        let out = m.handle_audio_event(default_changed(Some(SPEAKERS)));
        assert_eq!(resyncs(&out), vec![SPEAKERS.to_owned()]);
        assert_eq!(applies(&out), vec![("s1".to_owned(), 0.7, false)]);
        m.handle_audio_event(AudioEvent::SessionVolumeRead {
            instance: SessionInstanceId::from("s1"),
            volume: 0.3,
            muted: false,
        });
        assert_eq!(stored(&m, SPEAKERS, "spotify.exe").unwrap().volume, 0.7);
        assert_eq!(
            m.live_session(&SessionInstanceId::from("s1"))
                .unwrap()
                .volume,
            0.3,
            "the live view still shows what the session is"
        );

        // The restore's echo lands; a later reading is a real level again.
        m.handle_audio_event(AudioEvent::SessionVolumeChanged {
            instance: SessionInstanceId::from("s1"),
            volume: 0.7,
            muted: false,
            own_change: true,
        });
        m.handle_audio_event(AudioEvent::SessionVolumeRead {
            instance: SessionInstanceId::from("s1"),
            volume: 0.5,
            muted: false,
        });
        assert_eq!(stored(&m, SPEAKERS, "spotify.exe").unwrap().volume, 0.5);
    }

    /// A session hooked while it is not playing is listed as such, not as
    /// playing or recording.
    #[test]
    fn a_session_hooked_while_idle_is_listed_idle() {
        let mut m = manager();
        m.handle_audio_event(microphone_added(MICROPHONE, "Microphone"));
        let mut event = session_created(MICROPHONE, "obs64.exe", "i1", 0.5);
        if let AudioEvent::SessionCreated { session, .. } = &mut event {
            session.state = SessionState::Inactive;
        }
        m.handle_audio_event(event);
        assert_eq!(
            m.live_session(&SessionInstanceId::from("i1"))
                .unwrap()
                .state,
            SessionState::Inactive
        );
    }

    /// A recording device can be made the default input, with the same
    /// roles as an output; a device of unknown flow cannot.
    #[test]
    fn a_present_recording_device_can_be_made_the_default() {
        let mut m = manager();
        m.handle_audio_event(microphone_added(MICROPHONE, "Microphone"));
        let out = m.handle_ui_command(UiCommand::SwitchEndpoint(id(MICROPHONE)));
        match out.as_slice() {
            [Dispatch {
                command: CoreCommand::SetDefaultEndpoint { id: target, roles },
                ..
            }] => {
                assert_eq!(target, &id(MICROPHONE));
                assert_eq!(*roles, resonance_core::messages::RoleSet::all());
            }
            _ => panic!("expected a single SetDefaultEndpoint"),
        }

        m.handle_audio_event(AudioEvent::EndpointStateChanged {
            id: id(MICROPHONE),
            state: EndpointState::Unplugged,
            flow: Some(DataFlow::Capture),
        });
        assert!(m
            .handle_ui_command(UiCommand::SwitchEndpoint(id(MICROPHONE)))
            .is_empty());
    }

    /// Per-app output is chosen for playback: a microphone session of a
    /// routed application is never sent anywhere, and a recording device
    /// never takes a device shortcut.
    #[test]
    fn recording_sessions_are_never_routed_and_microphones_get_no_shortcut() {
        let mut m = routing_manager();
        m.handle_audio_event(microphone_added(MICROPHONE, "Microphone"));
        m.handle_audio_event(session_with_pid(MICROPHONE, "discord.exe", "in", 300));
        let out = m.handle_ui_command(prefer("discord.exe", Some(HEADPHONES)));
        assert!(routes(&out).is_empty(), "only a microphone session is live");
        let out = m.handle_audio_event(session_with_pid(SPEAKERS, "discord.exe", "out", 300));
        assert_eq!(routes(&out), vec![(300, Some(HEADPHONES.to_owned()))]);
        assert!(m
            .handle_ui_command(prefer("discord.exe", Some(MICROPHONE)))
            .is_empty());
        assert_eq!(
            m.store().apps[&ProcessKey::from("discord.exe")]
                .preferred_endpoint
                .as_deref(),
            Some(HEADPHONES),
            "a microphone is not an output"
        );

        let mut m = clean(m);
        m.handle_ui_command(UiCommand::SetDeviceHotkey {
            endpoint: id(MICROPHONE),
            hotkey: Some(combo(0x31)),
        });
        assert!(m.settings().device_hotkeys.is_empty());
        assert!(!m.is_dirty());
    }

    /// The default input is kept by a cleanup like the default output, and
    /// a remembered microphone is never offered for a shortcut.
    #[test]
    fn the_default_input_is_never_forgotten_by_a_cleanup() {
        let mut m = manager();
        m.handle_audio_event(microphone_added(MICROPHONE, "Microphone"));
        m.handle_audio_event(capture_default_changed(Some(MICROPHONE)));
        m.handle_audio_event(AudioEvent::EndpointRemoved(id(MICROPHONE)));
        m.store
            .endpoints
            .get_mut(&id(MICROPHONE))
            .expect("remembered")
            .last_seen = days_ago(400);

        m.prune(SystemTime::now());
        assert!(m.store().endpoints.contains_key(&id(MICROPHONE)));
        assert!(m.snapshot().known_endpoints.is_empty());

        m.handle_audio_event(capture_default_changed(None));
        m.prune(SystemTime::now());
        assert!(!m.store().endpoints.contains_key(&id(MICROPHONE)));
    }

    /// A state change reported before a removal but delivered after it must
    /// not bring the device back; an addition does.
    #[test]
    fn a_late_state_change_does_not_revive_a_removed_device() {
        let mut m = manager();
        m.handle_audio_event(endpoint_added(HEADPHONES, "Headphones"));
        m.handle_audio_event(AudioEvent::EndpointRemoved(id(HEADPHONES)));
        m.handle_audio_event(AudioEvent::EndpointStateChanged {
            id: id(HEADPHONES),
            state: EndpointState::Active,
            flow: Some(DataFlow::Render),
        });
        assert!(m.snapshot().endpoints.is_empty());

        m.handle_audio_event(endpoint_added(HEADPHONES, "Headphones"));
        m.handle_audio_event(AudioEvent::EndpointStateChanged {
            id: id(HEADPHONES),
            state: EndpointState::Disabled,
            flow: Some(DataFlow::Render),
        });
        let snapshot = m.snapshot();
        assert_eq!(snapshot.endpoints.len(), 1);
        assert_eq!(snapshot.endpoints[0].state, EndpointState::Disabled);
    }

    /// A device whose flow could not be read is listed, but never offered as
    /// a playback device to switch or cycle to.
    #[test]
    fn a_device_of_unknown_flow_is_listed_but_never_playable() {
        let mut m = manager();
        m.handle_audio_event(AudioEvent::EndpointAdded {
            id: id("{odd}"),
            friendly_name: Arc::from("Odd"),
            flow: None,
            state: EndpointState::Active,
        });
        let snapshot = m.snapshot();
        assert_eq!(snapshot.endpoints.len(), 1);
        assert!(!snapshot.is_present(&id("{odd}")));
        assert!(snapshot.cycle_target().is_none());
        // Whatever offers it, a switch to it is refused.
        assert!(m
            .handle_ui_command(UiCommand::SwitchEndpoint(id("{odd}")))
            .is_empty());
    }

    #[test]
    fn every_role_default_is_tracked_but_only_multimedia_restores() {
        let mut m = manager();
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        let out = m.handle_audio_event(AudioEvent::DefaultEndpointChanged {
            flow: DataFlow::Render,
            role: Role::Communications,
            id: Some(id(HEADPHONES)),
        });
        assert!(out.is_empty(), "communications alone restores nothing");
        m.handle_audio_event(default_changed(Some(SPEAKERS)));
        m.handle_audio_event(AudioEvent::DefaultEndpointChanged {
            flow: DataFlow::Capture,
            role: Role::Console,
            id: Some(id("{mic}")),
        });

        let snapshot = m.snapshot();
        assert_eq!(snapshot.role_sequence, 2, "two render roles changed");
        assert_eq!(snapshot.role_defaults.communications, Some(id(HEADPHONES)));
        assert_eq!(snapshot.role_defaults.multimedia, Some(id(SPEAKERS)));
        assert_eq!(snapshot.role_defaults.console, None, "capture is ignored");
        assert_eq!(
            snapshot.switch_roles,
            resonance_core::messages::RoleSet::all()
        );
        assert!(!snapshot.roles_on(&id(SPEAKERS)));
    }

    #[test]
    fn endpoint_lifecycle_updates_the_live_view() {
        let mut m = manager();
        m.handle_audio_event(endpoint_added(HEADPHONES, "Headphones (USB Audio)"));
        m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s1", 0.30));

        // The name the core read from the device is what the live view shows;
        // nothing was ever stored for this endpoint to fall back on.
        assert_eq!(
            &*m.snapshot().endpoints[0].friendly_name,
            "Headphones (USB Audio)"
        );

        m.handle_audio_event(AudioEvent::EndpointStateChanged {
            id: id(HEADPHONES),
            state: EndpointState::Unplugged,
            flow: Some(DataFlow::Render),
        });
        assert_eq!(m.snapshot().endpoints[0].state, EndpointState::Unplugged);

        m.handle_audio_event(AudioEvent::EndpointRemoved(id(HEADPHONES)));
        let snapshot = m.snapshot();
        assert!(snapshot.endpoints.is_empty());
        assert!(snapshot.live_sessions.is_empty());
        // The profile survives the device going away — that is the point.
        assert!(stored(&m, HEADPHONES, "spotify.exe").is_some());
    }

    #[test]
    fn session_state_change_and_disconnect_are_reflected_live() {
        let mut m = manager();
        m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s1", 0.30));

        m.handle_audio_event(AudioEvent::SessionStateChanged {
            instance: SessionInstanceId::from("s1"),
            state: SessionState::Inactive,
        });
        assert_eq!(
            m.live_session(&SessionInstanceId::from("s1"))
                .unwrap()
                .state,
            SessionState::Inactive
        );

        m.handle_audio_event(AudioEvent::SessionDisconnected {
            instance: SessionInstanceId::from("s1"),
            reason: DisconnectReason::SessionLogoff,
        });
        assert_eq!(m.live_session_count(), 0);
    }

    #[test]
    fn snapshot_is_sorted_and_carries_revision_and_default() {
        let mut m = manager();
        m.handle_audio_event(session_created(HEADPHONES, "zed.exe", "s2", 0.30));
        m.handle_audio_event(session_created(HEADPHONES, "arc.exe", "s1", 0.30));
        m.handle_audio_event(default_changed(Some(HEADPHONES)));

        let snapshot = m.snapshot();
        let processes: Vec<&str> = snapshot.live_sessions.iter().map(|s| &*s.process).collect();
        assert_eq!(processes, vec!["arc.exe", "zed.exe"]);
        assert_eq!(snapshot.default_endpoint, Some(id(HEADPHONES)));
        assert_eq!(snapshot.revision, m.revision());
        assert!(snapshot.revision > 0);
    }

    #[test]
    fn snapshot_lists_saved_entries_for_present_endpoints_only() {
        let mut m = manager();
        m.handle_audio_event(endpoint_added(HEADPHONES, "Headphones"));
        m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s1", 0.40));
        m.handle_audio_event(session_created(HEADPHONES, "pid:77", "s2", 0.50));
        // An entry for an endpoint that is not present right now.
        m.handle_ui_command(UiCommand::SetSessionVolume {
            endpoint: id(SPEAKERS),
            process: ProcessKey::from("discord.exe"),
            volume: 0.2,
        });

        let snapshot = m.snapshot();
        let saved: Vec<(&str, &str)> = snapshot
            .saved
            .iter()
            .map(|e| (&*e.endpoint, &*e.process))
            .collect();

        // The seeded entry is listed, the pid placeholder is never saved, and
        // the absent endpoint's entry stays out of the read model.
        assert_eq!(saved, vec![(HEADPHONES, "spotify.exe")]);
        assert!((snapshot.saved[0].volume - 0.40).abs() < 1e-6);
        assert_eq!(snapshot.live_sessions[0].pid, 4242);
    }

    #[test]
    fn a_legacy_pid_entry_loaded_from_disk_is_not_listed_as_saved() {
        let mut store = ProfileStore::default();
        let mut sessions = HashMap::new();
        for process in ["pid:4242", "spotify.exe"] {
            sessions.insert(
                ProcessKey::from(process),
                SessionEntry {
                    volume: 0.5,
                    muted: false,
                    updated_at: SystemTime::now(),
                    locked: false,
                },
            );
        }
        store.endpoints.insert(
            id(HEADPHONES),
            EndpointProfile {
                friendly_name: "Headphones".to_owned(),
                flow: DataFlow::Render,
                last_seen: SystemTime::now(),
                sessions,
            },
        );
        let mut m = StateManager::from_store(store);
        m.handle_audio_event(endpoint_added(HEADPHONES, "Headphones"));

        let saved: Vec<String> = m
            .snapshot()
            .saved
            .iter()
            .map(|e| e.process.to_string())
            .collect();
        assert_eq!(saved, vec!["spotify.exe".to_owned()]);
    }

    #[test]
    fn forgetting_an_entry_publishes_a_new_revision() {
        let mut m = manager();
        m.handle_audio_event(endpoint_added(HEADPHONES, "Headphones"));
        m.handle_audio_event(session_created(HEADPHONES, "spotify.exe", "s1", 0.40));
        let before = m.revision();

        m.handle_ui_command(UiCommand::ForgetProfileEntry {
            endpoint: id(HEADPHONES),
            process: ProcessKey::from("spotify.exe"),
        });

        assert!(m.revision() > before);
        assert!(m.snapshot().saved.is_empty());
    }

    #[test]
    fn switching_availability_is_published_and_defaults_to_off() {
        let mut m = manager();
        assert!(!m.snapshot().switching_available);

        let before = m.revision();
        m.set_switching_available(true);
        assert!(m.snapshot().switching_available);
        assert!(m.revision() > before);

        // Reporting the same value again is not a change.
        let unchanged = m.revision();
        m.set_switching_available(true);
        assert_eq!(m.revision(), unchanged);
    }

    #[test]
    fn core_error_does_not_touch_the_state() {
        use resonance_core::messages::CoreError;
        let mut m = manager();
        let revision = m.revision();

        let out = m.handle_audio_event(AudioEvent::CoreError(CoreError::Other("boom".into())));

        assert!(out.is_empty());
        assert_eq!(m.revision(), revision);
        assert!(!m.is_dirty());
    }

    #[test]
    fn prune_drops_stale_profiles_but_keeps_present_ones() {
        let now = SystemTime::now();
        let ancient = now - Duration::from_secs(200 * SECONDS_PER_DAY);
        let mut store = ProfileStore::default();
        for endpoint in [HEADPHONES, SPEAKERS, "{old}"] {
            store.endpoints.insert(
                id(endpoint),
                EndpointProfile {
                    friendly_name: endpoint.to_string(),
                    flow: DataFlow::Render,
                    last_seen: ancient,
                    sessions: HashMap::new(),
                },
            );
        }
        let mut m = StateManager::from_store(store);
        m.handle_audio_event(endpoint_added(HEADPHONES, HEADPHONES));
        m.handle_audio_event(default_changed(Some(SPEAKERS)));

        let removed = m.prune(now);

        assert_eq!(removed, 0, "no saved entry was removed, only a device");
        assert!(m.store().endpoints.contains_key(&id(HEADPHONES)));
        assert!(m.store().endpoints.contains_key(&id(SPEAKERS)));
        assert!(!m.store().endpoints.contains_key(&id("{old}")));
    }

    #[test]
    fn prune_is_disabled_when_prune_after_days_is_zero() {
        let mut store = ProfileStore::default();
        store.settings.prune_after_days = 0;
        store.endpoints.insert(
            id("{old}"),
            EndpointProfile {
                friendly_name: String::new(),
                flow: DataFlow::Render,
                last_seen: SystemTime::UNIX_EPOCH,
                sessions: HashMap::new(),
            },
        );
        let mut m = StateManager::from_store(store);

        assert_eq!(m.prune(SystemTime::now()), 0);
        assert_eq!(m.store().endpoints.len(), 1);
    }

    #[test]
    fn volumes_are_clamped_into_the_unit_range() {
        let mut m = manager();
        m.handle_audio_event(session_created(HEADPHONES, "loud.exe", "s1", 4.2));
        assert_eq!(stored(&m, HEADPHONES, "loud.exe").unwrap().volume, 1.0);

        m.handle_audio_event(session_created(HEADPHONES, "nan.exe", "s2", f32::NAN));
        assert_eq!(stored(&m, HEADPHONES, "nan.exe").unwrap().volume, 0.0);

        let out = m.handle_ui_command(UiCommand::SetSessionVolume {
            endpoint: id(HEADPHONES),
            process: ProcessKey::from("loud.exe"),
            volume: -3.0,
        });
        assert_eq!(applies(&out), vec![("s1".to_string(), 0.0, false)]);
        assert_eq!(stored(&m, HEADPHONES, "loud.exe").unwrap().volume, 0.0);
    }

    #[test]
    fn switching_records_the_endpoint_as_seen() {
        let mut m = manager();
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers (Realtek Audio)"));

        m.handle_audio_event(default_changed(Some(SPEAKERS)));

        // The profile records the live display name, so an endpoint that is
        // absent on a later launch is still listed under a readable name.
        let profile = m.store().endpoints.get(&id(SPEAKERS)).expect("touched");
        assert_eq!(profile.friendly_name, "Speakers (Realtek Audio)");
        assert!(m.is_dirty());
    }

    #[test]
    fn losing_the_default_endpoint_is_handled() {
        let mut m = manager();
        m.handle_audio_event(default_changed(Some(HEADPHONES)));

        let out = m.handle_audio_event(default_changed(None));

        assert!(out.is_empty());
        assert!(m.default_endpoint().is_none());
        assert_eq!(m.current_switch_generation(), 2);
    }

    // ------------------------------------------------------------ volume lock

    fn external(instance: &str, volume: f32, muted: bool) -> AudioEvent {
        AudioEvent::SessionVolumeChanged {
            instance: SessionInstanceId::from(instance),
            volume,
            muted,
            own_change: false,
        }
    }

    fn lock(endpoint: &str, process: &str, locked: bool) -> UiCommand {
        UiCommand::SetVolumeLock {
            endpoint: id(endpoint),
            process: ProcessKey::from(process),
            locked,
        }
    }

    /// Spotify playing on the speakers at 0.4, its level locked.
    fn locked_spotify() -> StateManager {
        let mut m = manager();
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        m.handle_audio_event(session_created(SPEAKERS, "spotify.exe", "s1", 0.4));
        assert!(m
            .handle_ui_command(lock(SPEAKERS, "spotify.exe", true))
            .is_empty());
        m
    }

    #[test]
    fn a_locked_level_moved_from_outside_is_put_back() {
        let mut m = locked_spotify();
        let now = Instant::now();

        let out = m.handle_audio_event_at(external("s1", 0.9, false), now);
        assert_eq!(applies(&out), vec![("s1".to_owned(), 0.4, false)]);
        // The saved level is untouched; the live view shows what happened.
        let entry = stored(&m, SPEAKERS, "spotify.exe").expect("saved");
        assert!(entry.locked);
        assert_eq!(entry.volume, 0.4);
        assert_eq!(
            m.live_session(&SessionInstanceId::from("s1"))
                .map(|s| s.volume),
            Some(0.9)
        );

        // A mute from outside is put back as well.
        let out = m.handle_audio_event_at(external("s1", 0.4, true), now);
        assert_eq!(applies(&out), vec![("s1".to_owned(), 0.4, false)]);
    }

    #[test]
    fn a_locked_level_is_not_fought_over_rounding_or_our_own_echo() {
        let mut m = locked_spotify();
        let now = Instant::now();
        assert!(m
            .handle_audio_event_at(external("s1", 0.402, false), now)
            .is_empty());
        let echo = AudioEvent::SessionVolumeChanged {
            instance: SessionInstanceId::from("s1"),
            volume: 0.9,
            muted: false,
            own_change: true,
        };
        assert!(m.handle_audio_event_at(echo, now).is_empty());
        assert!(m.take_notices().is_empty());
    }

    /// The panel still sets a locked level: a lock holds the level the user
    /// chose here, it does not freeze it.
    #[test]
    fn the_panel_moves_a_locked_level_and_the_lock_holds_the_new_one() {
        let mut m = locked_spotify();
        m.handle_ui_command(UiCommand::SetSessionVolume {
            endpoint: id(SPEAKERS),
            process: ProcessKey::from("spotify.exe"),
            volume: 0.7,
        });
        let entry = stored(&m, SPEAKERS, "spotify.exe").expect("saved");
        assert_eq!((entry.volume, entry.locked), (0.7, true));

        let out = m.handle_audio_event_at(external("s1", 0.2, false), Instant::now());
        assert_eq!(applies(&out), vec![("s1".to_owned(), 0.7, false)]);
    }

    #[test]
    fn an_unlocked_level_moved_from_outside_is_recorded() {
        let mut m = locked_spotify();
        m.handle_ui_command(lock(SPEAKERS, "spotify.exe", false));
        let out = m.handle_audio_event_at(external("s1", 0.9, false), Instant::now());
        assert!(out.is_empty());
        let entry = stored(&m, SPEAKERS, "spotify.exe").expect("saved");
        assert_eq!((entry.volume, entry.locked), (0.9, false));
    }

    /// An application that fights the lock gets at most the limit of
    /// re-applies per window, then the lock stands aside for the cooldown,
    /// says so once, and holds again after it.
    #[test]
    fn a_fighting_application_cannot_loop_the_lock() {
        use crate::rules::{LOCK_COOLDOWN, LOCK_REAPPLY_LIMIT};
        let mut m = locked_spotify();
        let start = Instant::now();

        let mut reapplied = 0;
        for step in 0..50u32 {
            let now = start + Duration::from_millis(u64::from(step) * 5);
            let volume = if step % 2 == 0 { 0.9 } else { 0.8 };
            reapplied +=
                applies(&m.handle_audio_event_at(external("s1", volume, false), now)).len();
        }
        assert_eq!(reapplied, LOCK_REAPPLY_LIMIT as usize);
        let notices = m.take_notices();
        assert_eq!(
            notices,
            vec![RuleNotice::LockPaused {
                endpoint: id(SPEAKERS),
                process: ProcessKey::from("spotify.exe"),
                instance: SessionInstanceId::from("s1"),
                cooldown: LOCK_COOLDOWN,
            }]
        );
        // The saved level never moved while it was standing aside.
        assert_eq!(
            stored(&m, SPEAKERS, "spotify.exe").map(|e| e.volume),
            Some(0.4)
        );

        let later = start + LOCK_COOLDOWN + Duration::from_secs(1);
        let out = m.handle_audio_event_at(external("s1", 0.9, false), later);
        assert_eq!(applies(&out), vec![("s1".to_owned(), 0.4, false)]);
        assert!(m.take_notices().is_empty());
    }

    /// Each session has its own allowance: one fighting tab does not use up
    /// another's.
    #[test]
    fn the_loop_limit_is_counted_per_session() {
        use crate::rules::LOCK_REAPPLY_LIMIT;
        let mut m = locked_spotify();
        m.handle_audio_event(session_created(SPEAKERS, "spotify.exe", "s2", 0.4));
        let now = Instant::now();
        for _ in 0..=LOCK_REAPPLY_LIMIT {
            m.handle_audio_event_at(external("s1", 0.9, false), now);
        }
        let out = m.handle_audio_event_at(external("s2", 0.9, false), now);
        assert_eq!(applies(&out), vec![("s2".to_owned(), 0.4, false)]);
    }

    #[test]
    fn locking_saves_the_current_level_and_a_pid_key_gets_no_lock() {
        let mut m = manager();
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        m.handle_audio_event(session_created(SPEAKERS, "pid:77", "p1", 0.3));
        m.handle_ui_command(lock(SPEAKERS, "pid:77", true));
        assert!(stored(&m, SPEAKERS, "pid:77").is_none());
        let out = m.handle_audio_event_at(external("p1", 0.9, false), Instant::now());
        assert!(out.is_empty());

        // An application with no saved level yet is saved at the level it
        // has, and locked there.
        let mut m = manager();
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        m.handle_audio_event(session_created(SPEAKERS, "vlc.exe", "v1", 0.6));
        m.handle_ui_command(forget(SPEAKERS, "vlc.exe"));
        assert!(stored(&m, SPEAKERS, "vlc.exe").is_none());
        let before = m.revision();
        m.handle_ui_command(lock(SPEAKERS, "vlc.exe", true));
        let entry = stored(&m, SPEAKERS, "vlc.exe").expect("saved by the lock");
        assert_eq!((entry.volume, entry.locked), (0.6, true));
        assert!(m.revision() > before);
        assert!(m
            .snapshot()
            .saved
            .iter()
            .any(|e| &*e.process == "vlc.exe" && e.locked));

        // Unlocking something that was never saved saves nothing.
        m.handle_ui_command(lock(HEADPHONES, "vlc.exe", false));
        assert!(stored(&m, HEADPHONES, "vlc.exe").is_none());
    }

    fn forget(endpoint: &str, process: &str) -> UiCommand {
        UiCommand::ForgetProfileEntry {
            endpoint: id(endpoint),
            process: ProcessKey::from(process),
        }
    }

    // --------------------------------------------------------------- routing

    fn session_with_pid(endpoint: &str, process: &str, instance: &str, pid: u32) -> AudioEvent {
        AudioEvent::SessionCreated {
            endpoint: id(endpoint),
            session: SessionInfo {
                instance: SessionInstanceId::from(instance),
                process: ProcessKey::from(process),
                pid,
                endpoint: id(endpoint),
                volume: 0.5,
                muted: false,
                state: SessionState::Active,
            },
        }
    }

    fn prefer(process: &str, endpoint: Option<&str>) -> UiCommand {
        UiCommand::SetPreferredEndpoint {
            process: ProcessKey::from(process),
            endpoint: endpoint.map(id),
        }
    }

    /// (pid, Some(endpoint)) for a set, (pid, None) for a clear.
    fn routes(dispatches: &[Dispatch]) -> Vec<(u32, Option<String>)> {
        dispatches
            .iter()
            .filter_map(|d| match &d.command {
                CoreCommand::SetProcessEndpoint { pid, endpoint, .. } => {
                    Some((*pid, Some(endpoint.to_string())))
                }
                CoreCommand::ClearProcessEndpoint { pid, .. } => Some((*pid, None)),
                _ => None,
            })
            .collect()
    }

    /// The core's answer to every route command in `out`, each carrying its
    /// own request id; returns what the reducer sends in reply.
    fn ack(m: &mut StateManager, out: &[Dispatch], applied: bool) -> Vec<Dispatch> {
        let results: Vec<AudioEvent> = out
            .iter()
            .filter_map(|d| match &d.command {
                CoreCommand::SetProcessEndpoint {
                    pid,
                    process,
                    endpoint,
                    request,
                } => Some(AudioEvent::ProcessRouteResult {
                    pid: *pid,
                    process: process.clone(),
                    endpoint: Some(endpoint.clone()),
                    request: *request,
                    applied,
                }),
                CoreCommand::ClearProcessEndpoint {
                    pid,
                    process,
                    request,
                } => Some(AudioEvent::ProcessRouteResult {
                    pid: *pid,
                    process: process.clone(),
                    endpoint: None,
                    request: *request,
                    applied,
                }),
                _ => None,
            })
            .collect();
        assert!(!results.is_empty(), "nothing to acknowledge");
        results
            .into_iter()
            .flat_map(|result| m.handle_audio_event(result))
            .collect()
    }

    /// Speakers and headphones present, routing available.
    fn routing_manager() -> StateManager {
        let mut m = manager();
        m.set_routing_available(true);
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        m.handle_audio_event(endpoint_added(HEADPHONES, "Headphones"));
        m
    }

    #[test]
    fn a_preference_routes_every_live_process_of_the_app_once() {
        let mut m = routing_manager();
        m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s1", 100));
        m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s2", 100));
        m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s3", 101));
        m.handle_audio_event(session_with_pid(SPEAKERS, "discord.exe", "d1", 200));

        let out = m.handle_ui_command(prefer("spotify.exe", Some(HEADPHONES)));
        assert_eq!(
            routes(&out),
            vec![
                (100, Some(HEADPHONES.to_owned())),
                (101, Some(HEADPHONES.to_owned()))
            ]
        );
        assert_eq!(
            m.store().apps[&ProcessKey::from("spotify.exe")]
                .preferred_endpoint
                .as_deref(),
            Some(HEADPHONES)
        );
        let snap = m.snapshot();
        assert!(snap.routing_available);
        assert_eq!(
            snap.route_for("spotify.exe").map(|e| &**e),
            Some(HEADPHONES)
        );
        assert!(m.is_dirty());

        // The same preference again changes nothing and sends nothing.
        assert!(m
            .handle_ui_command(prefer("spotify.exe", Some(HEADPHONES)))
            .is_empty());

        // The stream Windows moves to the headphones is not routed again.
        let out = m.handle_audio_event(session_with_pid(HEADPHONES, "spotify.exe", "s4", 100));
        assert!(routes(&out).is_empty());
    }

    #[test]
    fn a_session_of_a_routed_app_is_routed_when_it_appears() {
        let mut m = routing_manager();
        assert!(m
            .handle_ui_command(prefer("spotify.exe", Some(HEADPHONES)))
            .is_empty());

        let out = m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s1", 100));
        assert_eq!(routes(&out), vec![(100, Some(HEADPHONES.to_owned()))]);

        // Once the process is gone its pid can be reused, and is routed
        // afresh when it shows up again.
        m.handle_audio_event(AudioEvent::SessionDisconnected {
            instance: SessionInstanceId::from("s1"),
            reason: DisconnectReason::SessionLogoff,
        });
        let out = m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s2", 100));
        assert_eq!(routes(&out), vec![(100, Some(HEADPHONES.to_owned()))]);
    }

    #[test]
    fn clearing_a_preference_releases_the_live_processes() {
        let mut m = routing_manager();
        m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s1", 100));
        m.handle_ui_command(prefer("spotify.exe", Some(HEADPHONES)));

        let out = m.handle_ui_command(prefer("spotify.exe", None));
        assert_eq!(routes(&out), vec![(100, None)]);
        assert!(m.snapshot().routes.is_empty());
        // The release is kept until the core says Windows took it.
        assert!(m.store().apps[&ProcessKey::from("spotify.exe")].clear_pending);
        ack(&mut m, &out, true);
        assert!(m.store().apps.is_empty(), "nothing left to remember");
    }

    /// Windows keeps the output for the application, so a preference cleared
    /// while it is not playing is released at its next session.
    #[test]
    fn a_preference_cleared_while_not_playing_is_released_at_the_next_session() {
        let mut m = routing_manager();
        m.handle_ui_command(prefer("spotify.exe", Some(HEADPHONES)));
        assert!(m.handle_ui_command(prefer("spotify.exe", None)).is_empty());
        assert!(m.store().apps[&ProcessKey::from("spotify.exe")].clear_pending);
        assert!(m.snapshot().routes.is_empty());

        let out = m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s1", 100));
        assert_eq!(routes(&out), vec![(100, None)]);
        ack(&mut m, &out, true);
        assert!(m.store().apps.is_empty());
        let out = m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s2", 101));
        assert!(routes(&out).is_empty(), "released once");
    }

    /// The case the review found: a release that did not go through (the
    /// process exited first, or one role failed) used to be forgotten. It now
    /// stays pending, is stored, and is retried at the next session.
    #[test]
    fn a_release_windows_did_not_take_is_kept_and_retried() {
        let mut m = routing_manager();
        m.handle_ui_command(prefer("spotify.exe", Some(HEADPHONES)));
        m.handle_ui_command(prefer("spotify.exe", None));
        let out = m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s1", 100));
        assert_eq!(routes(&out), vec![(100, None)]);
        assert!(ack(&mut m, &out, false).is_empty(), "no retry loop");
        assert!(m.store().apps[&ProcessKey::from("spotify.exe")].clear_pending);

        // Kept across a restart too.
        let store = m.store().clone();
        let mut m = StateManager::from_store(store);
        m.set_routing_available(true);
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        let out = m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s1", 200));
        assert_eq!(routes(&out), vec![(200, None)]);
    }

    /// The case the review found: a route that failed stayed cached as done,
    /// so another session of the same process never retried it.
    #[test]
    fn a_route_windows_did_not_take_is_retried_by_the_next_session() {
        let mut m = routing_manager();
        m.handle_ui_command(prefer("spotify.exe", Some(HEADPHONES)));
        let out = m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s1", 100));
        assert_eq!(routes(&out), vec![(100, Some(HEADPHONES.to_owned()))]);
        // In flight: a second session does not ask again...
        let second = m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s2", 100));
        assert!(routes(&second).is_empty());

        // ...but when the request fails it is routed again at once, rather
        // than waiting for yet another event.
        let retried = ack(&mut m, &out, false);
        assert_eq!(routes(&retried), vec![(100, Some(HEADPHONES.to_owned()))]);

        // Once applied it is not sent again.
        assert!(ack(&mut m, &retried, true).is_empty());
        let out = m.handle_audio_event(session_with_pid(HEADPHONES, "spotify.exe", "s4", 100));
        assert!(routes(&out).is_empty());
    }

    /// The case the second review found: Default, Headphones, Default
    /// queued before any answer. Only the newest request's result counts:
    /// the first clear's success and the headphones' success are ignored,
    /// and the final clear stays pending until its own answer.
    #[test]
    fn only_the_newest_requests_result_counts() {
        let mut m = routing_manager();
        m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s1", 100));
        let set = m.handle_ui_command(prefer("spotify.exe", Some(HEADPHONES)));
        ack(&mut m, &set, true);

        let first = m.handle_ui_command(prefer("spotify.exe", None));
        let middle = m.handle_ui_command(prefer("spotify.exe", Some(HEADPHONES)));
        let last = m.handle_ui_command(prefer("spotify.exe", None));
        assert_eq!(routes(&last), vec![(100, None)]);

        ack(&mut m, &first, true);
        ack(&mut m, &middle, true);
        assert!(
            m.store().apps[&ProcessKey::from("spotify.exe")].clear_pending,
            "an older success does not settle the newest clear"
        );
        assert!(ack(&mut m, &last, false).is_empty());
        assert!(m.store().apps[&ProcessKey::from("spotify.exe")].clear_pending);

        // The next session retries the final intent, and its success settles it.
        let retry = m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s2", 100));
        assert_eq!(routes(&retry), vec![(100, None)]);
        ack(&mut m, &retry, true);
        assert!(m.store().apps.is_empty());
    }

    /// The case the second review found: a clear one process already had
    /// confirmed must not suppress a later clear for a newer intent.
    #[test]
    fn a_confirmed_clear_does_not_suppress_a_later_one() {
        let mut m = routing_manager();
        m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "a", 100));
        let set = m.handle_ui_command(prefer("spotify.exe", Some(HEADPHONES)));
        ack(&mut m, &set, true);
        let clear = m.handle_ui_command(prefer("spotify.exe", None));
        ack(&mut m, &clear, true);
        let idle = |instance: &str, state| AudioEvent::SessionStateChanged {
            instance: SessionInstanceId::from(instance),
            state,
        };
        m.handle_audio_event(idle("a", SessionState::Inactive));

        // A second process pins the headphones, then goes quiet too.
        m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "b", 200));
        let pin = m.handle_ui_command(prefer("spotify.exe", Some(HEADPHONES)));
        assert_eq!(routes(&pin), vec![(200, Some(HEADPHONES.to_owned()))]);
        ack(&mut m, &pin, true);
        m.handle_audio_event(idle("b", SessionState::Inactive));

        // Default while both are silent: nothing to send yet...
        assert!(m.handle_ui_command(prefer("spotify.exe", None)).is_empty());
        // ...and when the first process plays again, it is released.
        let out = m.handle_audio_event(idle("a", SessionState::Active));
        assert_eq!(routes(&out), vec![(100, None)]);
    }

    /// The case the second review found: a `pid:` session gets no restore,
    /// neither when it appears nor on a switch to its device.
    #[test]
    fn a_pid_session_is_never_restored() {
        let mut store = ProfileStore::default();
        for endpoint in [SPEAKERS, HEADPHONES] {
            store.endpoints.insert(
                id(endpoint),
                EndpointProfile {
                    friendly_name: String::new(),
                    flow: DataFlow::Render,
                    last_seen: SystemTime::now(),
                    sessions: HashMap::from([(
                        ProcessKey::from("pid:77"),
                        SessionEntry {
                            volume: 0.1,
                            muted: true,
                            updated_at: SystemTime::now(),
                            locked: false,
                        },
                    )]),
                },
            );
        }
        let mut m = StateManager::from_store(store);
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        m.handle_audio_event(endpoint_added(HEADPHONES, "Headphones"));
        let out = m.handle_audio_event(session_with_pid(HEADPHONES, "pid:77", "p1", 77));
        assert!(applies(&out).is_empty());
        let out = m.handle_audio_event(default_changed(Some(HEADPHONES)));
        assert!(applies(&out).is_empty());
    }

    /// The case the review found: an expired session's pid may already be
    /// another program's. Only playing sessions are routed, and the command
    /// names the program so the core can check the pid again.
    #[test]
    fn only_playing_sessions_are_routed_and_the_command_names_the_program() {
        let mut m = routing_manager();
        m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s1", 100));
        m.handle_audio_event(AudioEvent::SessionStateChanged {
            instance: SessionInstanceId::from("s1"),
            state: SessionState::Expired,
        });
        assert!(m
            .handle_ui_command(prefer("spotify.exe", Some(HEADPHONES)))
            .is_empty());

        // An inactive session waits; it is routed when it plays again.
        let out = m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s2", 101));
        assert!(ack(&mut m, &out, false).is_empty());
        m.handle_audio_event(AudioEvent::SessionStateChanged {
            instance: SessionInstanceId::from("s2"),
            state: SessionState::Inactive,
        });
        let out = m.handle_audio_event(AudioEvent::SessionStateChanged {
            instance: SessionInstanceId::from("s2"),
            state: SessionState::Active,
        });
        assert!(matches!(
            out.first().map(Dispatch::command),
            Some(CoreCommand::SetProcessEndpoint { pid: 101, process, .. })
                if &**process == "spotify.exe"
        ));
    }

    #[test]
    fn a_preferred_device_that_is_not_present_is_waited_for() {
        let mut m = routing_manager();
        m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s1", 100));
        m.handle_ui_command(prefer("spotify.exe", Some(HEADPHONES)));
        let out = m.handle_ui_command(prefer("spotify.exe", None));
        ack(&mut m, &out, true);
        m.handle_audio_event(AudioEvent::EndpointRemoved(id(HEADPHONES)));

        // A device that is not present cannot be chosen...
        assert!(m
            .handle_ui_command(prefer("spotify.exe", Some(HEADPHONES)))
            .is_empty());
        assert!(m.store().apps.is_empty());

        // ...but a stored preference waits for it, and the process is
        // routed when it comes back.
        let mut store = m.store().clone();
        store.apps.insert(
            ProcessKey::from("spotify.exe"),
            crate::AppRules {
                preferred_endpoint: Some(id(HEADPHONES)),
                clear_pending: false,
            },
        );
        let mut m = StateManager::from_store(store);
        m.set_routing_available(true);
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        let out = m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s1", 100));
        assert!(routes(&out).is_empty(), "the headphones are not here");
        let out = m.handle_audio_event(endpoint_added(HEADPHONES, "Headphones"));
        assert_eq!(routes(&out), vec![(100, Some(HEADPHONES.to_owned()))]);
    }

    /// While routing is unavailable nothing is stored, nothing is sent, and
    /// a preference kept from an earlier run is not published as in effect.
    #[test]
    fn without_routing_nothing_is_stored_sent_or_shown() {
        let mut m = manager();
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        m.handle_audio_event(endpoint_added(HEADPHONES, "Headphones"));
        m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s1", 100));
        assert!(m
            .handle_ui_command(prefer("spotify.exe", Some(HEADPHONES)))
            .is_empty());
        assert!(m.store().apps.is_empty());
        assert!(!m.snapshot().routing_available);

        let mut store = ProfileStore::default();
        store.apps.insert(
            ProcessKey::from("spotify.exe"),
            crate::AppRules {
                preferred_endpoint: Some(id(HEADPHONES)),
                clear_pending: false,
            },
        );
        let mut m = StateManager::from_store(store);
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        m.handle_audio_event(endpoint_added(HEADPHONES, "Headphones"));
        let out = m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s1", 100));
        assert!(routes(&out).is_empty());
        assert!(m.snapshot().routes.is_empty());
        assert_eq!(m.store().apps.len(), 1, "kept for a run where it works");
    }

    #[test]
    fn processes_without_a_stable_name_and_system_sounds_get_no_route() {
        let mut m = routing_manager();
        m.handle_audio_event(session_with_pid(SPEAKERS, "pid:300", "p1", 300));
        assert!(m
            .handle_ui_command(prefer("pid:300", Some(HEADPHONES)))
            .is_empty());
        assert!(m.store().apps.is_empty());

        m.handle_ui_command(prefer("audiodg.exe", Some(HEADPHONES)));
        let out = m.handle_audio_event(session_with_pid(SPEAKERS, "audiodg.exe", "z", 0));
        assert!(routes(&out).is_empty(), "pid 0 is never routed");
    }

    /// The case the review found: two sessions of one program at different
    /// levels; locking puts both on the saved level at once.
    #[test]
    fn locking_puts_every_live_session_on_the_saved_level() {
        let mut m = manager();
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        m.handle_audio_event(session_created(SPEAKERS, "chrome.exe", "c1", 0.2));
        m.handle_audio_event(session_created(SPEAKERS, "chrome.exe", "c2", 0.7));
        m.handle_audio_event(external("c2", 0.7, false));
        assert_eq!(
            stored(&m, SPEAKERS, "chrome.exe").map(|e| e.volume),
            Some(0.7)
        );

        let out = m.handle_ui_command(lock(SPEAKERS, "chrome.exe", true));
        assert_eq!(applies(&out), vec![("c1".to_owned(), 0.7, false)]);
        assert!(m
            .handle_ui_command(lock(SPEAKERS, "chrome.exe", false))
            .is_empty());
    }

    /// The case the review found: a `pid:` entry an older build stored as
    /// locked must never be forced onto whatever program has that pid now.
    #[test]
    fn a_stored_pid_entry_never_locks() {
        let mut store = ProfileStore::default();
        store.endpoints.insert(
            id(SPEAKERS),
            EndpointProfile {
                friendly_name: "Speakers".to_owned(),
                flow: DataFlow::Render,
                last_seen: SystemTime::now(),
                sessions: HashMap::from([(
                    ProcessKey::from("pid:77"),
                    SessionEntry {
                        volume: 0.1,
                        muted: false,
                        updated_at: SystemTime::now(),
                        locked: true,
                    },
                )]),
            },
        );
        let mut m = StateManager::from_store(store);
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        m.handle_audio_event(session_with_pid(SPEAKERS, "pid:77", "p1", 77));
        for step in 0..3 {
            let now = Instant::now() + Duration::from_millis(step * 400);
            let out = m.handle_audio_event_at(external("p1", 0.9, false), now);
            assert!(applies(&out).is_empty());
        }
    }

    /// The case the review found: a resync's reading of a drifted locked
    /// session used to queue a second re-apply next to the restore and use
    /// up the allowance.
    #[test]
    fn a_resync_reading_is_neither_put_back_nor_counted() {
        use crate::rules::LOCK_REAPPLY_LIMIT;
        let mut m = locked_spotify();
        let now = Instant::now();
        for _ in 0..10 {
            let out = m.handle_audio_event_at(
                AudioEvent::SessionVolumeRead {
                    instance: SessionInstanceId::from("s1"),
                    volume: 0.9,
                    muted: false,
                },
                now,
            );
            assert!(out.is_empty());
        }
        assert_eq!(
            stored(&m, SPEAKERS, "spotify.exe").map(|e| e.volume),
            Some(0.4)
        );
        let mut reapplied = 0;
        for _ in 0..LOCK_REAPPLY_LIMIT {
            reapplied += applies(&m.handle_audio_event_at(external("s1", 0.9, false), now)).len();
        }
        assert_eq!(
            reapplied, LOCK_REAPPLY_LIMIT as usize,
            "the allowance is whole"
        );

        // An unlocked entry still records what a resync reads.
        m.handle_ui_command(lock(SPEAKERS, "spotify.exe", false));
        m.handle_audio_event(AudioEvent::SessionVolumeRead {
            instance: SessionInstanceId::from("s1"),
            volume: 0.6,
            muted: false,
        });
        assert_eq!(
            stored(&m, SPEAKERS, "spotify.exe").map(|e| e.volume),
            Some(0.6)
        );
    }

    // ------------------------------------------------- import, export, prune

    fn entry_at(volume: f32, updated_at: SystemTime) -> SessionEntry {
        SessionEntry {
            volume,
            muted: false,
            updated_at,
            locked: false,
        }
    }

    fn profile(entries: &[(&str, SessionEntry)]) -> EndpointProfile {
        EndpointProfile {
            friendly_name: "Speakers".into(),
            flow: DataFlow::Render,
            last_seen: SystemTime::now(),
            sessions: entries
                .iter()
                .map(|(process, entry)| (ProcessKey::from(*process), *entry))
                .collect(),
        }
    }

    /// Speakers present and default, Spotify playing at 0.5 and saved at
    /// 0.4, Discord saved at 0.7; a dark theme and autostart on.
    fn transfer_manager() -> StateManager {
        let now = SystemTime::now();
        let mut store = ProfileStore::default();
        store.endpoints.insert(
            id(SPEAKERS),
            profile(&[
                ("spotify.exe", entry_at(0.4, now)),
                ("discord.exe", entry_at(0.7, now)),
            ]),
        );
        store.settings.autostart = true;
        store.settings.theme_mode = resonance_core::messages::ThemeMode::Dark;
        let mut m = StateManager::from_store(store);
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        m.handle_audio_event(default_changed(Some(SPEAKERS)));
        m.handle_audio_event(session_created(SPEAKERS, "spotify.exe", "s1", 0.4));
        m.handle_audio_event(AudioEvent::SessionVolumeChanged {
            instance: SessionInstanceId::from("s1"),
            volume: 0.4,
            muted: false,
            own_change: true,
        });
        clean(m)
    }

    /// A document with Spotify at 0.9 and Firefox at 0.2 on the speakers,
    /// and settings that turn autostart off and pick the Forest preset.
    fn transfer_document(with_settings: bool) -> String {
        let mut store = ProfileStore::default();
        let then = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        store.endpoints.insert(
            id(SPEAKERS),
            profile(&[
                ("spotify.exe", entry_at(0.9, then)),
                ("firefox.exe", entry_at(0.2, then)),
            ]),
        );
        store.settings.autostart = false;
        store.settings.theme_id = resonance_core::messages::ThemeId::Forest;
        store.settings.language = resonance_core::messages::Language::German;
        profile_transfer::export_document(&store, with_settings, 1)
    }

    fn import(
        m: &mut StateManager,
        document: &str,
        mode: ImportMode,
        import_settings: bool,
    ) -> (Result<ImportOutcome, ImportProblem>, Vec<Dispatch>) {
        let (reply, answer) = crossbeam_channel::unbounded();
        let out = m.handle_ui_command(UiCommand::ImportProfiles {
            document: Arc::from(document),
            mode,
            import_settings,
            reply,
        });
        // A refused document is answered at once; an import once its write
        // is confirmed.
        if let Ok(answer) = answer.try_recv() {
            return (answer, out);
        }
        // An import waiting for earlier changes to be written runs on that
        // write's result, and its commands come from there.
        let mut out = out;
        while let Some(_request) = m.take_persist_request(Instant::now()) {
            out.extend(m.on_persist_result(PersistResult::Saved));
        }
        (answer.try_recv().expect("the reducer answers"), out)
    }

    /// A pre-fix backup holding a level for a microphone this machine only
    /// knows live: the import neither applies it to the microphone (which
    /// would move every app on it) nor stores the microphone as an output.
    /// A device whose flow is not known yet gets no live level either.
    #[test]
    fn an_import_never_touches_a_live_microphone() {
        let mut m = transfer_manager();
        m.handle_audio_event(microphone_added(MICROPHONE, "Microphone"));
        m.handle_audio_event(session_created(MICROPHONE, "obs64.exe", "mic1", 0.8));
        m.handle_audio_event(AudioEvent::EndpointAdded {
            id: id("{unknown}"),
            friendly_name: Arc::from("Unknown"),
            flow: None,
            state: EndpointState::Active,
        });
        m.handle_audio_event(session_created("{unknown}", "obs64.exe", "u1", 0.8));
        let m_before = m.store().endpoints.get(&id(MICROPHONE)).cloned();
        let document = format!(
            r#"{{ "endpoints": {{
                "{MICROPHONE}": {{ "sessions": {{ "obs64.exe": {{ "volume": 0.1 }} }} }},
                "{{unknown}}": {{ "sessions": {{ "obs64.exe": {{ "volume": 0.1 }} }} }},
                "{SPEAKERS}": {{ "sessions": {{ "spotify.exe": {{ "volume": 0.9 }} }} }}
            }} }}"#
        );
        let (outcome, out) = import(&mut m, &document, ImportMode::Merge, false);
        assert!(outcome.is_ok());
        assert_eq!(applies(&out), vec![("s1".to_owned(), 0.9, false)]);
        assert_eq!(
            m.store().endpoints.get(&id(MICROPHONE)).cloned(),
            m_before,
            "the microphone is neither given a level nor retagged"
        );
        assert_ne!(
            stored(&m, "{unknown}", "obs64.exe").map(|entry| entry.volume),
            Some(0.1),
            "a device of unknown flow takes no level from the file"
        );
    }

    /// A file whose only level belongs to a microphone here brings nothing;
    /// a Replace with it is refused instead of erasing every saved output.
    #[test]
    fn a_replace_that_would_bring_only_a_microphone_level_is_refused() {
        let mut m = transfer_manager();
        m.handle_audio_event(microphone_added(MICROPHONE, "Microphone"));
        let before = m.store().clone();
        let document = format!(
            r#"{{ "endpoints": {{ "{MICROPHONE}": {{ "sessions": {{ "obs64.exe": {{ "volume": 0.1 }} }} }} }} }}"#
        );
        assert_eq!(m.preview_import(&document), Err(ImportProblem::Empty));
        let (outcome, out) = import(&mut m, &document, ImportMode::Replace, false);
        assert_eq!(outcome, Err(ImportProblem::Empty));
        assert!(out.is_empty());
        assert_eq!(m.store(), &before, "nothing erased");
    }

    #[test]
    fn export_through_the_reducer_carries_the_store() {
        let mut m = transfer_manager();
        let (reply, answer) = crossbeam_channel::unbounded();
        m.handle_ui_command(UiCommand::ExportProfiles {
            include_settings: false,
            reply,
        });
        let document = answer.try_recv().expect("the reducer answers");
        let document = document.expect("the store fits a document");
        let parsed = profile_transfer::parse_import(&document).unwrap();
        assert_eq!(parsed.endpoints, m.store().endpoints);
        assert!(!document.contains("\"settings\""));
        assert!(!m.is_dirty(), "exporting changes nothing");
    }

    #[test]
    fn a_preview_counts_against_the_store_and_changes_nothing() {
        let mut m = transfer_manager();
        let revision = m.revision();
        let (reply, answer) = crossbeam_channel::unbounded();
        m.handle_ui_command(UiCommand::PreviewImport {
            document: Arc::from(transfer_document(true)),
            reply,
        });
        assert_eq!(
            answer.try_recv().unwrap(),
            Ok(ImportSummary {
                endpoints: 1,
                entries: 2,
                new_entries: 1,
                replaced_entries: 1,
                has_settings: true,
                changed_routes: 0,
                replace_routes: 0,
            })
        );
        assert_eq!(m.revision(), revision);
        assert!(!m.is_dirty());
    }

    #[test]
    fn a_merge_import_keeps_other_entries_applies_levels_and_is_written_at_once() {
        let mut m = transfer_manager();
        let (outcome, out) = import(&mut m, &transfer_document(true), ImportMode::Merge, false);

        let outcome = outcome.unwrap();
        assert_eq!(outcome.summary.new_entries, 1);
        assert_eq!(outcome.summary.replaced_entries, 1);
        assert_eq!(outcome.settings, None, "settings were not asked for");
        assert_eq!(stored(&m, SPEAKERS, "spotify.exe").unwrap().volume, 0.9);
        assert_eq!(stored(&m, SPEAKERS, "firefox.exe").unwrap().volume, 0.2);
        assert_eq!(stored(&m, SPEAKERS, "discord.exe").unwrap().volume, 0.7);
        assert!(m.settings().autostart, "settings untouched");
        assert_eq!(
            applies(&out),
            vec![("s1".to_owned(), 0.9, false)],
            "the playing application takes its imported level"
        );
        // Imported entries count as seen now, not when they were exported.
        let seen = stored(&m, SPEAKERS, "firefox.exe").unwrap().updated_at;
        assert!(SystemTime::now().duration_since(seen).unwrap() < Duration::from_secs(60));
        assert!(!m.is_dirty(), "the import was written at once");
        let snapshot = m.snapshot();
        assert_eq!(snapshot.stored_entries.len(), 3);
        assert_eq!(snapshot.stored_devices, 1);
    }

    #[test]
    fn a_replace_import_keeps_only_the_file() {
        let mut m = transfer_manager();
        let (outcome, _) = import(&mut m, &transfer_document(false), ImportMode::Replace, true);

        assert!(outcome.unwrap().settings.is_none(), "the file had none");
        assert!(stored(&m, SPEAKERS, "discord.exe").is_none());
        assert_eq!(stored(&m, SPEAKERS, "spotify.exe").unwrap().volume, 0.9);
        assert_eq!(m.store().endpoints[&id(SPEAKERS)].sessions.len(), 2);
        assert!(m.settings().autostart, "nothing to import settings from");
    }

    #[test]
    fn imported_settings_replace_the_current_ones_and_are_reported() {
        let mut m = transfer_manager();
        let (outcome, _) = import(&mut m, &transfer_document(true), ImportMode::Merge, true);

        let settings = outcome.unwrap().settings.expect("settings were imported");
        assert!(!settings.autostart);
        assert_eq!(settings.theme_id, resonance_core::messages::ThemeId::Forest);
        assert_eq!(
            settings.language,
            resonance_core::messages::Language::German
        );
        assert!(!m.settings().autostart);
        assert_eq!(
            m.settings().language,
            resonance_core::messages::Language::German
        );
        assert_eq!(
            m.settings().theme_mode,
            resonance_core::messages::ThemeMode::System,
            "the whole settings object is the file's"
        );
    }

    #[test]
    fn imported_shortcuts_that_collide_keep_the_first() {
        let mut m = manager();
        let document = r#"{ "settings": {
                "hotkey": { "ctrl": true, "alt": false, "shift": true, "win": false, "key": 65 },
                "cycle_hotkey": { "ctrl": true, "alt": false, "shift": true, "win": false, "key": 65 }
            } }"#;
        let (outcome, _) = import(&mut m, document, ImportMode::Merge, true);
        let settings = outcome.unwrap().settings.unwrap();
        assert_eq!(settings.hotkey, combo(65));
        assert_eq!(settings.cycle_hotkey, None);
        assert_eq!(m.settings().cycle_hotkey, None);
    }

    #[test]
    fn an_unreadable_import_is_refused_and_changes_nothing() {
        let mut m = transfer_manager();
        let before = m.store().clone();
        for (document, expected) in [
            ("{", ImportProblem::NotJson),
            ("[]", ImportProblem::WrongFormat),
            (
                r#"{"format":"resonance-profiles","version":9,"store":{}}"#,
                ImportProblem::UnsupportedVersion(9),
            ),
            (r#"{"endpoints":{}}"#, ImportProblem::Empty),
        ] {
            let (outcome, out) = import(&mut m, document, ImportMode::Replace, true);
            assert_eq!(outcome, Err(expected));
            assert!(out.is_empty());
        }
        assert_eq!(m.store(), &before);
        assert!(!m.is_dirty());
    }

    #[test]
    fn an_imported_preference_routes_the_playing_application() {
        let mut m = routing_manager();
        m.handle_audio_event(session_with_pid(SPEAKERS, "spotify.exe", "s1", 77));
        let document = format!(
            r#"{{ "apps": {{ "spotify.exe": {{ "preferred_endpoint": "{HEADPHONES}" }} }} }}"#
        );
        let (outcome, out) = import(&mut m, &document, ImportMode::Merge, false);
        assert!(outcome.is_ok());
        assert_eq!(routes(&out), vec![(77, Some(HEADPHONES.to_owned()))]);
    }

    fn aged_manager(days_old: &[(&str, u64)]) -> StateManager {
        let now = SystemTime::now();
        let mut store = ProfileStore::default();
        let entries: Vec<(&str, SessionEntry)> = days_old
            .iter()
            .map(|(process, days)| {
                let at = now - Duration::from_secs(days * SECONDS_PER_DAY);
                (*process, entry_at(0.5, at))
            })
            .collect();
        store.endpoints.insert(id(SPEAKERS), profile(&entries));
        let mut gone = profile(&[(
            "old.exe",
            entry_at(0.5, now - Duration::from_secs(400 * SECONDS_PER_DAY)),
        )]);
        gone.last_seen = now - Duration::from_secs(400 * SECONDS_PER_DAY);
        store.endpoints.insert(id("{gone}"), gone);
        clean(StateManager::from_store(store))
    }

    #[test]
    fn a_new_cleanup_age_prunes_at_once_and_is_written_at_once() {
        let mut m = aged_manager(&[("fresh.exe", 3), ("month.exe", 40), ("year.exe", 200)]);

        m.handle_ui_command(UiCommand::SetPruneAfterDays(30));

        assert_eq!(m.settings().prune_after_days, 30);
        assert!(stored(&m, SPEAKERS, "fresh.exe").is_some());
        assert!(stored(&m, SPEAKERS, "month.exe").is_none());
        assert!(stored(&m, SPEAKERS, "year.exe").is_none());
        assert!(
            !m.store().endpoints.contains_key(&id("{gone}")),
            "a device left with nothing, not seen for as long, is forgotten"
        );
        assert!(m.take_persist_request(Instant::now()).is_some());
        assert_eq!(m.snapshot().prune_after_days, 30);
        assert_eq!(m.snapshot().stored_entries.len(), 1);
    }

    #[test]
    fn startup_prune_uses_the_stored_age() {
        let mut m = aged_manager(&[("fresh.exe", 3), ("year.exe", 200)]);
        assert_eq!(m.settings().prune_after_days, 90);
        assert_eq!(m.prune(SystemTime::now()), 2, "year.exe and old.exe");
        assert!(stored(&m, SPEAKERS, "fresh.exe").is_some());
        assert_eq!(m.prune(SystemTime::now()), 0, "nothing left to remove");
    }

    #[test]
    fn a_cleanup_age_out_of_bounds_is_brought_into_them_and_zero_turns_it_off() {
        let mut m = aged_manager(&[("week.exe", 8), ("days.exe", 2)]);
        m.handle_ui_command(UiCommand::SetPruneAfterDays(3));
        assert_eq!(m.settings().prune_after_days, 7);
        assert!(stored(&m, SPEAKERS, "week.exe").is_none());
        assert!(stored(&m, SPEAKERS, "days.exe").is_some());

        m.handle_ui_command(UiCommand::SetPruneAfterDays(5000));
        assert_eq!(m.settings().prune_after_days, 365);

        let mut m = aged_manager(&[("year.exe", 500)]);
        m.handle_ui_command(UiCommand::SetPruneAfterDays(0));
        assert_eq!(m.settings().prune_after_days, 0);
        assert!(stored(&m, SPEAKERS, "year.exe").is_some(), "cleanup is off");
    }

    #[test]
    fn seeing_an_application_again_refreshes_its_time() {
        let mut m = aged_manager(&[("spotify.exe", 60)]);
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        m.handle_audio_event(session_created(SPEAKERS, "spotify.exe", "s1", 0.3));
        let seen = stored(&m, SPEAKERS, "spotify.exe").unwrap();
        assert!(SystemTime::now().duration_since(seen.updated_at).unwrap() < SEEN_REFRESH);
        assert_eq!(seen.volume, 0.5, "the level is restored, not recorded");

        m.handle_ui_command(UiCommand::SetPruneAfterDays(30));
        assert!(stored(&m, SPEAKERS, "spotify.exe").is_some());
    }

    #[test]
    fn saved_rows_carry_when_they_were_last_seen() {
        let m = transfer_manager();
        let snapshot = m.snapshot();
        assert!(snapshot.saved.iter().all(|entry| entry.seen_at.is_some()));

        let store = profile_transfer::parse_import(
            r#"{"endpoints":{"{speakers}":{"sessions":{"old.exe":{"volume":0.4}}}}}"#,
        )
        .unwrap();
        let store = ProfileStore {
            schema_version: SCHEMA_VERSION,
            ..store
        };
        let mut m = StateManager::from_store(store);
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        assert_eq!(m.snapshot().saved[0].seen_at, None, "unknown time");
    }

    // ------------------------------------------------ review regressions

    fn days_ago(days: u64) -> SystemTime {
        SystemTime::now() - Duration::from_secs(days * SECONDS_PER_DAY)
    }

    /// A store written before entry times meant "last seen" only knows when
    /// each level was set. Its first load counts every entry as seen and
    /// prunes nothing, so a level set long ago but used daily survives.
    #[test]
    fn a_store_from_before_last_seen_is_brought_forward_and_not_pruned() {
        let mut store = ProfileStore {
            schema_version: 1,
            ..ProfileStore::default()
        };
        store.settings.prune_after_days = 7;
        store.endpoints.insert(
            id(SPEAKERS),
            profile(&[("daily.exe", entry_at(0.3, days_ago(200)))]),
        );
        let mut m = StateManager::from_store(store);

        assert_eq!(m.store().schema_version, SCHEMA_VERSION);
        assert!(m.is_dirty(), "the upgrade is written");
        let seen = stored(&m, SPEAKERS, "daily.exe").unwrap().updated_at;
        assert!(SystemTime::now().duration_since(seen).unwrap() < Duration::from_secs(60));
        let later = SystemTime::now() + Duration::from_secs(30 * SECONDS_PER_DAY);
        assert_eq!(
            m.prune_at_startup(later),
            0,
            "the startup cleanup is skipped in the upgrading run"
        );
        assert!(stored(&m, SPEAKERS, "daily.exe").is_some());

        // A store of the current version is taken as it is.
        let current = aged_manager(&[("old.exe", 200)]);
        assert!(!current.is_dirty());
    }

    /// A store written before recording devices were supported is brought
    /// forward as playback devices only, and written back; its entry times
    /// already meant "last seen", so its startup cleanup still runs.
    #[test]
    fn a_store_from_before_recording_devices_is_brought_forward() {
        let mut store = ProfileStore {
            schema_version: 2,
            ..ProfileStore::default()
        };
        store.settings.prune_after_days = 7;
        store.endpoints.insert(
            id(SPEAKERS),
            profile(&[
                ("old.exe", entry_at(0.3, days_ago(200))),
                ("fresh.exe", entry_at(0.6, days_ago(1))),
            ]),
        );
        // A hand-edited schema 2 file cannot claim a recording device: every
        // device that version knew was a playback one.
        let mut claimed = profile(&[("obs64.exe", entry_at(0.5, days_ago(1)))]);
        claimed.flow = DataFlow::Capture;
        store.endpoints.insert(id(HEADPHONES), claimed);

        let mut m = StateManager::from_store(store);
        assert_eq!(m.store().schema_version, SCHEMA_VERSION);
        assert!(m.is_dirty(), "the upgrade is written");
        assert!(m
            .store()
            .endpoints
            .values()
            .all(|profile| profile.flow == DataFlow::Render));
        let fresh = stored(&m, SPEAKERS, "fresh.exe").unwrap().updated_at;
        assert!(
            SystemTime::now().duration_since(fresh).unwrap() > Duration::from_secs(3_600),
            "entry times are kept: they already meant last seen"
        );
        assert_eq!(m.prune_at_startup(SystemTime::now()), 1, "old.exe goes");
        assert!(stored(&m, SPEAKERS, "fresh.exe").is_some());
    }

    #[test]
    fn locked_entries_and_apps_with_rules_are_never_pruned() {
        let mut m = aged_manager(&[("locked.exe", 300), ("routed.exe", 300), ("plain.exe", 300)]);
        m.store
            .endpoints
            .get_mut(&id(SPEAKERS))
            .unwrap()
            .sessions
            .get_mut("locked.exe")
            .unwrap()
            .locked = true;
        m.store.apps.insert(
            ProcessKey::from("routed.exe"),
            crate::store::AppRules {
                preferred_endpoint: Some(id(HEADPHONES)),
                clear_pending: false,
            },
        );
        let counted = m
            .snapshot()
            .stored_entries
            .iter()
            .filter(|t| **t > 0)
            .count();
        assert_eq!(counted, 2, "plain.exe and the gone device's entry");

        m.handle_ui_command(UiCommand::SetPruneAfterDays(7));

        assert!(stored(&m, SPEAKERS, "locked.exe").is_some());
        assert!(stored(&m, SPEAKERS, "routed.exe").is_some());
        assert!(stored(&m, SPEAKERS, "plain.exe").is_none());
    }

    #[test]
    fn a_playing_application_is_never_pruned() {
        let mut m = aged_manager(&[("player.exe", 1)]);
        m.handle_audio_event(endpoint_added(SPEAKERS, "Speakers"));
        m.handle_audio_event(session_created(SPEAKERS, "player.exe", "s1", 0.5));
        // Left running unchanged for a long time.
        m.store
            .endpoints
            .get_mut(&id(SPEAKERS))
            .unwrap()
            .sessions
            .get_mut("player.exe")
            .unwrap()
            .updated_at = days_ago(30);

        m.handle_ui_command(UiCommand::SetPruneAfterDays(7));
        assert!(stored(&m, SPEAKERS, "player.exe").is_some());

        m.handle_audio_event(AudioEvent::SessionDisconnected {
            instance: SessionInstanceId::from("s1"),
            reason: DisconnectReason::SessionLogoff,
        });
        m.handle_ui_command(UiCommand::SetPruneAfterDays(7));
        assert!(
            stored(&m, SPEAKERS, "player.exe").is_none(),
            "once it stops"
        );
    }

    fn send_import(m: &mut StateManager, document: &str, mode: ImportMode) -> Receiver {
        let (reply, answer) = crossbeam_channel::unbounded();
        m.handle_ui_command(UiCommand::ImportProfiles {
            document: Arc::from(document),
            mode,
            import_settings: false,
            reply,
        });
        answer
    }

    type Receiver = crossbeam_channel::Receiver<Result<ImportOutcome, ImportProblem>>;

    #[test]
    fn an_import_is_answered_only_once_its_write_is_confirmed() {
        let mut m = transfer_manager();
        let answer = send_import(&mut m, &transfer_document(false), ImportMode::Merge);
        assert!(answer.try_recv().is_err(), "not before the write");

        let request = m.take_persist_request(Instant::now());
        assert!(request.is_some(), "an import skips the debounce");
        assert!(answer.try_recv().is_err(), "not while it is written");
        assert_eq!(m.persist_in_flight(), 1);

        m.on_persist_result(PersistResult::Saved);
        assert!(answer.try_recv().unwrap().is_ok());
        assert_eq!(m.persist_in_flight(), 0);
    }

    #[test]
    fn an_import_that_cannot_be_written_says_so() {
        let mut m = transfer_manager();
        let answer = send_import(&mut m, &transfer_document(false), ImportMode::Merge);
        m.take_persist_request(Instant::now()).unwrap();
        m.on_persist_result(PersistResult::Failed(RepoError::Io("read-only".into())));

        assert_eq!(answer.try_recv().unwrap(), Err(ImportProblem::NotSaved));
        assert!(m.is_dirty(), "the write is retried");
    }

    /// A change still waiting for the debounce is written before a Replace,
    /// so the backup the import's write rotates holds it.
    #[test]
    fn pending_edits_are_written_before_an_import() {
        let mut m = transfer_manager();
        m.handle_ui_command(lock(SPEAKERS, "discord.exe", true));
        assert!(m.is_dirty());
        let answer = send_import(&mut m, &transfer_document(false), ImportMode::Replace);

        let first = m.take_persist_request(Instant::now()).unwrap();
        assert!(first.0.endpoints[&id(SPEAKERS)].sessions["discord.exe"].locked);
        assert!(
            m.take_persist_request(Instant::now()).is_none(),
            "the import waits for that write"
        );
        assert!(stored(&m, SPEAKERS, "discord.exe").is_some());

        let _ = m.on_persist_result(PersistResult::Saved);
        assert!(
            answer.try_recv().is_err(),
            "the first write is not the import's"
        );
        assert!(stored(&m, SPEAKERS, "discord.exe").is_none(), "now applied");
        let second = m.take_persist_request(Instant::now()).unwrap();
        assert!(!second.0.endpoints[&id(SPEAKERS)]
            .sessions
            .contains_key("discord.exe"));
        let _ = m.on_persist_result(PersistResult::Saved);
        assert!(answer.try_recv().unwrap().is_ok());
    }

    /// If the changes made before a Replace cannot be written, the Replace is
    /// refused: otherwise neither the store nor its backup would hold them.
    #[test]
    fn a_replace_is_refused_when_the_edits_before_it_cannot_be_written() {
        let mut m = transfer_manager();
        m.handle_ui_command(lock(SPEAKERS, "discord.exe", true));
        let answer = send_import(&mut m, &transfer_document(false), ImportMode::Replace);

        m.take_persist_request(Instant::now()).unwrap();
        let out = m.on_persist_result(PersistResult::Failed(RepoError::Io("full".into())));

        assert!(out.is_empty());
        assert_eq!(answer.try_recv().unwrap(), Err(ImportProblem::NotSaved));
        assert!(
            stored(&m, SPEAKERS, "discord.exe").unwrap().locked,
            "nothing replaced"
        );
        assert!(m.is_dirty(), "the edits are retried");
    }

    /// The upgrade only holds back the startup cleanup; one the user
    /// confirms later in the same run goes ahead.
    #[test]
    fn a_confirmed_cleanup_runs_in_the_upgrading_run() {
        let mut store = ProfileStore {
            schema_version: 1,
            ..ProfileStore::default()
        };
        store.endpoints.insert(
            id(SPEAKERS),
            profile(&[("old.exe", entry_at(0.3, days_ago(200)))]),
        );
        let mut m = StateManager::from_store(store);
        // Left running for weeks after the upgrade.
        m.store
            .endpoints
            .get_mut(&id(SPEAKERS))
            .unwrap()
            .sessions
            .get_mut("old.exe")
            .unwrap()
            .updated_at = days_ago(30);

        assert_eq!(m.prune_at_startup(SystemTime::now()), 0);
        m.handle_ui_command(UiCommand::SetPruneAfterDays(7));
        assert!(stored(&m, SPEAKERS, "old.exe").is_none());
    }

    #[test]
    fn a_replace_preview_counts_the_outputs_it_releases() {
        let mut m = routing_manager();
        let rules = |endpoint: Option<&str>| crate::store::AppRules {
            preferred_endpoint: endpoint.map(id),
            clear_pending: false,
        };
        m.store
            .apps
            .insert(ProcessKey::from("a.exe"), rules(Some(SPEAKERS)));
        m.store
            .apps
            .insert(ProcessKey::from("b.exe"), rules(Some(SPEAKERS)));
        let document = format!(
            r#"{{ "apps": {{
                "a.exe": {{ "preferred_endpoint": "{HEADPHONES}" }},
                "c.exe": {{ "clear_pending": true }}
            }} }}"#
        );
        let (reply, answer) = crossbeam_channel::unbounded();
        m.handle_ui_command(UiCommand::PreviewImport {
            document: Arc::from(document),
            reply,
        });
        let summary = answer.try_recv().unwrap().unwrap();
        assert_eq!(summary.changed_routes, 1, "Merge moves a.exe");
        assert_eq!(
            summary.replace_routes, 3,
            "Replace moves a.exe, releases b.exe and newly releases c.exe"
        );
    }

    #[test]
    fn export_agrees_with_import_on_content_and_omitted_shortcuts() {
        let now = SystemTime::now();
        let mut store = ProfileStore::default();
        store.endpoints.insert(id(SPEAKERS), profile(&[]));
        let m = StateManager::from_store(store.clone());
        assert_eq!(m.export_profiles(false, now), Err(ImportProblem::Empty));
        let with_settings = m.export_profiles(true, now).unwrap();
        assert!(m.preview_import(&with_settings).is_ok());

        store
            .endpoints
            .insert(id(HEADPHONES), profile(&[("a.exe", entry_at(0.5, now))]));
        store.settings.device_hotkeys = (0..=profile_transfer::MAX_IMPORT_ENDPOINTS)
            .map(|i| resonance_core::messages::DeviceHotkey {
                endpoint_id: EndpointId::from(format!("d{i}")),
                hotkey: combo(0x41),
            })
            .collect();
        // Loading keeps one binding per combination; put them all back.
        let bindings = store.settings.device_hotkeys.clone();
        let mut m = StateManager::from_store(store);
        m.store.settings.device_hotkeys = bindings;
        let without = m.export_profiles(false, now).unwrap();
        assert!(m.preview_import(&without).is_ok());
        assert_eq!(m.export_profiles(true, now), Err(ImportProblem::TooLarge));
    }

    /// The live view may already show the imported level while an older
    /// restore is still in flight; the level is sent anyway.
    #[test]
    fn an_import_applies_a_changed_level_whatever_the_live_view_says() {
        let mut m = transfer_manager();
        m.live_sessions
            .get_mut(&SessionInstanceId::from("s1"))
            .unwrap()
            .volume = 0.9;
        let (_, out) = import(&mut m, &transfer_document(false), ImportMode::Merge, false);
        assert_eq!(applies(&out), vec![("s1".to_owned(), 0.9, false)]);

        // Sent again when the saved level already matches: nothing says what
        // the session is at by the time the command lands.
        let (_, out) = import(&mut m, &transfer_document(false), ImportMode::Merge, false);
        assert_eq!(applies(&out), vec![("s1".to_owned(), 0.9, false)]);
    }

    /// The case from the issue: a restore is queued, a resync read taken
    /// after the restore window saves the imported level already, and the
    /// import must still send its own write, which lands after the restore.
    #[test]
    fn an_import_is_sent_even_when_a_resync_saved_its_level_first() {
        let mut m = transfer_manager();
        m.handle_audio_event(default_changed(Some(HEADPHONES)));
        let out = m.handle_audio_event(default_changed(Some(SPEAKERS)));
        assert_eq!(applies(&out), vec![("s1".to_owned(), 0.4, false)]);
        let later = Instant::now() + RESTORE_WINDOW + Duration::from_secs(1);
        m.handle_audio_event_at(
            AudioEvent::SessionVolumeRead {
                instance: SessionInstanceId::from("s1"),
                volume: 0.9,
                muted: false,
            },
            later,
        );
        assert_eq!(stored(&m, SPEAKERS, "spotify.exe").unwrap().volume, 0.9);

        let (outcome, out) = import(&mut m, &transfer_document(false), ImportMode::Merge, false);
        assert!(outcome.is_ok());
        assert_eq!(applies(&out), vec![("s1".to_owned(), 0.9, false)]);
    }

    /// Two sessions of one application: an outside change moved one of them
    /// and the saved level, the other kept its old level. Importing that
    /// same level brings every session of the application to it.
    #[test]
    fn an_import_reaches_every_session_of_the_application() {
        let mut m = transfer_manager();
        m.handle_audio_event(session_created(SPEAKERS, "spotify.exe", "s2", 0.4));
        m.handle_audio_event(external("s2", 0.9, false));
        assert_eq!(stored(&m, SPEAKERS, "spotify.exe").unwrap().volume, 0.9);
        assert_eq!(
            m.live_session(&SessionInstanceId::from("s1"))
                .unwrap()
                .volume,
            0.4
        );

        let (outcome, out) = import(&mut m, &transfer_document(false), ImportMode::Merge, false);
        assert!(outcome.is_ok());
        let sent = applies(&out);
        assert!(
            sent.contains(&("s1".to_owned(), 0.9, false)),
            "the session left behind takes the imported level: {sent:?}"
        );
    }

    #[test]
    fn an_import_leaves_other_lock_cooldowns_alone() {
        let mut m = transfer_manager();
        m.handle_audio_event(session_created(SPEAKERS, "discord.exe", "s2", 0.7));
        m.lock_guards
            .insert(SessionInstanceId::from("s1"), LoopGuard::default());
        m.lock_guards
            .insert(SessionInstanceId::from("s2"), LoopGuard::default());

        // Only Spotify's level changes.
        let (outcome, _) = import(&mut m, &transfer_document(false), ImportMode::Merge, false);
        assert!(outcome.is_ok());

        assert!(!m.lock_guards.contains_key("s1"));
        assert!(m.lock_guards.contains_key("s2"), "Discord's is untouched");
    }

    #[test]
    fn a_preview_counts_the_outputs_it_would_change() {
        let mut m = routing_manager();
        let document = format!(
            r#"{{ "apps": {{ "spotify.exe": {{ "preferred_endpoint": "{HEADPHONES}" }} }} }}"#
        );
        let (reply, answer) = crossbeam_channel::unbounded();
        m.handle_ui_command(UiCommand::PreviewImport {
            document: Arc::from(document),
            reply,
        });
        let summary = answer.try_recv().unwrap().unwrap();
        assert_eq!(summary.entries, 0);
        assert_eq!(summary.changed_routes, 1);
    }

    #[test]
    fn an_export_that_could_not_be_imported_again_is_refused() {
        let now = SystemTime::now();
        let entries: Vec<(String, SessionEntry)> = (0..=profile_transfer::MAX_IMPORT_ENTRIES)
            .map(|i| (format!("app{i}.exe"), entry_at(0.5, now)))
            .collect();
        let mut store = ProfileStore::default();
        store.endpoints.insert(
            id(SPEAKERS),
            EndpointProfile {
                friendly_name: "Speakers".into(),
                flow: DataFlow::Render,
                last_seen: now,
                sessions: entries
                    .into_iter()
                    .map(|(process, entry)| (ProcessKey::from(process), entry))
                    .collect(),
            },
        );
        let m = StateManager::from_store(store);
        assert_eq!(m.export_profiles(true, now), Err(ImportProblem::TooLarge));
    }

    /// The device priority rules, driven through the reducer the way the
    /// wiring layer drives it: audio events with the time they are handled
    /// at, commands from the interface, and the start after seeding.
    mod device_priority {
        use super::*;
        use crate::priority::{
            PRIORITY_COOLDOWN, PRIORITY_PENDING, PRIORITY_SETTLE, PRIORITY_SWITCH_LIMIT,
        };
        use resonance_core::messages::RoleSet;

        const DOCK: &str = "{dock}";
        const USB: &str = "{usb-headset}";
        const HEADSET_MIC: &str = "{headset-mic}";

        fn ms(n: u64) -> Duration {
            Duration::from_millis(n)
        }

        /// Every role of `flow` moved to `endpoint`, the way Windows reports
        /// a switch: one event per role.
        fn roles_to(flow: DataFlow, endpoint: &str) -> Vec<AudioEvent> {
            [Role::Console, Role::Communications, Role::Multimedia]
                .into_iter()
                .map(|role| AudioEvent::DefaultEndpointChanged {
                    flow,
                    role,
                    id: Some(id(endpoint)),
                })
                .collect()
        }

        fn feed(m: &mut StateManager, events: Vec<AudioEvent>, now: Instant) -> Vec<Dispatch> {
            events
                .into_iter()
                .flat_map(|event| m.handle_audio_event_at(event, now))
                .collect()
        }

        /// Every device the dispatches ask to make the default.
        fn switches(dispatches: &[Dispatch]) -> Vec<String> {
            dispatches
                .iter()
                .filter_map(|d| match &d.command {
                    CoreCommand::SetDefaultEndpoint { id, .. } => Some(id.to_string()),
                    _ => None,
                })
                .collect()
        }

        fn set(
            m: &mut StateManager,
            flow: DataFlow,
            enabled: bool,
            devices: &[&str],
        ) -> Vec<Dispatch> {
            m.handle_ui_command(UiCommand::SetDevicePriority {
                flow,
                enabled,
                devices: devices.iter().map(|d| id(d)).collect(),
            })
        }

        fn view(m: &StateManager, flow: DataFlow) -> PriorityView {
            m.snapshot().priority.view(flow).clone()
        }

        fn listed(m: &StateManager, flow: DataFlow) -> Vec<(String, bool)> {
            view(m, flow)
                .devices
                .iter()
                .map(|device| (device.id.to_string(), device.present))
                .collect()
        }

        /// Speakers and headphones present, the speakers the default for
        /// every role, switching available, the rules started at `now`.
        fn started(now: Instant) -> StateManager {
            let mut m = manager();
            m.set_switching_available(true);
            feed(
                &mut m,
                vec![
                    endpoint_added(SPEAKERS, "Speakers"),
                    endpoint_added(HEADPHONES, "Headphones"),
                ],
                now,
            );
            feed(&mut m, roles_to(DataFlow::Render, SPEAKERS), now);
            assert!(m.start_priority_rules(now).is_empty(), "both rules are off");
            m
        }

        /// A USB headset that was listed while connected, then unplugged.
        fn unplugged_usb(m: &mut StateManager, now: Instant) {
            m.handle_audio_event_at(endpoint_added(USB, "USB Headset"), now);
            set(m, DataFlow::Render, false, &[USB]);
            m.handle_audio_event_at(AudioEvent::EndpointRemoved(id(USB)), now);
        }

        // ------------------------------------------------- ordering

        #[test]
        fn the_first_connected_device_of_the_list_is_made_the_default() {
            let now = Instant::now();
            let mut m = started(now);
            m.handle_audio_event_at(endpoint_added(USB, "USB Headset"), now);
            set(
                &mut m,
                DataFlow::Render,
                false,
                &[USB, HEADPHONES, SPEAKERS],
            );
            m.handle_audio_event_at(AudioEvent::EndpointRemoved(id(USB)), now);

            // The USB headset comes first but is not connected.
            let out = set(&mut m, DataFlow::Render, true, &[USB, HEADPHONES, SPEAKERS]);
            assert_eq!(switches(&out), [HEADPHONES]);
            let generation = m.current_switch_generation();
            assert!(out.iter().all(|d| !d.is_stale(generation)));
            match &out[0].command {
                CoreCommand::SetDefaultEndpoint { roles, .. } => assert_eq!(*roles, RoleSet::all()),
                _ => unreachable!(),
            }
            assert_eq!(
                listed(&m, DataFlow::Render),
                [
                    (USB.to_owned(), false),
                    (HEADPHONES.to_owned(), true),
                    (SPEAKERS.to_owned(), true),
                ]
            );
            assert_eq!(
                view(&m, DataFlow::Render).status,
                PriorityStatus::Following(id(HEADPHONES))
            );
        }

        #[test]
        fn nothing_is_sent_when_the_first_device_already_is_the_default() {
            let now = Instant::now();
            let mut m = started(now);
            assert!(set(&mut m, DataFlow::Render, true, &[SPEAKERS, HEADPHONES]).is_empty());
            assert_eq!(
                view(&m, DataFlow::Render).status,
                PriorityStatus::Following(id(SPEAKERS))
            );
            // A device that arrives below it changes nothing either.
            let out = m.handle_audio_event_at(endpoint_added(DOCK, "Dock"), now + ms(100));
            assert!(switches(&out).is_empty());
        }

        /// The roles a switch changes are the ones checked: with all three
        /// configured, a device that holds only the multimedia role is not
        /// yet the default, and the rule asks for the rest.
        #[test]
        fn a_device_that_holds_only_some_roles_is_switched_for_the_rest() {
            let now = Instant::now();
            let mut m = started(now);
            m.handle_audio_event_at(
                AudioEvent::DefaultEndpointChanged {
                    flow: DataFlow::Render,
                    role: Role::Communications,
                    id: Some(id(HEADPHONES)),
                },
                now,
            );
            let out = set(&mut m, DataFlow::Render, true, &[SPEAKERS]);
            assert_eq!(switches(&out), [SPEAKERS]);
        }

        #[test]
        fn a_rule_that_is_off_or_cannot_switch_sends_nothing() {
            let now = Instant::now();
            let mut m = started(now);
            assert!(set(&mut m, DataFlow::Render, false, &[HEADPHONES]).is_empty());
            let out = m.handle_audio_event_at(endpoint_added(USB, "USB"), now + ms(10));
            assert!(switches(&out).is_empty());
            assert_eq!(view(&m, DataFlow::Render).status, PriorityStatus::Off);

            // Switching unavailable: the list is kept, nothing is sent.
            let mut m = started(now);
            m.set_switching_available(false);
            assert!(set(&mut m, DataFlow::Render, true, &[HEADPHONES]).is_empty());
            assert!(m.settings().device_priority.outputs.enabled);

            // No role configured for a switch to change.
            let mut store = ProfileStore::default();
            store.settings.switch_roles = RoleSet::default();
            let mut m = StateManager::from_store(store);
            m.set_switching_available(true);
            feed(&mut m, vec![endpoint_added(HEADPHONES, "Headphones")], now);
            m.start_priority_rules(now);
            assert!(set(&mut m, DataFlow::Render, true, &[HEADPHONES]).is_empty());
        }

        // ------------------------------------------- arriving, leaving

        #[test]
        fn a_preferred_device_that_arrives_becomes_the_default_once() {
            let now = Instant::now();
            let mut m = started(now);
            unplugged_usb(&mut m, now);
            assert!(set(&mut m, DataFlow::Render, true, &[USB, SPEAKERS]).is_empty());

            let later = now + ms(20_000);
            let out = m.handle_audio_event_at(endpoint_added(USB, "USB Headset"), later);
            assert_eq!(switches(&out), [USB]);
            // Windows confirms it, one role at a time; nothing more is sent
            // and the switch is announced once.
            let out = feed(&mut m, roles_to(DataFlow::Render, USB), later + ms(50));
            assert!(switches(&out).is_empty());
            let snapshot = m.snapshot();
            assert_eq!(snapshot.priority.sequence, 1);
            assert_eq!(
                snapshot.priority.last_event,
                Some(PriorityEvent::Switched {
                    flow: DataFlow::Render,
                    endpoint: id(USB),
                    name: Arc::from("USB Headset"),
                })
            );
            assert!(m.take_notices().contains(&RuleNotice::PrioritySwitch {
                flow: DataFlow::Render,
                endpoint: id(USB),
            }));
        }

        #[test]
        fn a_device_that_becomes_active_counts_as_arriving() {
            let now = Instant::now();
            let mut m = started(now);
            set(&mut m, DataFlow::Render, true, &[HEADPHONES, SPEAKERS]);
            feed(&mut m, roles_to(DataFlow::Render, HEADPHONES), now + ms(10));

            let state = |state| AudioEvent::EndpointStateChanged {
                id: id(HEADPHONES),
                state,
                flow: Some(DataFlow::Render),
            };
            let later = now + ms(20_000);
            // Unplugged: the default goes with it, the next device follows.
            let out = m.handle_audio_event_at(state(EndpointState::Unplugged), later);
            assert_eq!(switches(&out), [SPEAKERS]);
            assert_eq!(
                listed(&m, DataFlow::Render)[0],
                (HEADPHONES.to_owned(), false),
                "an unplugged device stays in the list, shown as absent"
            );
            feed(&mut m, roles_to(DataFlow::Render, SPEAKERS), later + ms(10));

            // Plugged back in: it comes first again.
            let out = m.handle_audio_event_at(state(EndpointState::Active), later + ms(30_000));
            assert_eq!(switches(&out), [HEADPHONES]);
        }

        /// Windows moves the default by itself when the default device
        /// leaves; the rule asks for its own device at once and does not ask
        /// twice when Windows' own pick is reported meanwhile.
        #[test]
        fn when_the_default_leaves_the_next_listed_device_follows() {
            let now = Instant::now();
            let mut m = started(now);
            m.handle_audio_event_at(endpoint_added(USB, "USB"), now);
            set(&mut m, DataFlow::Render, true, &[USB, HEADPHONES]);
            feed(&mut m, roles_to(DataFlow::Render, USB), now + ms(10));

            let later = now + ms(20_000);
            let out = m.handle_audio_event_at(AudioEvent::EndpointRemoved(id(USB)), later);
            assert_eq!(switches(&out), [HEADPHONES]);
            let out = feed(
                &mut m,
                roles_to(DataFlow::Render, SPEAKERS),
                later + ms(100),
            );
            assert!(switches(&out).is_empty(), "the request is on its way");
            let out = feed(
                &mut m,
                roles_to(DataFlow::Render, HEADPHONES),
                later + ms(200),
            );
            assert!(switches(&out).is_empty());
            assert_eq!(m.snapshot().priority.sequence, 2);
        }

        /// Windows makes a newly connected device the default on its own;
        /// within the settling window that is its reaction, not a choice,
        /// and the rule puts its own device back.
        #[test]
        fn windows_moving_the_default_to_a_new_device_is_undone() {
            let now = Instant::now();
            let mut m = started(now);
            set(&mut m, DataFlow::Render, true, &[SPEAKERS]);

            let plugged = now + ms(20_000);
            let out = m.handle_audio_event_at(endpoint_added(DOCK, "Dock"), plugged);
            assert!(switches(&out).is_empty());
            let out = feed(&mut m, roles_to(DataFlow::Render, DOCK), plugged + ms(800));
            assert_eq!(switches(&out), [SPEAKERS]);
            let out = feed(
                &mut m,
                roles_to(DataFlow::Render, SPEAKERS),
                plugged + ms(900),
            );
            assert!(switches(&out).is_empty());
        }

        // ------------------------------------------------ choices

        /// Outside a settling window a new default is a choice — the user in
        /// Windows' settings, or another tool — and wins: the rule neither
        /// undoes it nor fights it, until a listed device arrives or leaves.
        #[test]
        fn a_default_chosen_elsewhere_wins_until_a_listed_device_changes() {
            let now = Instant::now();
            let mut m = started(now);
            unplugged_usb(&mut m, now);
            set(&mut m, DataFlow::Render, true, &[SPEAKERS, USB]);

            let later = now + PRIORITY_SETTLE + ms(1);
            let out = feed(&mut m, roles_to(DataFlow::Render, HEADPHONES), later);
            assert!(switches(&out).is_empty());
            assert_eq!(
                view(&m, DataFlow::Render).status,
                PriorityStatus::Manual(id(HEADPHONES))
            );

            // A device that is not listed coming and going does not lift
            // the choice, and Windows reacting to it gets the chosen device
            // put back rather than the list's first.
            let dock = later + ms(1_000);
            assert!(
                switches(&m.handle_audio_event_at(endpoint_added(DOCK, "Dock"), dock)).is_empty()
            );
            let out = feed(&mut m, roles_to(DataFlow::Render, DOCK), dock + ms(10));
            assert_eq!(switches(&out), [HEADPHONES]);
            feed(
                &mut m,
                roles_to(DataFlow::Render, HEADPHONES),
                dock + ms(20),
            );
            assert_eq!(
                view(&m, DataFlow::Render).status,
                PriorityStatus::Manual(id(HEADPHONES))
            );

            // A listed device arriving lifts the choice.
            let usb = dock + ms(40_000);
            let out = m.handle_audio_event_at(endpoint_added(USB, "USB"), usb);
            assert_eq!(switches(&out), [SPEAKERS]);
        }

        /// A choice made by hand survives Windows' reaction to a device that
        /// is not in the list: within the settling window, the chosen device
        /// is put back, whether it is the list's first or not.
        #[test]
        fn windows_reacting_to_an_unlisted_device_does_not_undo_a_choice() {
            for chosen in [SPEAKERS, HEADPHONES] {
                let now = Instant::now();
                let mut m = started(now);
                set(&mut m, DataFlow::Render, true, &[HEADPHONES, SPEAKERS]);
                feed(&mut m, roles_to(DataFlow::Render, HEADPHONES), now + ms(10));
                m.handle_ui_command(UiCommand::SwitchEndpoint(id(chosen)));
                feed(&mut m, roles_to(DataFlow::Render, chosen), now + ms(20));

                let woke = now + ms(60_000);
                m.handle_audio_event_at(endpoint_added(DOCK, "Monitor"), woke);
                let out = feed(&mut m, roles_to(DataFlow::Render, DOCK), woke + ms(800));
                assert_eq!(switches(&out), [chosen], "chosen {chosen}");
                feed(&mut m, roles_to(DataFlow::Render, chosen), woke + ms(900));
                let expected = if chosen == HEADPHONES {
                    PriorityStatus::Following(id(HEADPHONES))
                } else {
                    PriorityStatus::Manual(id(SPEAKERS))
                };
                assert_eq!(view(&m, DataFlow::Render).status, expected);
            }
        }

        /// A switch asked for in Resonance is a choice from the moment it is
        /// asked, even while devices are settling.
        #[test]
        fn a_switch_from_the_panel_wins_even_while_devices_settle() {
            let now = Instant::now();
            let mut m = started(now);
            set(&mut m, DataFlow::Render, true, &[SPEAKERS]);
            let plugged = now + ms(20_000);
            m.handle_audio_event_at(endpoint_added(DOCK, "Dock"), plugged);

            let out = m.handle_ui_command(UiCommand::SwitchEndpoint(id(HEADPHONES)));
            assert_eq!(switches(&out), [HEADPHONES]);
            let out = feed(
                &mut m,
                roles_to(DataFlow::Render, HEADPHONES),
                plugged + ms(300),
            );
            assert!(
                switches(&out).is_empty(),
                "the panel's choice is not undone"
            );
            assert_eq!(
                view(&m, DataFlow::Render).status,
                PriorityStatus::Manual(id(HEADPHONES))
            );

            // The chosen device leaving lifts the choice.
            let out = m.handle_audio_event_at(
                AudioEvent::EndpointRemoved(id(HEADPHONES)),
                plugged + ms(60_000),
            );
            assert_eq!(switches(&out), [SPEAKERS]);
        }

        /// Choosing the device the list would pick anyway holds nothing back.
        #[test]
        fn choosing_the_first_device_by_hand_still_reads_as_following() {
            let now = Instant::now();
            let mut m = started(now);
            set(&mut m, DataFlow::Render, true, &[SPEAKERS]);
            m.handle_ui_command(UiCommand::SwitchEndpoint(id(SPEAKERS)));
            assert_eq!(
                view(&m, DataFlow::Render).status,
                PriorityStatus::Following(id(SPEAKERS))
            );
        }

        #[test]
        fn changing_the_list_lifts_a_choice_and_applies_at_once() {
            let now = Instant::now();
            let mut m = started(now);
            set(&mut m, DataFlow::Render, true, &[HEADPHONES]);
            feed(&mut m, roles_to(DataFlow::Render, HEADPHONES), now + ms(10));
            m.handle_ui_command(UiCommand::SwitchEndpoint(id(SPEAKERS)));
            feed(&mut m, roles_to(DataFlow::Render, SPEAKERS), now + ms(20));

            // The same list again changes nothing and lifts nothing.
            assert!(set(&mut m, DataFlow::Render, true, &[HEADPHONES]).is_empty());
            // A new order does both.
            let out = set(&mut m, DataFlow::Render, true, &[HEADPHONES, SPEAKERS]);
            assert_eq!(switches(&out), [HEADPHONES]);
        }

        // ------------------------------------------------ flapping

        /// Something keeps moving the default away while a device's
        /// connection keeps dropping: the rule switches at most its limit
        /// within the window, then stands aside, says so once, and stays
        /// aside through further device changes until the cooldown ends.
        #[test]
        fn the_rule_stands_aside_instead_of_fighting() {
            let start = Instant::now();
            let mut m = started(start);
            set(&mut m, DataFlow::Render, true, &[HEADPHONES]);
            feed(&mut m, roles_to(DataFlow::Render, HEADPHONES), start);
            m.take_notices();

            let mut asked = 0;
            let mut at = start + ms(30_000);
            for round in 0..6 {
                // The dock drops in or out, and Windows moves the default to
                // the speakers right after.
                let event = if round % 2 == 0 {
                    endpoint_added(DOCK, "Dock")
                } else {
                    AudioEvent::EndpointRemoved(id(DOCK))
                };
                m.handle_audio_event_at(event, at);
                let out = feed(&mut m, roles_to(DataFlow::Render, SPEAKERS), at + ms(100));
                asked += switches(&out).len();
                feed(&mut m, roles_to(DataFlow::Render, HEADPHONES), at + ms(200));
                at += PRIORITY_PENDING;
            }
            assert_eq!(asked, PRIORITY_SWITCH_LIMIT as usize);
            assert_eq!(view(&m, DataFlow::Render).status, PriorityStatus::Paused);
            let paused: Vec<RuleNotice> = m
                .take_notices()
                .into_iter()
                .filter(|notice| matches!(notice, RuleNotice::PriorityPaused { .. }))
                .collect();
            assert_eq!(
                paused,
                [RuleNotice::PriorityPaused {
                    flow: DataFlow::Render,
                    cooldown: PRIORITY_COOLDOWN,
                }]
            );
            assert_eq!(
                m.snapshot().priority.last_event,
                Some(PriorityEvent::Paused {
                    flow: DataFlow::Render
                })
            );

            // Once the cooldown is over, the next device change applies it.
            let resumed = at + PRIORITY_COOLDOWN;
            m.handle_audio_event_at(endpoint_added(USB, "USB"), resumed);
            let out = feed(
                &mut m,
                roles_to(DataFlow::Render, SPEAKERS),
                resumed + ms(100),
            );
            assert_eq!(switches(&out), [HEADPHONES]);
        }

        /// Drives a rule into its pause the way the fight above does and
        /// leaves the speakers the default, where Windows put them while the
        /// rule stood aside. Returns when the last round happened.
        fn fought_to_a_pause(m: &mut StateManager, start: Instant) -> Instant {
            set(m, DataFlow::Render, true, &[HEADPHONES]);
            feed(m, roles_to(DataFlow::Render, HEADPHONES), start);
            let mut at = start + ms(30_000);
            for round in 0..=PRIORITY_SWITCH_LIMIT {
                let event = if round % 2 == 0 {
                    endpoint_added(DOCK, "Dock")
                } else {
                    AudioEvent::EndpointRemoved(id(DOCK))
                };
                m.handle_audio_event_at(event, at);
                feed(m, roles_to(DataFlow::Render, SPEAKERS), at + ms(100));
                if round < PRIORITY_SWITCH_LIMIT {
                    feed(m, roles_to(DataFlow::Render, HEADPHONES), at + ms(200));
                }
                at += PRIORITY_PENDING;
            }
            assert_eq!(view(m, DataFlow::Render).status, PriorityStatus::Paused);
            at
        }

        /// The reducer has no timer of its own; the wiring layer ticks it.
        /// Once the cooldown is over the rule applies again by itself, and
        /// says it is following the list.
        #[test]
        fn a_paused_rule_resumes_on_its_own_when_the_cooldown_ends() {
            let start = Instant::now();
            let mut m = started(start);
            let at = fought_to_a_pause(&mut m, start);

            assert!(m.on_priority_tick(at).is_empty());
            assert_eq!(view(&m, DataFlow::Render).status, PriorityStatus::Paused);

            let out = m.on_priority_tick(at + PRIORITY_COOLDOWN);
            assert_eq!(switches(&out), [HEADPHONES]);
            assert_eq!(
                view(&m, DataFlow::Render).status,
                PriorityStatus::Following(id(HEADPHONES))
            );
            assert!(m
                .on_priority_tick(at + PRIORITY_COOLDOWN + ms(50))
                .is_empty());
        }

        /// A choice recorded while the rule stands aside is what holds the
        /// default, and the status says so; the end of the cooldown does not
        /// undo it.
        #[test]
        fn a_choice_made_during_a_pause_reads_as_manual_and_holds() {
            let start = Instant::now();
            let mut m = started(start);
            let at = fought_to_a_pause(&mut m, start);

            let chosen = at + PRIORITY_SETTLE + ms(1);
            feed(&mut m, roles_to(DataFlow::Render, SPEAKERS), chosen);
            feed(
                &mut m,
                roles_to(DataFlow::Render, HEADPHONES),
                chosen + ms(1),
            );
            feed(&mut m, roles_to(DataFlow::Render, SPEAKERS), chosen + ms(2));
            assert_eq!(
                view(&m, DataFlow::Render).status,
                PriorityStatus::Manual(id(SPEAKERS))
            );
            let out = m.on_priority_tick(at + PRIORITY_COOLDOWN);
            assert!(switches(&out).is_empty());
            assert_eq!(
                view(&m, DataFlow::Render).status,
                PriorityStatus::Manual(id(SPEAKERS))
            );
        }

        /// Windows announces a device when it is installed or paired, not
        /// only when it is plugged in; one announced while not connected is
        /// no arrival, lifts no choice and is not switched to.
        #[test]
        fn a_device_added_while_not_connected_is_no_arrival() {
            let now = Instant::now();
            let mut m = started(now);
            unplugged_usb(&mut m, now);
            set(&mut m, DataFlow::Render, true, &[USB, SPEAKERS]);
            m.handle_ui_command(UiCommand::SwitchEndpoint(id(HEADPHONES)));
            feed(&mut m, roles_to(DataFlow::Render, HEADPHONES), now + ms(10));

            let later = now + ms(60_000);
            let out = m.handle_audio_event_at(
                AudioEvent::EndpointAdded {
                    id: id(USB),
                    friendly_name: Arc::from("USB Headset"),
                    flow: Some(DataFlow::Render),
                    state: EndpointState::NotPresent,
                },
                later,
            );
            assert!(switches(&out).is_empty());
            assert_eq!(listed(&m, DataFlow::Render)[0], (USB.to_owned(), false));
            assert_eq!(
                view(&m, DataFlow::Render).status,
                PriorityStatus::Manual(id(HEADPHONES))
            );

            // Plugged in for real, it arrives.
            let out = m.handle_audio_event_at(
                AudioEvent::EndpointStateChanged {
                    id: id(USB),
                    state: EndpointState::Active,
                    flow: Some(DataFlow::Render),
                },
                later + ms(5_000),
            );
            assert_eq!(switches(&out), [USB]);
        }

        /// The rule's own switch, reported by Windows, never makes it switch
        /// again, however many times Windows repeats a role.
        #[test]
        fn repeated_reports_of_the_rules_own_switch_send_nothing() {
            let now = Instant::now();
            let mut m = started(now);
            let out = set(&mut m, DataFlow::Render, true, &[HEADPHONES]);
            assert_eq!(switches(&out), [HEADPHONES]);
            for repeat in 0..3 {
                let out = feed(
                    &mut m,
                    roles_to(DataFlow::Render, HEADPHONES),
                    now + ms(repeat),
                );
                assert!(switches(&out).is_empty());
            }
            assert_eq!(m.snapshot().priority.sequence, 1, "announced once");
        }

        // ------------------------------------------------ startup

        /// Seeding the devices and defaults at startup is not devices
        /// arriving: nothing happens until the rules are started, and then
        /// each rule that is on applies once.
        #[test]
        fn the_rules_apply_once_when_started_and_not_while_seeding() {
            let now = Instant::now();
            let mut store = ProfileStore::default();
            store.settings.device_priority.outputs = PriorityList {
                enabled: true,
                devices: vec![PriorityEntry {
                    id: id(HEADPHONES),
                    name: "Headphones".into(),
                }],
            };
            let mut m = StateManager::from_store(store);
            m.set_switching_available(true);
            let seeded = feed(
                &mut m,
                vec![
                    endpoint_added(SPEAKERS, "Speakers"),
                    endpoint_added(HEADPHONES, "Headphones"),
                ],
                now,
            );
            let seeded_defaults = feed(&mut m, roles_to(DataFlow::Render, SPEAKERS), now);
            assert!(switches(&seeded).is_empty() && switches(&seeded_defaults).is_empty());

            let out = m.start_priority_rules(now);
            assert_eq!(switches(&out), [HEADPHONES]);

            // Windows then reports the defaults it already had: the rule's
            // request stands, and nothing is sent twice.
            let out = feed(&mut m, roles_to(DataFlow::Render, SPEAKERS), now + ms(10));
            assert!(switches(&out).is_empty());
            let out = feed(&mut m, roles_to(DataFlow::Render, HEADPHONES), now + ms(20));
            assert!(switches(&out).is_empty());
        }

        // ------------------------------------------------ inputs

        #[test]
        fn the_input_rule_switches_the_default_input_on_its_own() {
            let now = Instant::now();
            let mut m = started(now);
            feed(
                &mut m,
                vec![
                    microphone_added(MICROPHONE, "Microphone"),
                    microphone_added(HEADSET_MIC, "Headset Microphone"),
                ],
                now,
            );
            feed(&mut m, roles_to(DataFlow::Capture, MICROPHONE), now);

            let out = set(&mut m, DataFlow::Capture, true, &[HEADSET_MIC, MICROPHONE]);
            assert_eq!(switches(&out), [HEADSET_MIC]);
            // Confirmed on the recording side; the outputs are untouched.
            let out = feed(
                &mut m,
                roles_to(DataFlow::Capture, HEADSET_MIC),
                now + ms(10),
            );
            assert!(switches(&out).is_empty());
            assert_eq!(
                m.snapshot().priority.last_event,
                Some(PriorityEvent::Switched {
                    flow: DataFlow::Capture,
                    endpoint: id(HEADSET_MIC),
                    name: Arc::from("Headset Microphone"),
                })
            );
            assert_eq!(view(&m, DataFlow::Render).status, PriorityStatus::Off);
            assert_eq!(m.default_endpoint().map(|d| &**d), Some(SPEAKERS));

            // A playback device arriving is no news for the input rule.
            let out = m.handle_audio_event_at(endpoint_added(USB, "USB"), now + ms(30_000));
            assert!(switches(&out).is_empty());
        }

        // ------------------------------------------------ the list itself

        /// What a list may hold: known devices of its own flow, each once,
        /// up to the limit; a device already listed stays even when nothing
        /// else is known of it (it came with an import).
        #[test]
        fn a_list_keeps_only_devices_of_its_own_flow_each_once() {
            let now = Instant::now();
            let mut m = started(now);
            m.handle_audio_event_at(microphone_added(MICROPHONE, "Microphone"), now);
            set(
                &mut m,
                DataFlow::Render,
                false,
                &[
                    HEADPHONES,
                    MICROPHONE,
                    "{never-seen}",
                    "",
                    HEADPHONES,
                    SPEAKERS,
                ],
            );
            assert_eq!(
                listed(&m, DataFlow::Render),
                [(HEADPHONES.to_owned(), true), (SPEAKERS.to_owned(), true)]
            );

            let mut store = ProfileStore::default();
            store.settings.device_priority.outputs.devices = vec![PriorityEntry {
                id: id("{elsewhere}"),
                name: "Studio Monitors".into(),
            }];
            let mut m = StateManager::from_store(store);
            m.handle_audio_event_at(endpoint_added(SPEAKERS, "Speakers"), now);
            set(&mut m, DataFlow::Render, false, &[SPEAKERS, "{elsewhere}"]);
            let devices = view(&m, DataFlow::Render).devices;
            assert_eq!(devices[1].id, id("{elsewhere}"));
            assert_eq!(&*devices[1].name, "Studio Monitors");
            assert!(!devices[1].present);

            let many: Vec<String> = (0..MAX_PRIORITY_DEVICES + 4)
                .map(|i| format!("{{device-{i}}}"))
                .collect();
            let mut m = started(now);
            for device in &many {
                m.handle_audio_event_at(endpoint_added(device, device), now);
            }
            let refs: Vec<&str> = many.iter().map(String::as_str).collect();
            set(&mut m, DataFlow::Render, false, &refs);
            assert_eq!(
                view(&m, DataFlow::Render).devices.len(),
                MAX_PRIORITY_DEVICES
            );
        }

        /// An unplugged device stays listed by its name, is offered no more
        /// among the devices to add, and is never cleaned away.
        #[test]
        fn an_unplugged_listed_device_keeps_its_name_and_is_never_pruned() {
            let now = Instant::now();
            let mut m = started(now);
            m.handle_audio_event_at(endpoint_added(USB, "USB Headset"), now);
            assert!(view(&m, DataFlow::Render)
                .others
                .iter()
                .any(|device| device.id == id(USB)));
            set(&mut m, DataFlow::Render, false, &[USB]);
            assert!(view(&m, DataFlow::Render)
                .others
                .iter()
                .all(|device| device.id != id(USB)));
            m.handle_audio_event_at(AudioEvent::EndpointRemoved(id(USB)), now);

            let devices = view(&m, DataFlow::Render).devices;
            assert_eq!(&*devices[0].name, "USB Headset");
            assert!(!devices[0].present);

            // Long after, a cleanup forgets idle devices but not this one.
            m.store.settings.prune_after_days = 7;
            m.prune(SystemTime::now() + Duration::from_secs(400 * SECONDS_PER_DAY));
            assert!(m.store().endpoints.contains_key(&id(USB)));
            assert_eq!(&*view(&m, DataFlow::Render).devices[0].name, "USB Headset");
        }

        /// A listed device that comes back under another name is listed
        /// under it, and the list is written.
        #[test]
        fn a_listed_device_is_renamed_when_it_arrives_renamed() {
            let now = Instant::now();
            let mut m = started(now);
            set(&mut m, DataFlow::Render, false, &[HEADPHONES]);
            m.take_persist_request(Instant::now() + PERSIST_DEBOUNCE);
            m.handle_audio_event_at(AudioEvent::EndpointRemoved(id(HEADPHONES)), now);
            m.handle_audio_event_at(endpoint_added(HEADPHONES, "Headphones (Bluetooth)"), now);
            assert_eq!(
                m.settings().device_priority.outputs.devices[0].name,
                "Headphones (Bluetooth)"
            );
            assert!(m.is_dirty());
        }

        /// A name the core could not read arrives as the device's id; it
        /// never replaces the name the list holds, nor is stored for a
        /// device added under it.
        #[test]
        fn a_name_that_is_only_the_id_never_replaces_a_stored_one() {
            let now = Instant::now();
            let mut m = started(now);
            set(&mut m, DataFlow::Render, false, &[HEADPHONES]);
            m.handle_audio_event_at(AudioEvent::EndpointRemoved(id(HEADPHONES)), now);
            m.handle_audio_event_at(endpoint_added(HEADPHONES, HEADPHONES), now);
            assert_eq!(
                m.settings().device_priority.outputs.devices[0].name,
                "Headphones"
            );
            assert_eq!(&*view(&m, DataFlow::Render).devices[0].name, "Headphones");

            m.handle_audio_event_at(endpoint_added(USB, USB), now);
            set(&mut m, DataFlow::Render, false, &[HEADPHONES, USB]);
            assert_eq!(m.settings().device_priority.outputs.devices[1].name, "");
        }

        #[test]
        fn the_others_are_every_known_device_of_the_flow_by_name() {
            let now = Instant::now();
            let mut m = started(now);
            m.handle_audio_event_at(microphone_added(MICROPHONE, "Microphone"), now);
            let others: Vec<String> = view(&m, DataFlow::Render)
                .others
                .iter()
                .map(|device| device.name.to_string())
                .collect();
            assert_eq!(others, ["Headphones", "Speakers"]);
            let inputs: Vec<String> = view(&m, DataFlow::Capture)
                .others
                .iter()
                .map(|device| device.name.to_string())
                .collect();
            assert_eq!(inputs, ["Microphone"]);
        }

        /// Lists that come with imported settings take effect like lists
        /// set here: the rule starts afresh and applies at once. A device
        /// only the other machine knows is listed by the name the file
        /// gives it.
        #[test]
        fn imported_lists_apply_at_once() {
            let now = Instant::now();
            let mut m = started(now);
            m.handle_ui_command(UiCommand::SwitchEndpoint(id(SPEAKERS)));

            let mut source = ProfileStore::default();
            source.settings.device_priority.outputs = PriorityList {
                enabled: true,
                devices: vec![
                    PriorityEntry {
                        id: id("{studio}"),
                        name: "Studio Monitors".into(),
                    },
                    PriorityEntry {
                        id: id(HEADPHONES),
                        name: "Headphones".into(),
                    },
                ],
            };
            let document = profile_transfer::export_document(&source, true, 1);
            let (outcome, out) = import(&mut m, &document, ImportMode::Merge, true);
            assert!(outcome.is_ok());
            assert_eq!(switches(&out), [HEADPHONES]);
            let devices = view(&m, DataFlow::Render).devices;
            assert_eq!(&*devices[0].name, "Studio Monitors");
            assert!(!devices[0].present);
        }

        #[test]
        fn a_list_change_is_stored_and_published() {
            let now = Instant::now();
            let mut m = started(now);
            let before = m.revision();
            set(&mut m, DataFlow::Render, false, &[SPEAKERS]);
            assert!(m.is_dirty());
            assert!(m.revision() > before);
            assert_eq!(
                m.settings().device_priority.outputs.devices[0],
                PriorityEntry {
                    id: id(SPEAKERS),
                    name: "Speakers".into(),
                }
            );
        }
    }
}
