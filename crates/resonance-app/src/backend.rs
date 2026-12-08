//! Backend wiring for `resonance-app`.
//!
//! Connects three independently-owned pieces into one running backend:
//!
//! - the audio core thread, started and owned by `resonance_core::core`;
//! - a reducer thread that owns the `StateManager` and is the only place
//!   `AudioEvent`/`UiCommand` traffic is folded into state;
//! - a persistence thread that is the only thread that ever touches the
//!   on-disk profile store.
//!
//! None of the three ever share a lock: they talk exclusively through
//! `crossbeam_channel`. There is no UI wired up yet — `resonance-ui` is being
//! built separately — so this module only exposes the channel ends a future
//! UI will need (`BackendHandles::ui_cmd_tx`, `BackendHandles::snapshot_rx`).

use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{select, tick, unbounded, Receiver, Sender};
use tracing::{debug, info, warn};

use resonance_core::core::{self, CoreStartup, CoreThread};
use resonance_core::messages::{
    AccentId, AudioEvent, CoreCommand, CoreError, DataFlow, DeviceHotkey, HotkeyConfig, Language,
    Role, Snapshot, ThemeId, ThemeMode, UiCommand,
};
use resonance_state::{
    Dispatch, JsonFileRepository, PersistRequest, PersistResult, ProfileRepository, RepoError,
    RuleNotice, StateManager,
};

/// How often the reducer checks whether the write-behind debounce has
/// elapsed. Small relative to `StateManager::PERSIST_DEBOUNCE` (300 ms) so a
/// pending write is not delayed noticeably past its deadline; this is the one
/// timer the reducer runs, and it only ever does work when something is
/// actually dirty.
const PERSIST_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How long shutdown waits for the writes already handed to the persistence
/// thread, an import's among them, before it gives up on their answers. The
/// thread still writes every request it was given before it ends.
const SHUTDOWN_WRITE_WAIT: Duration = Duration::from_secs(5);

/// Everything that can stop the backend from starting. Every variant is
/// something a caller can report to the user; nothing here panics.
#[derive(Debug)]
pub enum BackendError {
    /// Could not determine or open the on-disk profile store location.
    Repository(RepoError),
    /// The audio core thread failed to initialise.
    Core(CoreError),
}

impl std::fmt::Display for BackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BackendError::Repository(err) => write!(f, "profile repository unavailable: {err}"),
            BackendError::Core(err) => write!(
                f,
                "audio core failed to start: {}",
                describe_core_error(err)
            ),
        }
    }
}

fn describe_core_error(err: &CoreError) -> String {
    match err {
        CoreError::ComInitFailed(message) => format!("COM init failed: {message}"),
        CoreError::DeviceEnumerationFailed(message) => {
            format!("device enumeration failed: {message}")
        }
        CoreError::Other(message) => message.clone(),
    }
}

/// Handles to a running backend.
///
/// `ui_cmd_tx` and `snapshot_rx` are the seam a future UI thread will use.
/// `snapshot_rx` is a plain unbounded channel, not a single-slot "latest
/// value" channel: the reducer publishes one `Snapshot` per state-affecting
/// step, and a burst of events can queue up several before a consumer looks.
/// A consumer that only cares about the current state must drain it with
/// `try_recv()` in a loop and keep only the last value read — that
/// "take-latest" policy is the consumer's responsibility, this module does
/// not implement it.
pub struct BackendHandles {
    /// Endpoint snapshot captured when the audio core finished bootstrapping.
    pub startup: CoreStartup,
    /// Commands a UI issues; consumed by the reducer thread.
    pub ui_cmd_tx: Sender<UiCommand>,
    /// Read model published after every state-affecting step. See the type
    /// docs above for the consumption policy.
    pub snapshot_rx: Receiver<Snapshot>,
    /// The hotkey as loaded from the profile store, for a UI to register
    /// before it has received a single `Snapshot`. Later changes flow back
    /// through `UiCommand::SetHotkey` rather than through a live channel: the
    /// UI is the only thing that ever changes it, so it applies a change to
    /// itself immediately and reports it here only for persistence.
    pub initial_hotkey: HotkeyConfig,
    /// The "next device" shortcut as loaded from the profile store, read for
    /// the same reason as `initial_hotkey`.
    pub initial_cycle_hotkey: Option<HotkeyConfig>,
    /// The device shortcuts as loaded from the profile store, likewise.
    pub initial_device_hotkeys: Vec<DeviceHotkey>,
    /// The "start with Windows" setting as loaded from the profile store.
    ///
    /// Read here for the same reason as `initial_hotkey`: a UI needs it to
    /// draw the toggle before any `Snapshot` has arrived. It is also what the
    /// binary reconciles the registry against at startup, since the registry
    /// entry can be removed behind the application's back (Task Manager's
    /// Startup tab does exactly that) while this stored value still says the
    /// user wanted it on.
    pub initial_autostart: bool,
    /// The corner widget's visibility as loaded from the profile store.
    ///
    /// Read here for the same reason as `initial_hotkey`: a UI needs it to
    /// know whether to show the corner widget before any `Snapshot` has
    /// arrived.
    pub initial_widget_visible: bool,
    /// The corner widget's last dragged-to position as loaded from the
    /// profile store.
    ///
    /// Read here for the same reason as `initial_hotkey`: a UI needs it to
    /// place the corner widget before any `Snapshot` has arrived.
    pub initial_widget_position: Option<(f32, f32)>,
    /// The theme mode as loaded from the profile store, so the tray menu,
    /// the corner widget and the overlay draw in it from their first frame.
    pub initial_theme_mode: ThemeMode,
    /// The colour preset as loaded from the profile store, read for the same
    /// reason as `initial_theme_mode`.
    pub initial_theme_id: ThemeId,
    /// The accent override as loaded from the profile store, likewise.
    pub initial_accent_override: Option<AccentId>,
    /// The interface language as loaded from the profile store, so the tray
    /// menu and the corner widget speak it from the start.
    pub initial_language: Language,
    /// Whether the update check is on, when it last got an answer and the
    /// version it last announced, so the interface can tell whether one is
    /// due at startup.
    pub initial_check_for_updates: bool,
    pub initial_last_update_check: Option<u64>,
    pub initial_known_update: Option<String>,
    /// The profile store's own files, which an export must never write
    /// over.
    pub store_files: Vec<std::path::PathBuf>,

    core: CoreThread,
    reducer: JoinHandle<()>,
    persistence: JoinHandle<()>,
    shutdown_tx: Sender<()>,
    flush_ack_rx: Receiver<()>,
}

/// A cloneable, ownership-free way to ask the running backend to flush its
/// pending profile write and stop.
///
/// [`BackendHandles::shutdown`] consumes the handles by value, which makes it
/// unusable from anywhere that does not own them — a panic hook, for one,
/// runs on whichever thread panicked and has no access to them at all (they
/// may by then have been moved into the UI's event loop). This type carries
/// only channel ends, so it can be cloned into a process-wide slot and used
/// from any thread.
///
/// It deliberately cannot join any thread: joining from a panicking thread
/// risks waiting on a thread that is itself waiting, so a caller gets a
/// bounded acknowledgement instead of a completion guarantee.
#[derive(Clone)]
pub struct EmergencyFlush {
    shutdown_tx: Sender<()>,
    ack_rx: Receiver<()>,
}

impl EmergencyFlush {
    /// Asks the reducer to flush, then waits up to `timeout` for it to report
    /// that the flush attempt finished. Returns whether that report arrived.
    ///
    /// The send itself never blocks (the channel is unbounded), so the only
    /// waiting happens on the acknowledgement. `false` means the flush was not
    /// confirmed within `timeout`: either the reducer thread is gone, or it is
    /// the very thread that called this and so can never answer itself, or it
    /// is simply slower than the deadline. In none of those cases is blocking
    /// longer useful — a caller that is about to abort the process needs to
    /// keep going regardless.
    pub fn request(&self, timeout: Duration) -> bool {
        if self.shutdown_tx.send(()).is_err() {
            return false;
        }
        self.ack_rx.recv_timeout(timeout).is_ok()
    }
}

impl BackendHandles {
    /// A handle that can trigger the same flush-and-stop as [`Self::shutdown`]
    /// from a thread that does not own the backend.
    pub fn emergency_flush(&self) -> EmergencyFlush {
        EmergencyFlush {
            shutdown_tx: self.shutdown_tx.clone(),
            ack_rx: self.flush_ack_rx.clone(),
        }
    }

    /// Orderly shutdown: flush any pending profile write synchronously, stop
    /// the audio core, and join every thread this module started.
    ///
    /// This only prepares the flush mechanism itself; it does not install a
    /// Ctrl+C / console control handler (that belongs to a later hardening
    /// pass). Call it from whatever shutdown trigger the binary already has
    /// (here: the `quit` console command, same as `--dump-events`).
    pub fn shutdown(self) {
        // Tells the reducer to flush and stop. The reducer in turn stops the
        // persistence thread (by dropping its `PersistRequest` sender once it
        // returns) and the audio core (by sending `CoreCommand::Shutdown`).
        let _ = self.shutdown_tx.send(());
        if self.reducer.join().is_err() {
            warn!("reducer thread panicked during shutdown");
        }
        self.core.join();
        if self.persistence.join().is_err() {
            warn!("persistence thread panicked during shutdown");
        }
    }
}

/// Start the backend: load the profile store, start the audio core thread,
/// and start the reducer and persistence threads that connect everything.
///
/// Blocks until the audio core has finished its own bootstrap (endpoint
/// enumeration plus notification registration), exactly like `core::spawn`
/// does on its own.
pub fn spawn_backend() -> Result<BackendHandles, BackendError> {
    let store_path = JsonFileRepository::app_data_path().map_err(BackendError::Repository)?;

    // Two repository instances over the same file: one used once, here, to
    // load the initial store, and one owned by the persistence thread for
    // every save. `JsonFileRepository` keeps its hash-skip optimisation in a
    // `Cell`, so an instance must stay on one thread; using two separate
    // instances avoids needing a `Mutex` around it for no real benefit (the
    // file on disk is the only thing actually shared, and it is only ever
    // written from the persistence thread).
    let load_repo = JsonFileRepository::new(store_path.clone());
    let mut state_manager = StateManager::new(&load_repo);
    if let Some(err) = state_manager.load_error() {
        warn!(error = %err, "profile store failed to load, starting from an empty store");
    }
    // Read before `state_manager` moves into the reducer thread below: this
    // is the one piece of persisted settings a caller needs before the
    // reducer thread exists to publish anything.
    let initial_hotkey = state_manager.settings().hotkey;
    let initial_cycle_hotkey = state_manager.settings().cycle_hotkey;
    let initial_device_hotkeys = state_manager.settings().device_hotkeys.clone();
    let initial_autostart = state_manager.settings().autostart;
    let initial_widget_visible = state_manager.settings().widget_visible;
    let initial_widget_position = state_manager.settings().widget_position;
    let initial_theme_mode = state_manager.settings().theme_mode;
    let initial_theme_id = state_manager.settings().theme_id;
    let initial_accent_override = state_manager.settings().accent_override;
    let initial_language = state_manager.settings().language;
    let initial_check_for_updates = state_manager.settings().check_for_updates;
    let initial_last_update_check = state_manager.settings().last_update_check;
    let initial_known_update = state_manager.settings().known_update.clone();
    let save_repo = JsonFileRepository::new(store_path);
    let store_files = save_repo.own_files();

    let (cmd_tx, cmd_rx) = unbounded::<CoreCommand>();
    let (ev_tx, ev_rx) = unbounded::<AudioEvent>();
    let (ui_cmd_tx, ui_cmd_rx) = unbounded::<UiCommand>();
    let (snapshot_tx, snapshot_rx) = unbounded::<Snapshot>();
    let (persist_tx, persist_rx) = unbounded::<PersistRequest>();
    let (persist_result_tx, persist_result_rx) = unbounded::<PersistResult>();
    let (shutdown_tx, shutdown_rx) = unbounded::<()>();
    let (flush_ack_tx, flush_ack_rx) = unbounded::<()>();

    let core = core::spawn(cmd_rx, ev_tx).map_err(BackendError::Core)?;
    let startup = core.startup().clone();
    seed_startup_state(&mut state_manager, &startup, &cmd_tx);

    let persistence = thread::Builder::new()
        .name("resonance-persistence".to_owned())
        .spawn(move || persistence_thread_main(save_repo, persist_rx, persist_result_tx))
        .expect("failed to spawn persistence thread");

    let reducer = thread::Builder::new()
        .name("resonance-reducer".to_owned())
        .spawn(move || {
            reducer_thread_main(ReducerChannels {
                state: state_manager,
                ev_rx,
                ui_cmd_rx,
                persist_result_rx,
                shutdown_rx,
                cmd_tx,
                persist_tx,
                snapshot_tx,
                flush_ack_tx,
            })
        })
        .expect("failed to spawn reducer thread");

    Ok(BackendHandles {
        startup,
        ui_cmd_tx,
        snapshot_rx,
        initial_hotkey,
        initial_cycle_hotkey,
        initial_device_hotkeys,
        initial_autostart,
        initial_widget_visible,
        initial_widget_position,
        initial_theme_mode,
        initial_theme_id,
        initial_accent_override,
        initial_language,
        initial_check_for_updates,
        initial_last_update_check,
        initial_known_update,
        store_files,
        core,
        reducer,
        persistence,
        shutdown_tx,
        flush_ack_rx,
    })
}

/// Folds the audio core's bootstrap snapshot into a freshly-built
/// `StateManager`, before it is handed to the reducer thread.
///
/// The core enumerates the render and capture endpoints and reads the current
/// defaults once, during its own bootstrap, and reports the result through
/// `CoreStartup`. It does *not* replay that enumeration as events: the
/// `AudioEvent` stream only carries what changes after the core is armed. So
/// without this step the state manager's live view starts empty and stays
/// empty until the user happens to plug a device in or switch the default —
/// on a fresh launch the read model would report no endpoints at all while
/// the machine has several.
///
/// This runs synchronously, on the caller's thread, before `state` is moved
/// into the reducer thread. Routing it through the event channel instead
/// would leave the reducer's first published `Snapshot` racing the seed for
/// no benefit; here the first snapshot the reducer publishes already has the
/// endpoints in it.
///
/// Live sessions are deliberately not seeded. They are not part of
/// `CoreStartup`: the core hooks each endpoint's existing sessions during the
/// same bootstrap and announces every one of them as a normal
/// `SessionCreated` event, which is already queued on the event channel by
/// the time this runs.
fn seed_startup_state(
    state: &mut StateManager,
    startup: &CoreStartup,
    cmd_tx: &Sender<CoreCommand>,
) {
    state.set_switching_available(startup.switching_available);
    state.set_routing_available(startup.routing_available);

    // Endpoints first: the default handler below records the endpoint's
    // display name into its stored profile by reading the live view, so the
    // endpoint has to be live before the default is applied. Recording
    // devices are seeded the same way; their flow keeps them apart.
    for endpoint in startup.endpoints.iter().chain(&startup.capture_endpoints) {
        let dispatches = state.handle_audio_event(AudioEvent::EndpointAdded {
            id: endpoint.id.clone(),
            friendly_name: endpoint.friendly_name.clone(),
            flow: endpoint.flow,
            state: endpoint.state,
        });
        apply_dispatches(state, dispatches, cmd_tx);
    }

    // Console and communications are only recorded; multimedia goes last
    // because it is the role the reducer restores on, coalescing the three
    // roles Windows reports separately. A role Windows would not report
    // stays unknown: another role's device is never put in its place, which
    // would make a switch look done before it is.
    for (flow, defaults) in [
        (DataFlow::Render, &startup.role_defaults),
        (DataFlow::Capture, &startup.capture_defaults),
    ] {
        for (role, id) in [
            (Role::Console, defaults.console.clone()),
            (Role::Communications, defaults.communications.clone()),
            (Role::Multimedia, defaults.multimedia.clone()),
        ] {
            if let Some(id) = id {
                let dispatches = state.handle_audio_event(AudioEvent::DefaultEndpointChanged {
                    flow,
                    role,
                    id: Some(id),
                });
                apply_dispatches(state, dispatches, cmd_tx);
            }
        }
    }

    debug!(
        endpoints = startup.endpoints.len(),
        capture_endpoints = startup.capture_endpoints.len(),
        default = startup.default_render.as_deref().unwrap_or("<none>"),
        "seeded the state manager from the audio core's bootstrap snapshot"
    );

    // Only now may the device priority rules act: the seeding above is the
    // machine as it already was, not devices arriving one by one. Starting
    // applies each rule that is on once (ADR-0008).
    let dispatches = state.start_priority_rules(Instant::now());
    apply_dispatches(state, dispatches, cmd_tx);
    log_rule_notices(state);
}

/// Persistence thread body: the only thread that ever calls
/// `ProfileRepository::save`.
///
/// Ends when `persist_rx` runs dry after its sender is dropped, which is the
/// reducer thread's doing as it returns from `reducer_thread_main`. Any
/// request already queued at that point is still delivered by `iter()`
/// before the loop ends, so a request sent just before shutdown is not lost.
///
/// Every request is written, in order, even once nobody is left to hear the
/// result: a write queued behind another (an import behind an earlier save)
/// must not be dropped because the reducer stopped listening first.
fn persistence_thread_main<R: ProfileRepository>(
    repo: R,
    persist_rx: Receiver<PersistRequest>,
    result_tx: Sender<PersistResult>,
) {
    for request in persist_rx.iter() {
        let result = match repo.save(&request.0) {
            Ok(()) => {
                debug!("profile store saved");
                PersistResult::Saved
            }
            Err(err) => {
                warn!(error = %err, "profile store save failed");
                PersistResult::Failed(err)
            }
        };
        // The reducer may be gone; the remaining requests are written all
        // the same.
        let _ = result_tx.send(result);
    }
}

/// Everything the reducer thread owns or reads from. Grouped into one struct
/// so `reducer_thread_main` takes one argument instead of eight.
struct ReducerChannels {
    state: StateManager,
    ev_rx: Receiver<AudioEvent>,
    ui_cmd_rx: Receiver<UiCommand>,
    persist_result_rx: Receiver<PersistResult>,
    shutdown_rx: Receiver<()>,
    cmd_tx: Sender<CoreCommand>,
    persist_tx: Sender<PersistRequest>,
    snapshot_tx: Sender<Snapshot>,
    /// Signalled once, after the shutdown flush has been attempted, so a
    /// caller that only holds channel ends can tell the flush finished. Sent
    /// on unconditionally: "the flush attempt is over" is the useful fact,
    /// whether or not anything was actually dirty.
    flush_ack_tx: Sender<()>,
}

/// Reducer thread body: owns the `StateManager`, and is the sole authority on
/// what the audio core is told to do and on what gets persisted.
///
/// Every branch below either changes `state` or reacts to something that
/// already happened; none of them call into COM or touch disk directly. The
/// only I/O this thread performs is sending on channels.
fn reducer_thread_main(mut ch: ReducerChannels) {
    let persist_poll = tick(PERSIST_POLL_INTERVAL);

    // The sessions the core hooked during its bootstrap are already queued.
    // Folding them in first marks every application that is playing as seen,
    // so the startup cleanup below never removes one of them.
    while let Ok(event) = ch.ev_rx.try_recv() {
        handle_audio_event(&mut ch, event);
    }
    let removed = ch.state.prune_at_startup(std::time::SystemTime::now());
    if removed > 0 {
        info!(
            removed,
            days = ch.state.settings().prune_after_days,
            "removed saved levels not seen for a while"
        );
    }
    send_due_persist_request(&mut ch);
    publish_snapshot(&ch.state, &ch.snapshot_tx);

    loop {
        select! {
            recv(ch.ev_rx) -> message => match message {
                Ok(event) => handle_audio_event(&mut ch, event),
                Err(_) => {
                    debug!("audio event channel closed, stopping reducer");
                    break;
                }
            },
            recv(ch.ui_cmd_rx) -> message => match message {
                Ok(command) => {
                    apply_ui_side_effects(&command);
                    let sets_autostart = matches!(command, UiCommand::SetAutostart(_));
                    let autostart = ch.state.settings().autostart;
                    let dispatches = ch.state.handle_ui_command(command);
                    apply_dispatches(&ch.state, dispatches, &ch.cmd_tx);
                    // An import can bring settings with it; the registry
                    // follows the stored choice like any toggle.
                    let now_autostart = ch.state.settings().autostart;
                    if !sets_autostart && now_autostart != autostart {
                        apply_ui_side_effects(&UiCommand::SetAutostart(now_autostart));
                    }
                    // An import or a cleanup is written at once.
                    send_due_persist_request(&mut ch);
                    publish_snapshot(&ch.state, &ch.snapshot_tx);
                }
                Err(_) => {
                    // No UI thread exists yet, so `ui_cmd_tx` may have no
                    // live sender at all; that is expected and not a reason
                    // to stop the reducer (unlike `ev_rx`, whose only sender
                    // is the audio core, which we do care about losing).
                }
            },
            recv(ch.persist_result_rx) -> message => {
                if let Ok(result) = message {
                    // An import waiting for this write may run now.
                    let autostart = ch.state.settings().autostart;
                    let dispatches = ch.state.on_persist_result(result);
                    if !dispatches.is_empty() || ch.state.is_dirty() {
                        apply_dispatches(&ch.state, dispatches, &ch.cmd_tx);
                        let now_autostart = ch.state.settings().autostart;
                        if now_autostart != autostart {
                            apply_ui_side_effects(&UiCommand::SetAutostart(now_autostart));
                        }
                        send_due_persist_request(&mut ch);
                        publish_snapshot(&ch.state, &ch.snapshot_tx);
                    }
                }
            },
            recv(persist_poll) -> _ => {
                send_due_persist_request(&mut ch);
                // The reducer keeps no timer: a priority rule whose cooldown
                // ran out applies again on this tick.
                let revision = ch.state.revision();
                let dispatches = ch.state.on_priority_tick(Instant::now());
                if ch.state.revision() != revision {
                    apply_dispatches(&ch.state, dispatches, &ch.cmd_tx);
                    log_rule_notices(&mut ch.state);
                    publish_snapshot(&ch.state, &ch.snapshot_tx);
                }
            },
            recv(ch.shutdown_rx) -> _ => {
                info!("reducer received shutdown, flushing pending profile writes");
                flush_synchronously(&mut ch.state, &ch.persist_tx, &ch.persist_result_rx);
                let _ = ch.flush_ack_tx.send(());
                break;
            },
        }
    }

    let _ = ch.cmd_tx.send(CoreCommand::Shutdown);
    // `ch.persist_tx` is dropped here, at the end of this function, which is
    // what lets the persistence thread's `persist_rx.iter()` end.
}

/// Folds one audio event into the state and publishes the result.
fn handle_audio_event(ch: &mut ReducerChannels, event: AudioEvent) {
    log_audio_event(&event);
    let dispatches = ch.state.handle_audio_event(event);
    apply_dispatches(&ch.state, dispatches, &ch.cmd_tx);
    log_rule_notices(&mut ch.state);
    publish_snapshot(&ch.state, &ch.snapshot_tx);
}

/// Hands the persistence thread the store once its write is due: when the
/// debounce has elapsed, or at once after an import or a cleanup. The
/// repository rotates the previous document into `.bak` on every write.
fn send_due_persist_request(ch: &mut ReducerChannels) {
    while let Some(request) = ch.state.take_persist_request(Instant::now()) {
        let _ = ch.persist_tx.send(request);
    }
}

/// Performs the side effects a `UiCommand` needs that live outside the state
/// machine, before the command is folded into state.
///
/// Only autostart qualifies today. `StateManager` is deliberately
/// platform-independent, so it records that the user wants autostart on or off
/// but cannot itself touch the registry; that half belongs to the binary.
///
/// This runs *before* `handle_ui_command`, and the command is forwarded there
/// afterwards whether or not this succeeded. Both halves of that are chosen:
///
/// - Attempting the fallible, external half first keeps the warning below
///   adjacent to the command that caused it, and ahead of the `Snapshot` that
///   will publish the new value as though it had taken effect.
/// - Forwarding regardless means a registry failure never silently discards
///   the user's preference. The stored setting stays the record of what was
///   asked for, and the next launch reconciles the registry against it (see
///   `BackendHandles::initial_autostart`), so a transient failure — a locked
///   key, a policy hiccup — repairs itself rather than quietly reverting a
///   toggle the user watched move.
fn apply_ui_side_effects(command: &UiCommand) {
    if let UiCommand::SetAutostart(enabled) = command {
        if let Err(err) = crate::autostart::apply(*enabled) {
            warn!(error = %err, enabled, "could not apply the autostart setting");
        }
    }
}

/// Sends every non-stale dispatch to the audio core, in order, and drops the
/// rest. Staleness is judged against the generation current *right now*, on
/// this thread, which is always at least as new as the generation the
/// dispatches were produced under.
fn apply_dispatches(state: &StateManager, dispatches: Vec<Dispatch>, cmd_tx: &Sender<CoreCommand>) {
    let current = state.current_switch_generation();
    for dispatch in dispatches {
        if dispatch.is_stale(current) {
            debug!(
                generation = dispatch.generation,
                current, "dropping dispatch superseded by a newer endpoint switch"
            );
            continue;
        }
        let _ = cmd_tx.send(dispatch.command);
    }
}

/// Logs what the reducer reported about the rules it enforces. The state
/// crate has no logging dependency, so it queues these for this thread.
fn log_rule_notices(state: &mut StateManager) {
    for notice in state.take_notices() {
        match notice {
            RuleNotice::LockPaused {
                endpoint,
                process,
                instance,
                cooldown,
            } => warn!(
                %endpoint,
                %process,
                %instance,
                cooldown_secs = cooldown.as_secs(),
                "an application keeps moving its locked level; the lock stands aside for a while"
            ),
            RuleNotice::PrioritySwitch { flow, endpoint } => {
                info!(?flow, %endpoint, "device priority: switching the default");
            }
            RuleNotice::PriorityPaused { flow, cooldown } => warn!(
                ?flow,
                cooldown_secs = cooldown.as_secs(),
                "device priority: the default keeps changing; the rule stands aside for a while"
            ),
        }
    }
}

fn publish_snapshot(state: &StateManager, snapshot_tx: &Sender<Snapshot>) {
    let _ = snapshot_tx.send(state.snapshot());
}

/// Drains and applies every persist result already sitting in the channel,
/// so `flush_synchronously`'s own `recv()` cannot be answered by a stale
/// result left over from a periodic write that raced the shutdown signal.
fn drain_persist_results(state: &mut StateManager, persist_result_rx: &Receiver<PersistResult>) {
    while let Ok(result) = persist_result_rx.try_recv() {
        // Commands an import would send are moot at shutdown; its write is
        // still flushed below.
        let _ = state.on_persist_result(result);
    }
}

/// Unconditional, blocking flush used only on the shutdown path.
///
/// Every pending write is handed over in order (a write queued ahead of an
/// import first), then this waits, for at most [`SHUTDOWN_WRITE_WAIT`] in
/// all, until the persistence thread has answered every request it holds —
/// the ones sent before shutdown too, so an import queued behind an earlier
/// save is written and answered before the reducer stops.
fn flush_synchronously(
    state: &mut StateManager,
    persist_tx: &Sender<PersistRequest>,
    persist_result_rx: &Receiver<PersistResult>,
) {
    drain_persist_results(state, persist_result_rx);

    let deadline = Instant::now() + SHUTDOWN_WRITE_WAIT;
    loop {
        // An import that was waiting for a write may have run meanwhile;
        // its own write is handed over on the next turn.
        while let Some(request) = state.flush_persist_request() {
            if persist_tx.send(request).is_err() {
                warn!("persistence thread gone, could not flush pending profile write");
                return;
            }
        }
        if state.persist_in_flight() == 0 {
            return;
        }
        match persist_result_rx.recv_deadline(deadline) {
            Ok(result) => {
                let _ = state.on_persist_result(result);
            }
            Err(_) => {
                warn!(
                    pending = state.persist_in_flight(),
                    "gave up waiting for profile writes at shutdown"
                );
                return;
            }
        }
    }
}

/// Logs one audio event at `debug` for `--run` observability. This runs on
/// the reducer thread, not inside a COM callback, so it is not subject to the
/// "callbacks log at trace only" rule.
fn log_audio_event(event: &AudioEvent) {
    match event {
        AudioEvent::DefaultEndpointChanged { flow, role, id } => {
            debug!(?flow, ?role, id = id.as_deref(), "DefaultEndpointChanged");
        }
        AudioEvent::EndpointStateChanged { id, state, flow } => {
            debug!(%id, ?state, ?flow, "EndpointStateChanged");
        }
        AudioEvent::EndpointAdded {
            id,
            friendly_name,
            flow,
            state,
        } => {
            debug!(%id, %friendly_name, ?flow, ?state, "EndpointAdded");
        }
        AudioEvent::EndpointRemoved(id) => debug!(%id, "EndpointRemoved"),
        AudioEvent::SessionCreated { endpoint, session } => {
            debug!(%endpoint, process = %session.process, instance = %session.instance, "SessionCreated");
        }
        AudioEvent::SessionVolumeChanged {
            instance,
            volume,
            muted,
            own_change,
        } => debug!(%instance, volume, muted, own_change, "SessionVolumeChanged"),
        AudioEvent::SessionVolumeRead {
            instance,
            volume,
            muted,
        } => debug!(%instance, volume, muted, "SessionVolumeRead"),
        AudioEvent::ProcessRouteResult {
            pid,
            process,
            endpoint,
            request,
            applied,
        } => debug!(
            pid,
            %process,
            endpoint = endpoint.as_deref().unwrap_or("<default>"),
            request,
            applied,
            "ProcessRouteResult"
        ),
        AudioEvent::SessionStateChanged { instance, state } => {
            debug!(%instance, ?state, "SessionStateChanged");
        }
        AudioEvent::SessionDisconnected { instance, reason } => {
            debug!(%instance, ?reason, "SessionDisconnected");
        }
        AudioEvent::CoreError(err) => warn!(error = %describe_core_error(err), "CoreError"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use resonance_state::ProfileStore;
    use std::sync::{Arc, Mutex};

    /// A repository that takes its time and remembers what it wrote.
    struct SlowRepository {
        written: Arc<Mutex<Vec<u32>>>,
    }

    impl ProfileRepository for SlowRepository {
        fn load(&self) -> Result<ProfileStore, RepoError> {
            Ok(ProfileStore::default())
        }

        fn save(&self, store: &ProfileStore) -> Result<(), RepoError> {
            thread::sleep(Duration::from_millis(30));
            self.written
                .lock()
                .unwrap()
                .push(store.settings.prune_after_days);
            Ok(())
        }
    }

    fn request(marker: u32) -> PersistRequest {
        let mut store = ProfileStore::default();
        store.settings.prune_after_days = marker;
        PersistRequest(Arc::new(store))
    }

    /// The reducer stopping to listen must not cost a write still queued:
    /// an import behind an earlier save is written all the same, in order.
    #[test]
    fn every_queued_write_is_made_after_the_reducer_stops_listening() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let repo = SlowRepository {
            written: Arc::clone(&written),
        };
        let (persist_tx, persist_rx) = unbounded();
        let (result_tx, result_rx) = unbounded();
        let writer = thread::spawn(move || persistence_thread_main(repo, persist_rx, result_tx));

        persist_tx.send(request(10)).unwrap();
        persist_tx.send(request(20)).unwrap();
        drop(result_rx);
        drop(persist_tx);
        writer.join().unwrap();

        assert_eq!(*written.lock().unwrap(), vec![10, 20]);
    }

    /// Shutdown waits for the writes handed out before it, not only its own.
    #[test]
    fn shutdown_waits_for_writes_already_in_flight() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let repo = SlowRepository {
            written: Arc::clone(&written),
        };
        let (persist_tx, persist_rx) = unbounded();
        let (result_tx, result_rx) = unbounded();
        let writer = thread::spawn(move || persistence_thread_main(repo, persist_rx, result_tx));

        let mut state = StateManager::from_store(ProfileStore::default());
        state.handle_ui_command(UiCommand::SetPruneAfterDays(30));
        let first = state.flush_persist_request().unwrap();
        persist_tx.send(first).unwrap();
        state.handle_ui_command(UiCommand::SetPruneAfterDays(60));

        flush_synchronously(&mut state, &persist_tx, &result_rx);

        assert_eq!(state.persist_in_flight(), 0);
        assert_eq!(*written.lock().unwrap(), vec![30, 60]);
        drop(persist_tx);
        writer.join().unwrap();
    }
}
