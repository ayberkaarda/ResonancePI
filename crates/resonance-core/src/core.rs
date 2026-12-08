//! COM-backed audio core.
//!
//! Everything in this module runs on one dedicated thread named
//! `resonance-audio-core`, which initialises COM as a multi-threaded apartment
//! (MTA). Every COM interface pointer created here is created, used and
//! released on that thread; none of them ever crosses a channel or a thread
//! boundary. The only things that leave the thread are owned values
//! (`EndpointView`, `EndpointId`, `AudioEvent`).
//!
//! Device and session notifications are delivered by the audio service on its
//! own MTA worker threads. Every notification sink therefore holds nothing but
//! owned data and a cloned channel sender: it never calls a COM method and
//! returns immediately after enqueueing. The one lock a sink takes is the
//! session sink's [`SessionEventGate`], held only to queue or send one event.
//!
//! Two callbacks cannot finish their work on their own, because finishing it
//! would mean calling into COM: `IAudioSessionNotification::OnSessionCreated`,
//! which is handed a live COM object rather than plain data, and
//! `IMMNotificationClient::OnDeviceAdded`, which is handed only a device id but
//! must produce an event carrying the device's display name. Both take the
//! cheapest possible step — an AddRef in the first case, a string copy in the
//! second — and forward the result over an internal channel to the core thread,
//! which does every COM call. That channel is deliberately private to this
//! module: it carries a Windows type and must not appear in `messages`, which
//! stays platform-independent.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{bounded, select, unbounded, Receiver, Sender};
use tracing::{debug, info, trace, warn};

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::Foundation::{CloseHandle, HANDLE, S_OK};
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eMultimedia, eRender, AudioSessionDisconnectReason,
    AudioSessionState, AudioSessionStateActive, AudioSessionStateExpired,
    DisconnectReasonDeviceRemoval, DisconnectReasonExclusiveModeOverride,
    DisconnectReasonFormatChanged, DisconnectReasonServerShutdown,
    DisconnectReasonSessionDisconnected, DisconnectReasonSessionLogoff, EDataFlow, ERole,
    IAudioSessionControl, IAudioSessionControl2, IAudioSessionEvents, IAudioSessionEvents_Impl,
    IAudioSessionManager2, IAudioSessionNotification, IAudioSessionNotification_Impl, IMMDevice,
    IMMDeviceEnumerator, IMMEndpoint, IMMNotificationClient, IMMNotificationClient_Impl,
    ISimpleAudioVolume, MMDeviceEnumerator, DEVICE_STATE, DEVICE_STATE_ACTIVE,
    DEVICE_STATE_DISABLED, DEVICE_STATE_NOTPRESENT, DEVICE_STATE_UNPLUGGED,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
use windows::Win32::System::Com::{
    CoCreateGuid, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows_core::{
    implement, Error as ComError, Interface, Ref, Result as ComResult, BOOL, GUID, PCWSTR, PWSTR,
};

#[cfg(feature = "app-routing")]
use crate::app_routing::AppRouter;
use crate::messages::{
    AudioEvent, CoreCommand, CoreError, DataFlow, DisconnectReason, EndpointId, EndpointState,
    EndpointView, ProcessKey, Role, RoleDefaults, RoleSet, SessionInfo, SessionInstanceId,
    SessionState,
};
#[cfg(feature = "switching")]
use crate::policy_config::PolicyConfig;

/// Upper bound for a process image path, in UTF-16 code units.
///
/// `QueryFullProcessImageNameW` can return an extended-length path, which is
/// capped at 32767 characters; this buffer is generous enough for every real
/// executable path while staying small enough to live on the stack.
const IMAGE_PATH_CAPACITY: usize = 1024;

/// Process-wide GUID that tags every volume/mute write Resonance makes itself.
///
/// `ISimpleAudioVolume::SetMasterVolume`/`SetMute` echo back through
/// `IAudioSessionEvents::OnSimpleVolumeChanged`; comparing the event context
/// against this GUID is what separates "the user moved a slider" from "we just
/// restored a profile".
static EVENT_CONTEXT: OnceLock<GUID> = OnceLock::new();

/// Generate the process-wide event context once, on the core thread.
///
/// Idempotent: a second call returns the GUID produced by the first.
fn init_event_context() -> Result<GUID, CoreError> {
    if let Some(existing) = EVENT_CONTEXT.get() {
        return Ok(*existing);
    }
    // SAFETY: `CoCreateGuid` takes no arguments and writes into a stack slot
    // owned by the wrapper. It has no apartment requirement, so it is safe to
    // call here on the audio core thread right after CoInitializeEx.
    let guid = unsafe { CoCreateGuid() }
        .map_err(|e| CoreError::ComInitFailed(format!("CoCreateGuid failed: {e}")))?;
    Ok(*EVENT_CONTEXT.get_or_init(|| guid))
}

/// Result of the one-shot bootstrap performed by the core thread: the world as
/// it looked the moment notifications were armed. Owned data only.
#[derive(Debug, Clone)]
pub struct CoreStartup {
    /// Active render endpoints, in enumeration order.
    pub endpoints: Vec<EndpointView>,
    /// Active capture endpoints, in enumeration order. Empty when they could
    /// not be listed; playback goes on without them.
    pub capture_endpoints: Vec<EndpointView>,
    /// Default render endpoint for the console role, if one exists.
    pub default_render: Option<EndpointId>,
    /// Default render endpoint for each role, as far as Windows reports one.
    pub role_defaults: RoleDefaults,
    /// Default capture endpoint for each role, as far as Windows reports one.
    pub capture_defaults: RoleDefaults,
    /// Whether `CoreCommand::SetDefaultEndpoint` can take effect: the
    /// `switching` feature is compiled in and its startup check succeeded.
    pub switching_available: bool,
    /// Whether `CoreCommand::SetProcessEndpoint` can take effect: the
    /// `app-routing` feature is compiled in and Windows answered its startup
    /// probe.
    pub routing_available: bool,
}

/// Handle to the running audio core thread.
pub struct CoreThread {
    startup: CoreStartup,
    join: Option<JoinHandle<()>>,
}

impl CoreThread {
    /// The endpoint list captured during bootstrap.
    pub fn startup(&self) -> &CoreStartup {
        &self.startup
    }

    /// Wait for the core thread to finish. It stops on `CoreCommand::Shutdown`
    /// or when the command channel is closed.
    pub fn join(mut self) {
        if let Some(handle) = self.join.take() {
            if handle.join().is_err() {
                warn!("audio core thread panicked");
            }
        }
    }
}

/// Start the audio core thread and block until it has initialised COM,
/// enumerated the active render and capture endpoints and registered for
/// device notifications.
///
/// Returns the initial endpoint snapshot, or the error that stopped the core
/// from starting.
pub fn spawn(
    cmd_rx: Receiver<CoreCommand>,
    ev_tx: Sender<AudioEvent>,
) -> Result<CoreThread, CoreError> {
    let (init_tx, init_rx) = bounded::<Result<CoreStartup, CoreError>>(1);

    let join = thread::Builder::new()
        .name("resonance-audio-core".to_owned())
        .spawn(move || core_thread_main(cmd_rx, ev_tx, init_tx))
        .map_err(|e| CoreError::Other(format!("failed to spawn audio core thread: {e}")))?;

    match init_rx.recv() {
        Ok(Ok(startup)) => Ok(CoreThread {
            startup,
            join: Some(join),
        }),
        Ok(Err(err)) => {
            let _ = join.join();
            Err(err)
        }
        Err(_) => Err(CoreError::Other(
            "audio core thread exited before reporting initialisation".to_owned(),
        )),
    }
}

fn core_thread_main(
    cmd_rx: Receiver<CoreCommand>,
    ev_tx: Sender<AudioEvent>,
    init_tx: Sender<Result<CoreStartup, CoreError>>,
) {
    // Declared before `core` so that it is dropped *after* it: every COM
    // pointer must be released before CoUninitialize runs.
    let _com = match ComGuard::initialize_mta() {
        Ok(guard) => guard,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    if let Err(err) = init_event_context() {
        let _ = init_tx.send(Err(err));
        return;
    }

    // Internal, Windows-typed handoff channel: the callbacks that cannot
    // complete without calling into COM post what little they are given here,
    // and the loop below finishes the job on this thread.
    let (raw_tx, raw_rx) = unbounded::<RawCoreEvent>();

    let mut core = match AudioCore::new(ev_tx, raw_tx) {
        Ok(core) => core,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    let startup = match core.bootstrap_snapshot() {
        Ok(snapshot) => snapshot,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };

    info!(
        endpoints = startup.endpoints.len(),
        sessions = core.session_count(),
        "audio core ready (MTA, endpoint and session notifications registered)"
    );
    let _ = init_tx.send(Ok(startup));

    loop {
        select! {
            recv(cmd_rx) -> message => match message {
                Ok(CoreCommand::Shutdown) => {
                    debug!("core received Shutdown");
                    break;
                }
                Ok(other) => core.handle(other),
                Err(_) => {
                    debug!("command channel closed, stopping audio core");
                    break;
                }
            },
            recv(raw_rx) -> message => match message {
                Ok(RawCoreEvent::SessionCreated { endpoint, control }) => {
                    core.on_session_created(&endpoint, control.0);
                }
                Ok(RawCoreEvent::DeviceAdded { id }) => {
                    core.on_device_added(id);
                }
                Ok(RawCoreEvent::DeviceStateChanged { id, state }) => {
                    core.on_device_state_changed(id, state);
                }
                Ok(RawCoreEvent::DeviceRemoved { id }) => {
                    core.on_device_removed(id);
                }
                Ok(RawCoreEvent::SessionEnded { instance }) => {
                    core.on_session_ended(&instance);
                }
                Err(_) => {
                    // Unreachable in practice: `core` owns a sender for this
                    // channel, so it cannot disconnect while the loop runs.
                    warn!("internal handoff channel closed, stopping audio core");
                    break;
                }
            },
        }
    }

    // `core` drops here, on the thread that created its COM pointers: the
    // notification callback is unregistered and the enumerator released before
    // `_com` runs CoUninitialize.
    drop(core);
}

/// RAII guard around `CoInitializeEx`/`CoUninitialize`.
///
/// Deliberately neither `Send` nor `Sync` (it holds a raw marker and COM
/// apartment state is per-thread): it must be dropped on the very thread that
/// initialised the apartment.
struct ComGuard {
    _not_send: std::marker::PhantomData<*const ()>,
}

impl ComGuard {
    fn initialize_mta() -> Result<Self, CoreError> {
        // SAFETY: called exactly once, at the top of the dedicated audio core
        // thread, before any other COM call on it. `CoInitializeEx` takes no
        // pointer we own (`None` for the reserved parameter). It returns an
        // HRESULT rather than a Result; S_FALSE (already initialised on this
        // thread with the same apartment model) is a success code and is
        // accepted by `.ok()`. RPC_E_CHANGED_MODE would mean this thread is
        // already an STA, which is a hard error for the audio core.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        hr.ok().map_err(|e: ComError| {
            CoreError::ComInitFailed(format!("CoInitializeEx(COINIT_MULTITHREADED) failed: {e}"))
        })?;
        debug!("COM initialised as MTA on the audio core thread");
        Ok(Self {
            _not_send: std::marker::PhantomData,
        })
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: balances the `CoInitializeEx` performed by
        // `initialize_mta()` on this same thread. The guard is not `Send`, so
        // it cannot be dropped anywhere else, and every COM pointer owned by
        // the core has already been released by the time this runs (drop
        // order: `AudioCore` first, guard last).
        unsafe { CoUninitialize() };
        debug!("COM uninitialised on the audio core thread");
    }
}

/// Owns the COM state of the core thread.
struct AudioCore {
    enumerator: IMMDeviceEnumerator,
    /// Keeps the notification sink alive for as long as it is registered.
    notify: IMMNotificationClient,
    /// One hook per active endpoint, playback and recording alike. Profiles
    /// are per endpoint and sessions live on non-default devices too, so
    /// every active endpoint gets its own session manager.
    endpoints: HashMap<EndpointId, EndpointHook>,
    /// Outbound, platform-independent event channel.
    ev_tx: Sender<AudioEvent>,
    /// Internal handoff channel handed to every notification sink that cannot
    /// finish its own work without a COM call.
    raw_tx: Sender<RawCoreEvent>,
    /// Default endpoint switching, when it is both compiled in and available on
    /// this machine.
    ///
    /// `None` means the startup check could not create the undocumented
    /// `PolicyConfigClient`; the core then runs in "profiles only" mode, where
    /// switching requests are logged and dropped instead of failing.
    #[cfg(feature = "switching")]
    policy: Option<PolicyConfig>,
    /// Per-application output routing, when it is both compiled in and
    /// available on this machine (ADR-0006). `None` means the startup probe
    /// could not obtain the audio policy factory; routing requests are then
    /// logged and dropped.
    #[cfg(feature = "app-routing")]
    router: Option<AppRouter>,
}

impl AudioCore {
    fn new(ev_tx: Sender<AudioEvent>, raw_tx: Sender<RawCoreEvent>) -> Result<Self, CoreError> {
        // SAFETY: runs on the audio core thread, after CoInitializeEx has put
        // it into the MTA. `MMDeviceEnumerator` is a static CLSID constant, so
        // the pointer passed in is valid for the duration of the call; no
        // aggregation (`None`). The returned interface is owned by this struct
        // and never leaves this thread.
        let enumerator: IMMDeviceEnumerator = unsafe {
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        }
        .map_err(|e| {
            CoreError::ComInitFailed(format!("CoCreateInstance(MMDeviceEnumerator) failed: {e}"))
        })?;

        let notify: IMMNotificationClient = DeviceNotifySink {
            tx: ev_tx.clone(),
            raw_tx: raw_tx.clone(),
        }
        .into();

        // SAFETY: runs on the audio core thread. `notify` is kept alive in the
        // returned struct for at least as long as the registration (it is
        // unregistered in `Drop` before the field is released), which is what
        // the audio service requires of a notification client.
        unsafe { enumerator.RegisterEndpointNotificationCallback(&notify) }.map_err(|e| {
            CoreError::ComInitFailed(format!("RegisterEndpointNotificationCallback failed: {e}"))
        })?;

        Ok(Self {
            enumerator,
            notify,
            endpoints: HashMap::new(),
            ev_tx,
            raw_tx,
            #[cfg(feature = "switching")]
            policy: probe_policy_config(),
            #[cfg(feature = "app-routing")]
            router: probe_app_router(),
        })
    }

    fn bootstrap_snapshot(&mut self) -> Result<CoreStartup, CoreError> {
        let endpoints = self.active_endpoints(eRender)?;
        // Recording devices are an addition to playback, not a condition
        // for it: a machine whose capture endpoints cannot be listed still
        // gets its outputs managed.
        let capture_endpoints = self.active_endpoints(eCapture).unwrap_or_else(|err| {
            warn!(error = ?err, "could not list the recording devices, continuing without them");
            Vec::new()
        });
        let role_defaults = self.role_defaults(eRender);
        let capture_defaults = self.role_defaults(eCapture);
        let default_render = role_defaults.console.clone();
        #[cfg(feature = "switching")]
        let switching_available = self.policy.is_some();
        #[cfg(not(feature = "switching"))]
        let switching_available = false;
        #[cfg(feature = "app-routing")]
        let routing_available = self.router.is_some();
        #[cfg(not(feature = "app-routing"))]
        let routing_available = false;

        Ok(CoreStartup {
            endpoints,
            capture_endpoints,
            default_render,
            role_defaults,
            capture_defaults,
            switching_available,
            routing_available,
        })
    }

    /// Number of sessions currently hooked across all endpoints.
    fn session_count(&self) -> usize {
        self.endpoints
            .values()
            .map(|hook| hook.sessions.len())
            .sum()
    }

    #[inline]
    fn emit(&self, event: AudioEvent) {
        let _ = self.ev_tx.send(event);
    }

    /// The default endpoint of `flow` for each of the three roles.
    fn role_defaults(&self, flow: EDataFlow) -> RoleDefaults {
        RoleDefaults {
            console: self.default_endpoint(flow, eConsole),
            multimedia: self.default_endpoint(flow, eMultimedia),
            communications: self.default_endpoint(flow, eCommunications),
        }
    }

    /// Lists the active endpoints of `flow` and hooks the sessions of each.
    fn active_endpoints(&mut self, flow: EDataFlow) -> Result<Vec<EndpointView>, CoreError> {
        let Some(expected) = data_flow(flow) else {
            return Err(CoreError::DeviceEnumerationFailed(format!(
                "no endpoints of flow {} are listed",
                flow.0
            )));
        };
        // SAFETY: runs on the audio core thread that owns `self.enumerator`.
        // The returned collection is a COM object owned by this scope.
        let collection = unsafe {
            self.enumerator
                .EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)
        }
        .map_err(|e| {
            CoreError::DeviceEnumerationFailed(format!(
                "EnumAudioEndpoints({expected:?}) failed: {e}"
            ))
        })?;

        // SAFETY: `collection` is a live interface pointer owned by this scope
        // and used only on this thread.
        let count = unsafe { collection.GetCount() }.map_err(|e| {
            CoreError::DeviceEnumerationFailed(format!("IMMDeviceCollection::GetCount failed: {e}"))
        })?;

        let mut endpoints = Vec::with_capacity(count as usize);
        for index in 0..count {
            // SAFETY: `index` is below the count just read from the same
            // collection, which is alive for this whole loop.
            let device = match unsafe { collection.Item(index) } {
                Ok(device) => device,
                Err(e) => {
                    warn!(index, error = %e, "IMMDeviceCollection::Item failed, skipping endpoint");
                    continue;
                }
            };
            match endpoint_view(&device, expected) {
                Ok(view) => {
                    self.hook_endpoint(&device, &view.id);
                    endpoints.push(view);
                }
                Err(err) => {
                    warn!(index, error = ?err, "could not describe endpoint, skipping it");
                }
            }
        }

        Ok(endpoints)
    }

    /// Attach an `IAudioSessionManager2` to one endpoint, playback or
    /// recording, arm session notifications on it and hook every session that
    /// already exists.
    ///
    /// Failures are logged and skipped: one endpoint that refuses to activate a
    /// session manager must not take the whole core down.
    fn hook_endpoint(&mut self, device: &IMMDevice, endpoint: &EndpointId) {
        if self.endpoints.contains_key(endpoint) {
            return;
        }

        // SAFETY: runs on the audio core thread that owns `device`. The CLSCTX
        // is a plain flag and `None` means "no activation parameters"; the
        // returned manager is owned by the `EndpointHook` built below and never
        // leaves this thread.
        let activated = unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) };
        let manager = match activated {
            Ok(manager) => manager,
            Err(e) => {
                warn!(%endpoint, error = %e, "IMMDevice::Activate(IAudioSessionManager2) failed, endpoint has no session support");
                return;
            }
        };

        let notifier: IAudioSessionNotification = SessionNotifier {
            endpoint: endpoint.clone(),
            tx: self.raw_tx.clone(),
        }
        .into();

        // SAFETY: runs on the audio core thread. `notifier` is kept alive by
        // the `EndpointHook` for as long as the registration lasts; the hook's
        // `Drop` unregisters before releasing it.
        if let Err(e) = unsafe { manager.RegisterSessionNotification(&notifier) } {
            warn!(%endpoint, error = %e, "RegisterSessionNotification failed, no session events for this endpoint");
            return;
        }

        let hook = EndpointHook {
            endpoint: endpoint.clone(),
            manager,
            notifier,
            sessions: HashMap::new(),
        };

        // The session enumeration API discards new-session notifications until
        // the existing list has been retrieved once, and retrieving the list
        // means calling `GetCount` on the enumerator, not merely obtaining it.
        // Skipping this leaves `OnSessionCreated` permanently silent.
        let existing = hook.enumerate_sessions();

        self.endpoints.insert(endpoint.clone(), hook);
        debug!(%endpoint, existing = existing.len(), "session notifications armed");

        for control in existing {
            self.on_session_created(endpoint, control);
        }
    }

    /// Do the real work for a session that either already existed or was just
    /// announced by `OnSessionCreated`. Always runs on the core thread.
    fn on_session_created(&mut self, endpoint: &EndpointId, control: IAudioSessionControl) {
        if !self.endpoints.contains_key(endpoint) {
            trace!(%endpoint, "session announced for an endpoint that is not hooked, ignoring");
            return;
        }
        match hook_session(endpoint, control, &self.ev_tx, &self.raw_tx) {
            Ok(Some((info, handle))) => {
                let Some(hook) = self.endpoints.get_mut(endpoint) else {
                    return;
                };
                if hook.sessions.contains_key(&info.instance) {
                    // Already hooked (duplicate notification, or a resync that
                    // raced a live notification). `handle` drops here and
                    // unregisters its own sink.
                    trace!(%endpoint, instance = %info.instance, "session already hooked, dropping duplicate");
                    return;
                }
                debug!(%endpoint, process = %info.process, instance = %info.instance, volume = info.volume, muted = info.muted, "session hooked");
                let instance = info.instance.clone();
                announce_session(&self.ev_tx, info, &handle);
                hook.sessions.insert(instance, handle);
            }
            Ok(None) => {}
            Err(err) => {
                warn!(%endpoint, error = ?err, "could not hook a session");
            }
        }
    }

    /// A session expired or was disconnected: release its handle, which
    /// unregisters its event sink, so a recorder started and closed over and
    /// over does not leave a handle behind each time. The reducer has its own
    /// copy of the news from the sink.
    fn on_session_ended(&mut self, instance: &SessionInstanceId) {
        for hook in self.endpoints.values_mut() {
            if hook.sessions.remove(instance).is_some() {
                debug!(endpoint = %hook.endpoint, %instance, "ended session released");
                return;
            }
        }
    }

    /// Finish the work `OnDeviceAdded` could not do itself.
    ///
    /// That callback is handed a device id and nothing else, and is not allowed
    /// to call into COM to learn more. Turning the id back into a device and
    /// reading its display name therefore happens here, on the core thread, so
    /// the event that leaves carries a name a user recognises instead of the
    /// GUID-shaped id.
    fn on_device_added(&mut self, id: EndpointId) {
        // A device can be gone again by the time this lookup runs, and a
        // property store read can fail transiently. Neither is worth dropping
        // the event over — an endpoint listed under its id is still an endpoint
        // the user can select — and the failure is logged where it happens.
        let device = self.lookup_device(&id);
        let friendly_name = device
            .as_ref()
            .and_then(|device| {
                friendly_name(device)
                    .inspect_err(
                        |err| warn!(%id, error = ?err, "could not read the endpoint display name"),
                    )
                    .ok()
            })
            .unwrap_or_else(|| id.clone());
        let flow = device.as_ref().and_then(device_flow);
        // A device that is gone again, or whose state cannot be read, is not
        // taken for one that is connected.
        let state = device
            .as_ref()
            .and_then(device_state)
            .unwrap_or(EndpointState::NotPresent);
        debug!(%id, %friendly_name, ?flow, ?state, "endpoint added");
        self.emit(AudioEvent::EndpointAdded {
            id: id.clone(),
            friendly_name,
            flow,
            state,
        });
        // Announced first, so the sessions the hook finds arrive after the
        // endpoint they play on. A device whose flow is unknown is not
        // hooked: its sessions could not be told apart from the others.
        if let Some(device) = device {
            if flow.is_some() && state == EndpointState::Active {
                self.hook_endpoint(&device, &id);
            }
        }
    }

    /// Finish the work `OnDeviceStateChanged` could not do itself: tell a
    /// playback device from a recording one. A device of known flow that
    /// becomes active gets its sessions hooked (one plugged in after startup
    /// would otherwise never report a session), and one that stops being
    /// active gives its hook up, so it is hooked afresh when it returns.
    fn on_device_state_changed(&mut self, id: EndpointId, state: EndpointState) {
        let device = self.lookup_device(&id);
        let flow = device.as_ref().and_then(device_flow);
        self.emit(AudioEvent::EndpointStateChanged {
            id: id.clone(),
            state,
            flow,
        });
        if state != EndpointState::Active {
            self.release_hook(&id);
        } else if let (Some(device), Some(_)) = (device, flow) {
            self.hook_endpoint(&device, &id);
        }
    }

    /// A device went away: release its session hook, then report it.
    fn on_device_removed(&mut self, id: EndpointId) {
        self.release_hook(&id);
        self.emit(AudioEvent::EndpointRemoved(id));
    }

    /// Releases an endpoint's session hook and reports each of its sessions
    /// as disconnected: with their sinks unregistered, no disconnect of their
    /// own would ever arrive, and the reducer would keep rows nothing backs.
    fn release_hook(&mut self, id: &EndpointId) {
        let Some(hook) = self.endpoints.remove(id) else {
            return;
        };
        let mut instances: Vec<SessionInstanceId> = hook.sessions.keys().cloned().collect();
        instances.sort();
        drop(hook);
        debug!(%id, sessions = instances.len(), "session hook released");
        for instance in instances {
            self.emit(AudioEvent::SessionDisconnected {
                instance,
                reason: DisconnectReason::DeviceRemoval,
            });
        }
    }

    /// Look one endpoint up by id. `None` means the device could not be
    /// reached; that is logged here.
    fn lookup_device(&self, id: &EndpointId) -> Option<IMMDevice> {
        let wide = wide_nul(id);
        // SAFETY: runs on the audio core thread that owns `self.enumerator`.
        // `wide` is a NUL-terminated wide copy of `id` that outlives the call,
        // and the device returned is owned by the caller.
        unsafe { self.enumerator.GetDevice(PCWSTR(wide.as_ptr())) }
            .inspect_err(|e| warn!(%id, error = %e, "IMMDeviceEnumerator::GetDevice failed"))
            .ok()
    }

    /// Re-enumerate one endpoint: hook sessions that appeared while we were not
    /// listening and re-announce the ones already known with their current
    /// volume, so a consumer that missed events can rebuild its picture.
    fn resync_endpoint(&mut self, endpoint: &EndpointId) {
        let Some(hook) = self.endpoints.get(endpoint) else {
            warn!(%endpoint, "ResyncEndpoint for an endpoint that is not hooked");
            return;
        };

        // Both COM reads happen while the immutable borrow of the registry is
        // alive; the results are owned, so the borrow ends before anything is
        // inserted back into it below.
        let readings: Vec<(SessionInstanceId, ComResult<(f32, bool)>)> = hook
            .sessions
            .iter()
            .map(|(instance, handle)| (instance.clone(), handle.read_volume()))
            .collect();
        let controls = hook.enumerate_sessions();

        for (instance, reading) in readings {
            match reading {
                Ok((volume, muted)) => self.emit(AudioEvent::SessionVolumeRead {
                    instance,
                    volume,
                    muted,
                }),
                Err(e) => {
                    warn!(%endpoint, %instance, error = %e, "could not read session volume during resync");
                }
            }
        }

        for control in controls {
            self.on_session_created(endpoint, control);
        }
    }

    /// Apply a volume/mute pair to one hooked session, tagged with
    /// `EVENT_CONTEXT` so the echo comes back marked as our own change.
    fn apply_session_volume(&self, instance: &SessionInstanceId, volume: f32, muted: bool) {
        let Some(handle) = self
            .endpoints
            .values()
            .find_map(|hook| hook.sessions.get(instance))
        else {
            debug!(%instance, "ApplySessionVolume for an unknown session, ignoring");
            return;
        };
        if let Err(e) = handle.apply(volume, muted) {
            warn!(%instance, error = %e, "ApplySessionVolume failed");
        }
    }

    fn default_endpoint(&self, flow: EDataFlow, role: ERole) -> Option<EndpointId> {
        // SAFETY: runs on the audio core thread that owns `self.enumerator`.
        // A missing default device is reported as an error HRESULT rather than
        // a null pointer, and is handled below.
        let device = match unsafe { self.enumerator.GetDefaultAudioEndpoint(flow, role) } {
            Ok(device) => device,
            Err(e) => {
                debug!(error = %e, flow = flow.0, role = role.0, "no default endpoint for a role");
                return None;
            }
        };
        match device_id(&device) {
            Ok(id) => Some(id),
            Err(err) => {
                warn!(error = ?err, flow = flow.0, "could not read the id of a default endpoint");
                None
            }
        }
    }

    /// Make `id` the default endpoint of its own flow for the selected roles.
    /// `IPolicyConfig` takes a device id, and a device id names one flow, so
    /// the same call makes a playback device the default output and a
    /// recording device the default input.
    ///
    /// Switching is unsupported API, so every failure short of a panic is a log
    /// line: a machine where `IPolicyConfig` is missing still records and
    /// restores profiles, it just cannot change the default device itself.
    #[cfg(feature = "switching")]
    fn set_default_endpoint(&self, id: &EndpointId, roles: RoleSet) {
        let Some(policy) = self.policy.as_ref() else {
            warn!(%id, "SetDefaultEndpoint ignored: switching unavailable (IPolicyConfig unsupported on this system)");
            return;
        };
        match policy.set_default(id, roles) {
            Ok(()) => debug!(%id, ?roles, "default endpoint switch requested"),
            Err(e) => warn!(%id, ?roles, error = %e, "SetDefaultEndpoint failed"),
        }
    }

    /// Without the `switching` feature the core has no way to change the default
    /// endpoint, so the request is logged and dropped.
    #[cfg(not(feature = "switching"))]
    fn set_default_endpoint(&self, id: &EndpointId, _roles: RoleSet) {
        warn!(%id, "SetDefaultEndpoint ignored: built without the `switching` feature");
    }

    /// Make `endpoint` the output `pid` plays on, or with `None` remove the
    /// override. Like switching, routing is unsupported API: a failure is a
    /// log line, and the process keeps playing where it was.
    ///
    /// The pid is checked first: it must still hold a live session of
    /// `process` and, when its image can be read, run that executable. A pid
    /// reused by another program is never written for. The outcome goes back
    /// to the reducer either way.
    fn route_process(
        &self,
        pid: u32,
        process: ProcessKey,
        endpoint: Option<EndpointId>,
        request: u64,
    ) {
        // The handle is held through both role writes: while it is open,
        // Windows cannot give the pid to another process.
        let applied = match self.checked_process(pid, &process) {
            Some(_held) => self.write_route(pid, &process, endpoint.as_ref()),
            None => {
                warn!(pid, %process, "per-app output not written: the pid no longer holds a live session of that program");
                false
            }
        };
        self.emit(AudioEvent::ProcessRouteResult {
            pid,
            process,
            endpoint,
            request,
            applied,
        });
    }

    /// Opens `pid` if it is still the process whose session of `process` was
    /// hooked: the session has not expired, the process is running, its
    /// creation time is the one recorded when the session was hooked, and,
    /// where its image can be read, it runs `process`. The handle keeps the
    /// pid from being reused for as long as it is held.
    fn checked_process(&self, pid: u32, process: &ProcessKey) -> Option<ProcessHandle> {
        if pid == 0 {
            return None;
        }
        let created = self
            .endpoints
            .values()
            .flat_map(|hook| hook.sessions.values())
            .filter(|handle| handle.pid == pid && &handle.process == process)
            .filter(|handle| !handle.is_expired())
            .find_map(|handle| handle.created)?;
        let handle = ProcessHandle::open(pid)?;
        let same = handle.is_running()
            && handle.creation_time() == Some(created)
            && handle.image_name().is_none_or(|name| *name == **process);
        same.then_some(handle)
    }

    #[cfg(feature = "app-routing")]
    fn write_route(&self, pid: u32, process: &ProcessKey, endpoint: Option<&EndpointId>) -> bool {
        let Some(router) = self.router.as_ref() else {
            warn!(pid, %process, "per-app routing ignored: unavailable on this system");
            return false;
        };
        let result = match endpoint {
            Some(endpoint) => router.set_process_endpoint(pid, endpoint),
            None => router.clear_process_endpoint(pid),
        };
        match result {
            Ok(()) => {
                debug!(pid, %process, endpoint = endpoint.map(|id| &**id), "per-app output written");
                true
            }
            Err(e) => {
                warn!(pid, %process, endpoint = endpoint.map(|id| &**id), error = %e, "per-app output could not be written");
                false
            }
        }
    }

    /// Without the `app-routing` feature the request is logged and refused.
    #[cfg(not(feature = "app-routing"))]
    fn write_route(&self, pid: u32, process: &ProcessKey, endpoint: Option<&EndpointId>) -> bool {
        warn!(
            pid,
            %process,
            endpoint = endpoint.map(|id| &**id),
            "per-app routing ignored: built without the `app-routing` feature"
        );
        false
    }

    fn handle(&mut self, command: CoreCommand) {
        match command {
            CoreCommand::Shutdown => {}
            CoreCommand::ApplySessionVolume {
                instance,
                volume,
                muted,
            } => self.apply_session_volume(&instance, volume, muted),
            CoreCommand::SetDefaultEndpoint { id, roles } => self.set_default_endpoint(&id, roles),
            CoreCommand::ResyncEndpoint(id) => self.resync_endpoint(&id),
            CoreCommand::SetProcessEndpoint {
                pid,
                process,
                endpoint,
                request,
            } => self.route_process(pid, process, Some(endpoint), request),
            CoreCommand::ClearProcessEndpoint {
                pid,
                process,
                request,
            } => self.route_process(pid, process, None, request),
        }
    }
}

/// Startup smoke check for default endpoint switching.
///
/// Creating the undocumented `PolicyConfigClient` once at startup is what tells
/// us whether switching can work at all on this machine: the call fails if the
/// coclass is not registered or no longer answers to the interface id, which is
/// how a Windows release that withdrew the interface would present itself. A
/// success does not prove the vtable slots are still in the expected order —
/// only a real switch can show that — so it is a liveness check, not a
/// correctness proof.
///
/// Runs on the audio core thread; the returned object never leaves it.
#[cfg(feature = "switching")]
fn probe_policy_config() -> Option<PolicyConfig> {
    match PolicyConfig::new() {
        Ok(policy) => {
            debug!("IPolicyConfig available, default endpoint switching is enabled");
            Some(policy)
        }
        Err(e) => {
            warn!(error = %e, "IPolicyConfig unavailable, continuing without default endpoint switching");
            None
        }
    }
}

/// Startup probe for per-application routing, the counterpart of
/// [`probe_policy_config`]: obtaining the factory shows the private interface
/// is there, not that its slots are where the binding expects them.
///
/// Runs on the audio core thread; the router never leaves it.
#[cfg(feature = "app-routing")]
fn probe_app_router() -> Option<AppRouter> {
    match AppRouter::new() {
        Ok(router) => {
            debug!("audio policy factory available, per-app routing is enabled");
            Some(router)
        }
        Err(e) => {
            warn!(error = %e, "audio policy factory unavailable, continuing without per-app routing");
            None
        }
    }
}

impl Drop for AudioCore {
    fn drop(&mut self) {
        // SAFETY: runs on the audio core thread (the only thread that ever
        // holds an `AudioCore`), while both the enumerator and the sink are
        // still alive. Unregistering before the sink is released is what keeps
        // the audio service from calling into a freed object.
        if let Err(e) = unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(&self.notify)
        } {
            warn!(error = %e, "UnregisterEndpointNotificationCallback failed");
        } else {
            debug!("endpoint notification callback unregistered");
        }
    }
}

/// Session state of one endpoint: its session manager, the registered
/// new-session notifier, and every session currently hooked on it.
///
/// Lives only inside `AudioCore`, which lives only on the core thread, so its
/// `Drop` — and every COM release it performs — runs there.
struct EndpointHook {
    endpoint: EndpointId,
    manager: IAudioSessionManager2,
    /// Keeps the `#[implement]` object alive while it is registered.
    notifier: IAudioSessionNotification,
    sessions: HashMap<SessionInstanceId, SessionHandle>,
}

impl EndpointHook {
    /// Retrieve the endpoint's current session list.
    ///
    /// Calling `GetCount` on the enumerator is mandatory and not merely
    /// informational: until the list has been retrieved once, the audio service
    /// discards new-session notifications for this manager.
    fn enumerate_sessions(&self) -> Vec<IAudioSessionControl> {
        // SAFETY: runs on the audio core thread that owns `self.manager`; the
        // enumerator returned is a COM object owned by this scope.
        let enumerator = match unsafe { self.manager.GetSessionEnumerator() } {
            Ok(enumerator) => enumerator,
            Err(e) => {
                warn!(endpoint = %self.endpoint, error = %e, "GetSessionEnumerator failed");
                return Vec::new();
            }
        };

        // SAFETY: `enumerator` is live and used only on this thread. Unlike
        // `IMMDeviceCollection::GetCount` this one yields a signed count.
        let count = match unsafe { enumerator.GetCount() } {
            Ok(count) => count,
            Err(e) => {
                warn!(endpoint = %self.endpoint, error = %e, "IAudioSessionEnumerator::GetCount failed");
                return Vec::new();
            }
        };

        let mut sessions = Vec::with_capacity(count.max(0) as usize);
        for index in 0..count {
            // SAFETY: `index` is below the count just read from the same
            // enumerator, which stays alive for this whole loop.
            match unsafe { enumerator.GetSession(index) } {
                Ok(control) => sessions.push(control),
                Err(e) => {
                    warn!(endpoint = %self.endpoint, index, error = %e, "IAudioSessionEnumerator::GetSession failed");
                }
            }
        }
        sessions
    }
}

impl Drop for EndpointHook {
    fn drop(&mut self) {
        // The sessions are released first, each unregistering its own event
        // sink, before this endpoint's new-session notification goes away.
        self.sessions.clear();

        // SAFETY: runs on the audio core thread while both the manager and the
        // notifier are still alive. Unregistering before the notifier is
        // released is what keeps the audio service from calling into a freed
        // object.
        if let Err(e) = unsafe { self.manager.UnregisterSessionNotification(&self.notifier) } {
            warn!(endpoint = %self.endpoint, error = %e, "UnregisterSessionNotification failed");
        } else {
            debug!(endpoint = %self.endpoint, "session notifications disarmed");
        }
    }
}

/// Internal handoff message: what a notification callback managed to capture
/// before handing the rest of the work to the core thread.
///
/// Deliberately private to this module: one of its variants carries a COM
/// interface pointer, so it must never appear in `messages`, which stays free
/// of `windows` types so `resonance-state` can be built and tested on any OS.
enum RawCoreEvent {
    /// A new session, still needing a QueryInterface, a process lookup and a
    /// registration — all COM work, none of it legal inside the callback.
    SessionCreated {
        endpoint: EndpointId,
        control: MtaSessionControl,
    },
    /// A new device, still needing its display name and its flow looked up —
    /// again COM calls, and again not ones the callback may make.
    DeviceAdded { id: EndpointId },
    /// A device's new state, still needing its flow looked up, so a
    /// recording device is never taken for a playback one.
    DeviceStateChanged {
        id: EndpointId,
        state: EndpointState,
    },
    /// A device went away. Nothing to look up, but it travels the same way
    /// as the two above so it can never overtake a state change for the same
    /// device that was reported before it.
    DeviceRemoved { id: EndpointId },
    /// A session expired or was disconnected; its handle can go.
    SessionEnded { instance: SessionInstanceId },
}

/// An owned `IAudioSessionControl` reference in transit between two threads of
/// the same multi-threaded apartment.
///
/// The `windows` wrapper types are not `Send` — correctly so, since a COM
/// pointer generally may not cross an apartment boundary without marshalling.
/// This wrapper narrows that rule to the one case Resonance relies on and makes
/// the reasoning explicit at the type level rather than leaving it implicit.
struct MtaSessionControl(IAudioSessionControl);

// SAFETY: the only producer of this value is `SessionNotifier::OnSessionCreated`
// and the only consumer is the audio core thread. Both are in the same
// multi-threaded apartment — the audio service calls MTA sinks from its own MTA
// worker threads, and the core thread initialises COM with
// COINIT_MULTITHREADED — and COM allows an interface pointer to be used from
// any thread of the apartment it belongs to without marshalling. The reference
// taken by `Ref::cloned` is released by whichever of those two threads drops
// the value, so the release also happens inside that same apartment.
unsafe impl Send for MtaSessionControl {}

/// New-session notification sink, one per endpoint.
///
/// Holds an endpoint id and a channel sender; no COM pointer, no lock. The one
/// thing it does with the object it is handed is take a reference on it
/// (`Ref::cloned` is an AddRef, not a call into the object), because the
/// pointer is only valid for the duration of the callback. Everything else —
/// the QueryInterface, the process lookup, the registration — happens on the
/// core thread.
#[implement(IAudioSessionNotification)]
struct SessionNotifier {
    endpoint: EndpointId,
    tx: Sender<RawCoreEvent>,
}

/// Invoked on audio-service worker threads, so it must be `Send + Sync`.
/// Asserted at compile time so a future field that is not thread-safe fails the
/// build here.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SessionNotifier>();
};

#[allow(non_snake_case)]
impl IAudioSessionNotification_Impl for SessionNotifier_Impl {
    fn OnSessionCreated(&self, newsession: Ref<'_, IAudioSessionControl>) -> ComResult<()> {
        let Some(control) = newsession.cloned() else {
            trace!(endpoint = %self.endpoint, "OnSessionCreated with a null session, ignoring");
            return Ok(());
        };
        trace!(endpoint = %self.endpoint, "OnSessionCreated");
        let _ = self.tx.send(RawCoreEvent::SessionCreated {
            endpoint: self.endpoint.clone(),
            control: MtaSessionControl(control),
        });
        Ok(())
    }
}

/// One hooked session. Owns the COM pointers for that session and keeps its
/// event sink alive; created, used and dropped on the core thread only.
struct SessionHandle {
    /// The process that owns the session and the key it was resolved to,
    /// checked before a route is written for the pid.
    pid: u32,
    process: ProcessKey,
    /// When the process was created, read when the session was hooked, so a
    /// pid given to another process since is told apart. `None` when the
    /// process could not be opened; such a session is never routed.
    created: Option<u64>,
    control: IAudioSessionControl2,
    volume: ISimpleAudioVolume,
    /// Keeps the `#[implement]` object alive while it is registered.
    sink: IAudioSessionEvents,
    /// Holds the sink's events back until the session is announced.
    events: Arc<SessionEventGate>,
}

impl SessionHandle {
    /// Whether the session has expired. A state that cannot be read counts
    /// as expired, so a doubtful session is never routed.
    fn is_expired(&self) -> bool {
        // SAFETY: runs on the audio core thread that owns `self.control`;
        // `GetState` writes into a stack slot owned by the wrapper.
        unsafe { self.control.GetState() }.map_or(true, |state| state == AudioSessionStateExpired)
    }

    fn read_volume(&self) -> ComResult<(f32, bool)> {
        // SAFETY: runs on the audio core thread that owns `self.volume`; both
        // calls only write into stack slots owned by the wrapper.
        let level = unsafe { self.volume.GetMasterVolume() }?;
        // SAFETY: as above. `GetMute` yields a `BOOL`, not a Rust `bool`.
        let muted = unsafe { self.volume.GetMute() }?;
        Ok((level, muted.as_bool()))
    }

    fn apply(&self, volume: f32, muted: bool) -> ComResult<()> {
        let context = EVENT_CONTEXT
            .get()
            .ok_or_else(|| ComError::from_hresult(windows::Win32::Foundation::E_UNEXPECTED))?;
        // SAFETY: runs on the audio core thread that owns `self.volume`.
        // `context` points at a `'static` GUID that outlives the call; passing
        // it is what makes the resulting `OnSimpleVolumeChanged` recognisable
        // as our own write rather than a user action.
        unsafe { self.volume.SetMasterVolume(volume.clamp(0.0, 1.0), context) }?;
        // SAFETY: as above; `SetMute` takes a Rust `bool` here, unlike
        // `GetMute`, which returns a `BOOL`.
        unsafe { self.volume.SetMute(muted, context) }?;
        Ok(())
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        // SAFETY: runs on the audio core thread (the registry that owns every
        // `SessionHandle` lives there), while both the control and the sink are
        // still alive. Unregistering before the sink is released keeps the
        // audio service from calling into a freed object.
        if let Err(e) = unsafe { self.control.UnregisterAudioSessionNotification(&self.sink) } {
            warn!(error = %e, "UnregisterAudioSessionNotification failed");
        }
    }
}

/// Holds a new session's events back until the core thread has announced
/// the session to the reducer.
///
/// A session's callbacks are registered before its state and level are
/// read, so no change can fall between the reading and the callbacks. But a
/// callback can then fire before the core thread has sent `SessionCreated`,
/// and the reducer drops news of a session it does not know yet: a session
/// that started playing in that instant would stay listed as idle, and its
/// application's preferred output would wait for its next change. So the
/// gate queues every event until [`Self::open`], which the core thread calls
/// right after `SessionCreated`, and is then settled against a fresh reading
/// (see [`settle_held_events`]) rather than replayed: a held level change
/// sent as a change someone just made would be recorded over the saved level
/// the announcement restores, and a held Active the reading already holds
/// would route the session a second time. A gate that is never opened (the
/// session expired while it was hooked, or was hooked twice) drops what it
/// holds, as the reducer never heard of the session.
///
/// No COM method is ever called while the lock is held: a callback waits on
/// it, and the audio service may deliver that callback while holding a lock
/// of its own that the method needs.
struct SessionEventGate {
    tx: Sender<AudioEvent>,
    /// `Some` while closed, holding the events in arrival order.
    held: Mutex<Option<Vec<AudioEvent>>>,
}

impl SessionEventGate {
    /// A closed gate in front of `tx`.
    fn closed(tx: Sender<AudioEvent>) -> Self {
        Self {
            tx,
            held: Mutex::new(Some(Vec::new())),
        }
    }

    /// Sends `event`, or queues it while the gate is closed. The send
    /// happens under the lock, so an event can never overtake the ones
    /// [`Self::open`] is still sending.
    fn send(&self, event: AudioEvent) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        match held.as_mut() {
            Some(queue) => queue.push(event),
            // The channel is unbounded, so this never blocks the calling
            // worker thread. If the consumer is gone the event is dropped on
            // purpose.
            None => {
                let _ = self.tx.send(event);
            }
        }
    }

    /// Sends what was held, in order, and lets every later event through.
    #[cfg(test)]
    fn open(&self) {
        self.open_with(|held| held);
    }

    /// How many events are held so far. Taken before the session is read
    /// again, it splits the held events into those the reading covers and
    /// those that may have come after it.
    fn held_count(&self) -> usize {
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        held.as_ref().map_or(0, Vec::len)
    }

    /// Hands what was held to `settle`, sends what it returns, and lets every
    /// later event through. `settle` runs under the lock, so a callback that
    /// fires meanwhile waits and is sent after it; it must therefore never
    /// call into COM (see the type's documentation).
    fn open_with(&self, settle: impl FnOnce(Vec<AudioEvent>) -> Vec<AudioEvent>) {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(queue) = held.take() {
            for event in settle(queue) {
                let _ = self.tx.send(event);
            }
        }
    }
}

/// What the reducer is told after a session's announcement, from what its
/// callbacks said while it was hooked (`held`), a reading taken after the
/// first `covered` of them (`state`, `level`), and what the announcement
/// carried (`reported`). Pure, so it may run under the gate's lock.
///
/// A held level or state change from before the reading is in it, so it is
/// not sent as such. Where the reading differs from the announcement, the
/// state goes as a state change and the level as a reading
/// (`SessionVolumeRead`), which a restore in flight does not record. A
/// change held after the reading started may or may not be in it, so it is
/// sent only where it differs from what the reducer has been told by then,
/// a level again as a reading: the reducer's last word is the latest, and
/// nothing it already has is repeated. An expiry or a disconnect is sent as
/// it came: the session is over, and an expiry read without its callback is
/// left to the callback still to come.
fn settle_held_events(
    reported: &SessionInfo,
    state: SessionState,
    level: Option<(f32, bool)>,
    held: Vec<AudioEvent>,
    covered: usize,
) -> Vec<AudioEvent> {
    let instance = &reported.instance;
    let mut told_state = reported.state;
    let mut told_level = (reported.volume, reported.muted);
    let mut events = Vec::new();
    let mut tell_state = |state: SessionState, events: &mut Vec<AudioEvent>| {
        if state != told_state {
            told_state = state;
            events.push(AudioEvent::SessionStateChanged {
                instance: instance.clone(),
                state,
            });
        }
    };
    let mut tell_level = |volume: f32, muted: bool, events: &mut Vec<AudioEvent>| {
        if (volume, muted) != told_level {
            told_level = (volume, muted);
            events.push(AudioEvent::SessionVolumeRead {
                instance: instance.clone(),
                volume,
                muted,
            });
        }
    };

    if state != SessionState::Expired {
        tell_state(state, &mut events);
    }
    if let Some((volume, muted)) = level {
        tell_level(volume, muted, &mut events);
    }
    for (index, event) in held.into_iter().enumerate() {
        match event {
            AudioEvent::SessionDisconnected { .. }
            | AudioEvent::SessionStateChanged {
                state: SessionState::Expired,
                ..
            } => events.push(event),
            _ if index < covered => {}
            AudioEvent::SessionStateChanged { state, .. } => tell_state(state, &mut events),
            AudioEvent::SessionVolumeChanged { volume, muted, .. } => {
                tell_level(volume, muted, &mut events);
            }
            other => events.push(other),
        }
    }
    events
}

/// Per-session event sink.
///
/// Holds an instance id, a channel sender and the session's event gate: no
/// COM pointer. Its methods run on audio-service worker threads, so they
/// only translate the callback into an owned `AudioEvent`, pass it to the
/// gate and return.
#[implement(IAudioSessionEvents)]
struct SessionEventSink {
    instance: SessionInstanceId,
    events: Arc<SessionEventGate>,
    /// Tells the core thread the session ended, so it releases the handle.
    raw_tx: Sender<RawCoreEvent>,
}

/// Invoked on audio-service worker threads, so it must be `Send + Sync`.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SessionEventSink>();
};

impl SessionEventSink {
    #[inline]
    fn emit(&self, event: AudioEvent) {
        self.events.send(event);
    }

    /// Asks the core thread to release this session's handle. Sent after
    /// the event for the reducer, on a channel of its own and never held
    /// back: the core thread reads it only after the hook that registered
    /// the sink has finished, and a session it no longer holds is skipped.
    fn ended(&self) {
        let _ = self.raw_tx.send(RawCoreEvent::SessionEnded {
            instance: self.instance.clone(),
        });
    }
}

#[allow(non_snake_case)]
impl IAudioSessionEvents_Impl for SessionEventSink_Impl {
    fn OnDisplayNameChanged(&self, _name: &PCWSTR, _context: *const GUID) -> ComResult<()> {
        Ok(())
    }

    fn OnIconPathChanged(&self, _path: &PCWSTR, _context: *const GUID) -> ComResult<()> {
        Ok(())
    }

    fn OnSimpleVolumeChanged(
        &self,
        newvolume: f32,
        newmute: BOOL,
        eventcontext: *const GUID,
    ) -> ComResult<()> {
        let own_change = is_own_event_context(eventcontext);
        trace!(instance = %self.instance, newvolume, own_change, "OnSimpleVolumeChanged");
        self.emit(AudioEvent::SessionVolumeChanged {
            instance: self.instance.clone(),
            volume: newvolume,
            muted: newmute.as_bool(),
            own_change,
        });
        Ok(())
    }

    fn OnChannelVolumeChanged(
        &self,
        _channelcount: u32,
        _newchannelvolumearray: *const f32,
        _changedchannel: u32,
        _eventcontext: *const GUID,
    ) -> ComResult<()> {
        // Resonance manages the master volume of a session, not its individual
        // channels; there is no message type for per-channel changes.
        Ok(())
    }

    fn OnGroupingParamChanged(
        &self,
        _newgroupingparam: *const GUID,
        _eventcontext: *const GUID,
    ) -> ComResult<()> {
        Ok(())
    }

    fn OnStateChanged(&self, newstate: AudioSessionState) -> ComResult<()> {
        let state = SessionState::from(newstate);
        trace!(instance = %self.instance, ?state, "OnStateChanged");
        self.emit(AudioEvent::SessionStateChanged {
            instance: self.instance.clone(),
            state,
        });
        if state == SessionState::Expired {
            self.ended();
        }
        Ok(())
    }

    fn OnSessionDisconnected(
        &self,
        disconnectreason: AudioSessionDisconnectReason,
    ) -> ComResult<()> {
        let reason = DisconnectReason::from(disconnectreason);
        trace!(instance = %self.instance, ?reason, "OnSessionDisconnected");
        self.emit(AudioEvent::SessionDisconnected {
            instance: self.instance.clone(),
            reason,
        });
        self.ended();
        Ok(())
    }
}

/// Decide whether a callback's event context is the GUID Resonance stamps on
/// its own volume writes.
fn is_own_event_context(context: *const GUID) -> bool {
    // SAFETY: the audio service passes either null or a pointer to a GUID that
    // is valid for the duration of the callback. The value is only read here
    // and the pointer is not retained.
    let observed = unsafe { context.as_ref() };
    observed
        .zip(EVENT_CONTEXT.get())
        .is_some_and(|(observed, ours)| observed == ours)
}

/// Windows defines three session states; an unrecognised value could only come
/// from a future revision and is treated as inactive, the state with no
/// side effects.
impl From<AudioSessionState> for SessionState {
    fn from(value: AudioSessionState) -> Self {
        if value == AudioSessionStateActive {
            Self::Active
        } else if value == AudioSessionStateExpired {
            Self::Expired
        } else {
            Self::Inactive
        }
    }
}

/// Windows defines six disconnect reasons; an unrecognised value could only
/// come from a future revision and is reported as a server shutdown, whose
/// handling — let the session go — is correct for any unknown cause.
impl From<AudioSessionDisconnectReason> for DisconnectReason {
    fn from(value: AudioSessionDisconnectReason) -> Self {
        if value == DisconnectReasonDeviceRemoval {
            Self::DeviceRemoval
        } else if value == DisconnectReasonFormatChanged {
            Self::FormatChanged
        } else if value == DisconnectReasonSessionLogoff {
            Self::SessionLogoff
        } else if value == DisconnectReasonSessionDisconnected {
            Self::SessionDisconnected
        } else if value == DisconnectReasonExclusiveModeOverride {
            Self::ExclusiveModeOverride
        } else if value == DisconnectReasonServerShutdown {
            Self::ServerShutdown
        } else {
            trace!(raw = value.0, "unknown AudioSessionDisconnectReason");
            Self::ServerShutdown
        }
    }
}

/// Turn a freshly announced `IAudioSessionControl` into a hooked session.
///
/// Returns `Ok(None)` for sessions Resonance deliberately ignores (the system
/// sounds session, and one that has already expired: a session list can
/// still hold those, and hooking one would only keep a dead handle). Every
/// COM call below happens on the core thread.
///
/// The callbacks are registered before the state and the level that are
/// reported are read, so a change can never fall between the two unseen: a
/// session that expires in that instant is released here and never
/// announced, and one that starts playing is announced playing. A change
/// after the reading reaches the reducer through the returned handle's
/// [`SessionEventGate`], once the caller has announced the session.
fn hook_session(
    endpoint: &EndpointId,
    control: IAudioSessionControl,
    ev_tx: &Sender<AudioEvent>,
    raw_tx: &Sender<RawCoreEvent>,
) -> Result<Option<(SessionInfo, SessionHandle)>, CoreError> {
    let control: IAudioSessionControl2 = control
        .cast()
        .map_err(|e| session_error(format!("cast to IAudioSessionControl2 failed: {e}")))?;

    // SAFETY: `control` is a live interface pointer used on the core thread.
    // This method returns a raw HRESULT rather than a Result: S_OK means "yes,
    // system sounds", S_FALSE means "no". Treating both as success — which
    // `.ok()` would do — would silently answer the question wrongly.
    let is_system_sounds = unsafe { control.IsSystemSoundsSession() } == S_OK;
    if is_system_sounds {
        trace!(%endpoint, "skipping the system sounds session");
        return Ok(None);
    }

    // A session already expired is skipped before anything is registered on
    // it; the state reported is read again once the callbacks are in place.
    if session_state(&control) == SessionState::Expired {
        trace!(%endpoint, "skipping an expired session");
        return Ok(None);
    }

    // SAFETY: `control` is live and used on the core thread. The returned
    // string is allocated with CoTaskMemAlloc and ownership passes to us;
    // `take_pwstr` reads it once and frees it with the matching allocator.
    let raw_instance = unsafe { control.GetSessionInstanceIdentifier() }
        .map_err(|e| session_error(format!("GetSessionInstanceIdentifier failed: {e}")))?;
    let instance = take_pwstr(raw_instance).ok_or_else(|| {
        session_error("GetSessionInstanceIdentifier returned no usable string".to_owned())
    })?;

    // SAFETY: as above; this identifier is the per-application one and is used
    // only as a fallback source for the process name.
    let raw_identifier = unsafe { control.GetSessionIdentifier() }.ok();
    let identifier = raw_identifier.and_then(take_pwstr);

    // SAFETY: `control` is live and used on the core thread; `GetProcessId`
    // writes into a stack slot owned by the wrapper.
    let pid = unsafe { control.GetProcessId() }
        .map_err(|e| session_error(format!("GetProcessId failed: {e}")))?;

    let process = resolve_process_key(pid, identifier.as_deref());

    let volume: ISimpleAudioVolume = control
        .cast()
        .map_err(|e| session_error(format!("cast to ISimpleAudioVolume failed: {e}")))?;

    let instance: SessionInstanceId = Arc::from(instance.as_str());

    let events = Arc::new(SessionEventGate::closed(ev_tx.clone()));
    let sink: IAudioSessionEvents = SessionEventSink {
        instance: instance.clone(),
        events: Arc::clone(&events),
        raw_tx: raw_tx.clone(),
    }
    .into();

    // SAFETY: runs on the core thread. `sink` is moved into the returned
    // `SessionHandle`, which keeps it alive for as long as the registration
    // lasts and unregisters it in `Drop`.
    unsafe { control.RegisterAudioSessionNotification(&sink) }
        .map_err(|e| session_error(format!("RegisterAudioSessionNotification failed: {e}")))?;

    let created = ProcessHandle::open(pid).and_then(|handle| handle.creation_time());
    let handle = SessionHandle {
        pid,
        process: process.clone(),
        created,
        control,
        volume,
        sink,
        events,
    };

    // Read only now that the callbacks are registered. A session that
    // expired meanwhile is dropped here, which unregisters its callbacks;
    // what they said of it is never sent.
    let state = session_state(&handle.control);
    if state == SessionState::Expired {
        trace!(%endpoint, %instance, "session expired while it was hooked, released");
        return Ok(None);
    }

    let (level, muted) = handle
        .read_volume()
        .map_err(|e| session_error(format!("could not read the session volume: {e}")))?;

    let info = SessionInfo {
        instance,
        process,
        pid,
        endpoint: endpoint.clone(),
        volume: level,
        muted,
        state,
    };
    Ok(Some((info, handle)))
}

/// Announces a hooked session to the reducer, then lets the session's own
/// events follow, settled against a fresh reading so the reducer's last word
/// on it is the latest (see [`SessionEventGate`]).
fn announce_session(tx: &Sender<AudioEvent>, info: SessionInfo, handle: &SessionHandle) {
    let reported = info.clone();
    let _ = tx.send(AudioEvent::SessionCreated {
        endpoint: info.endpoint.clone(),
        session: info,
    });
    // Read outside the gate's lock (see `SessionEventGate`). A callback that
    // comes between the count and the lock is held after `covered`, and
    // settled as possibly newer than the reading.
    let covered = handle.events.held_count();
    let state = session_state(&handle.control);
    let level = handle.read_volume().ok();
    handle
        .events
        .open_with(|held| settle_held_events(&reported, state, level, held, covered));
}

/// A session's state. One that cannot be read is taken as inactive, the
/// state with no side effects.
fn session_state(control: &IAudioSessionControl2) -> SessionState {
    // SAFETY: `control` is live and used on the core thread; `GetState`
    // writes into a stack slot owned by the wrapper.
    unsafe { control.GetState() }.map_or(SessionState::Inactive, SessionState::from)
}

fn session_error(message: String) -> CoreError {
    CoreError::Other(message)
}

/// Resolve the identity a profile entry is keyed by.
///
/// A protected or elevated process refuses `OpenProcess`, in which case the
/// executable name is recovered from the session identifier, which embeds the
/// image path. The last resort is the pid, which is not stable across restarts
/// and must therefore never be persisted.
fn resolve_process_key(pid: u32, session_identifier: Option<&str>) -> ProcessKey {
    if let Some(name) = process_image_name(pid) {
        return Arc::from(name.as_str());
    }
    if let Some(name) = session_identifier.and_then(exe_name_from_session_identifier) {
        trace!(pid, %name, "process name recovered from the session identifier");
        return Arc::from(name.as_str());
    }
    debug!(
        pid,
        "could not resolve a process name, falling back to the pid"
    );
    Arc::from(format!("pid:{pid}").as_str())
}

/// Lower-cased file name of the image backing `pid`, if it can be read.
fn process_image_name(pid: u32) -> Option<String> {
    ProcessHandle::open(pid)?.image_name()
}

/// Exit code `GetExitCodeProcess` reports for a process still running.
const STILL_ACTIVE_CODE: u32 = 259;

/// A query handle on a process, closed when dropped. While it is open the
/// process object, and with it its pid, cannot be reused.
struct ProcessHandle {
    handle: HANDLE,
    pid: u32,
}

impl ProcessHandle {
    fn open(pid: u32) -> Option<Self> {
        if pid == 0 {
            return None;
        }
        // SAFETY: `OpenProcess` takes only scalars. The returned handle is
        // owned by the value built here and closed in its `Drop`.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
            .inspect_err(|e| trace!(pid, error = %e, "OpenProcess failed"))
            .ok()?;
        Some(Self { handle, pid })
    }

    /// Lower-cased file name of the image the process runs.
    fn image_name(&self) -> Option<String> {
        let mut buffer = [0u16; IMAGE_PATH_CAPACITY];
        let mut length = buffer.len() as u32;
        // SAFETY: `self.handle` is open for the life of `self`. `buffer` is a
        // stack array of `length` UTF-16 units that outlives the call, and
        // `length` carries the capacity in and the written length out.
        unsafe {
            QueryFullProcessImageNameW(
                self.handle,
                PROCESS_NAME_WIN32,
                PWSTR(buffer.as_mut_ptr()),
                &mut length,
            )
        }
        .inspect_err(|e| trace!(pid = self.pid, error = %e, "QueryFullProcessImageNameW failed"))
        .ok()?;
        let length = (length as usize).min(buffer.len());
        let path = String::from_utf16(&buffer[..length]).ok()?;
        file_name_lowercase(&path)
    }

    /// When the process was created, in 100 ns units since 1601.
    fn creation_time(&self) -> Option<u64> {
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: `self.handle` is open; every out pointer refers to a local
        // that outlives the call.
        unsafe {
            GetProcessTimes(
                self.handle,
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        }
        .inspect_err(|e| trace!(pid = self.pid, error = %e, "GetProcessTimes failed"))
        .ok()?;
        Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }

    /// Whether the process has not exited.
    fn is_running(&self) -> bool {
        let mut code = 0u32;
        // SAFETY: `self.handle` is open and `code` outlives the call.
        unsafe { GetExitCodeProcess(self.handle, &mut code) }.is_ok() && code == STILL_ACTIVE_CODE
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        // SAFETY: the handle was opened by `ProcessHandle::open`, is owned
        // by this value alone and is not used after this point.
        if let Err(e) = unsafe { CloseHandle(self.handle) } {
            trace!(pid = self.pid, error = %e, "CloseHandle failed for a process query handle");
        }
    }
}

/// Recover an executable name from a session identifier.
///
/// The identifier looks like
/// `{0.0.0.0000}.{guid}|\Device\HarddiskVolume4\...\app.exe%b{guid}`: the image
/// path sits in the last `|`-separated field, followed by a `%b` suffix.
fn exe_name_from_session_identifier(identifier: &str) -> Option<String> {
    let tail = identifier.rsplit('|').next()?;
    let path = tail.split("%b").next().unwrap_or(tail);
    let name = file_name_lowercase(path)?;
    name.ends_with(".exe").then_some(name)
}

/// Last path component, lower-cased. `None` for a path with no file name.
fn file_name_lowercase(path: &str) -> Option<String> {
    let name = path.rsplit(['\\', '/']).next()?;
    if name.is_empty() {
        None
    } else {
        Some(name.to_lowercase())
    }
}

/// Read a COM-allocated wide string and release it with the allocator that
/// produced it.
fn take_pwstr(raw: PWSTR) -> Option<String> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: `raw` is a non-null, NUL-terminated wide string allocated by COM
    // on our behalf; it is read once here and freed immediately afterwards. No
    // copy of the pointer outlives this function.
    let text = unsafe { raw.to_string() };
    // SAFETY: `raw` has not been freed yet, and freeing it with
    // `CoTaskMemFree` is the documented ownership contract of the getters that
    // return it.
    unsafe { CoTaskMemFree(Some(raw.0 as *const c_void)) };
    text.ok()
}

/// Device notification sink.
///
/// Holds nothing but two channel senders: no COM pointer, no lock. Its methods
/// are invoked on audio-service worker threads, so they only copy the callback
/// parameters into owned values, enqueue them and return.
///
/// Most callbacks carry everything their event needs and go straight out on
/// `tx`. `OnDeviceAdded` is the exception: its event has to carry the device's
/// display name, which can only be read with a COM call the callback is not
/// allowed to make, so it goes to the core thread over `raw_tx` instead.
#[implement(IMMNotificationClient)]
struct DeviceNotifySink {
    tx: Sender<AudioEvent>,
    raw_tx: Sender<RawCoreEvent>,
}

/// The sink is handed to the audio service, which calls it from arbitrary MTA
/// worker threads; it must therefore be `Send + Sync`. Asserted at compile time
/// so a future field that is not thread-safe fails the build here.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<DeviceNotifySink>();
};

impl DeviceNotifySink {
    #[inline]
    fn emit(&self, event: AudioEvent) {
        // The channel is unbounded, so this never blocks the calling worker
        // thread. If the consumer is gone the event is dropped on purpose.
        let _ = self.tx.send(event);
    }
}

#[allow(non_snake_case)]
impl IMMNotificationClient_Impl for DeviceNotifySink_Impl {
    fn OnDeviceStateChanged(
        &self,
        pwstrdeviceid: &PCWSTR,
        dwnewstate: DEVICE_STATE,
    ) -> ComResult<()> {
        let Some(id) = endpoint_id_from_pcwstr(pwstrdeviceid) else {
            return Ok(());
        };
        let Some(state) = endpoint_state(dwnewstate) else {
            trace!(device = %id, raw_state = dwnewstate.0, "OnDeviceStateChanged with unknown state");
            return Ok(());
        };
        trace!(device = %id, ?state, "OnDeviceStateChanged");
        // No `emit` here either: whether this is a playback or a recording
        // device is a COM call away, which the core thread makes.
        let _ = self
            .raw_tx
            .send(RawCoreEvent::DeviceStateChanged { id, state });
        Ok(())
    }

    fn OnDeviceAdded(&self, pwstrdeviceid: &PCWSTR) -> ComResult<()> {
        let Some(id) = endpoint_id_from_pcwstr(pwstrdeviceid) else {
            return Ok(());
        };
        trace!(device = %id, "OnDeviceAdded");
        // No `emit` here: the event this becomes needs the device's display
        // name, and reading that is a COM call. The core thread finishes it.
        let _ = self.raw_tx.send(RawCoreEvent::DeviceAdded { id });
        Ok(())
    }

    fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> ComResult<()> {
        let Some(id) = endpoint_id_from_pcwstr(pwstrdeviceid) else {
            return Ok(());
        };
        trace!(device = %id, "OnDeviceRemoved");
        let _ = self.raw_tx.send(RawCoreEvent::DeviceRemoved { id });
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        pwstrdefaultdeviceid: &PCWSTR,
    ) -> ComResult<()> {
        let Some(flow) = data_flow(flow) else {
            return Ok(());
        };
        let Some(role) = endpoint_role(role) else {
            return Ok(());
        };
        // A null id means "there is no default device for this role any more".
        let id = endpoint_id_from_pcwstr(pwstrdefaultdeviceid);
        trace!(?flow, ?role, device = ?id, "OnDefaultDeviceChanged");
        self.emit(AudioEvent::DefaultEndpointChanged { flow, role, id });
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &windows::Win32::Foundation::PROPERTYKEY,
    ) -> ComResult<()> {
        // Property changes (friendly-name edits, format changes, ...) are not
        // consumed yet; there is no message type for them.
        Ok(())
    }
}

/// Copy a string into a NUL-terminated UTF-16 buffer, the shape every Win32
/// `PCWSTR` parameter expects. The buffer must outlive the call it is passed to.
fn wide_nul(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Copy a callback string parameter into an owned id.
///
/// Returns `None` for a null pointer or for a string that is not valid UTF-16.
fn endpoint_id_from_pcwstr(raw: &PCWSTR) -> Option<EndpointId> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: the pointer belongs to the audio service and is documented to be
    // a NUL-terminated wide string that stays valid for the duration of the
    // callback. The value is copied into an owned `Arc<str>` here and the
    // pointer is not retained beyond this call.
    let owned = unsafe { raw.to_string() };
    match owned {
        Ok(text) => Some(Arc::from(text.as_str())),
        Err(e) => {
            trace!(error = %e, "device id was not valid UTF-16, dropping the notification");
            None
        }
    }
}

/// `device`'s state right now, if it can be read.
fn device_state(device: &IMMDevice) -> Option<EndpointState> {
    // SAFETY: `device` is a live interface pointer owned by the caller on the
    // audio core thread; `GetState` writes into a stack slot owned by the
    // wrapper.
    unsafe { device.GetState() }.ok().and_then(endpoint_state)
}

/// Describes an endpoint listed as one of `listed_as`.
fn endpoint_view(device: &IMMDevice, listed_as: DataFlow) -> Result<EndpointView, CoreError> {
    let id = device_id(device)?;

    // SAFETY: `device` is a live interface pointer owned by the caller on the
    // audio core thread; `GetState` writes into a stack slot owned by the
    // wrapper.
    let raw_state = unsafe { device.GetState() }.map_err(|e| {
        CoreError::DeviceEnumerationFailed(format!("IMMDevice::GetState failed for {id}: {e}"))
    })?;
    let state = endpoint_state(raw_state).ok_or_else(|| {
        CoreError::DeviceEnumerationFailed(format!(
            "IMMDevice::GetState returned unknown state {} for {id}",
            raw_state.0
        ))
    })?;

    let friendly_name = friendly_name(device)?;

    // Enumerated as one flow, so that is what it is even if it will not say.
    let flow = Some(device_flow(device).unwrap_or(listed_as));

    Ok(EndpointView {
        id,
        friendly_name,
        state,
        flow,
    })
}

/// Read whether `device` plays or records, through `IMMEndpoint`.
fn device_flow(device: &IMMDevice) -> Option<DataFlow> {
    let endpoint: IMMEndpoint = device
        .cast()
        .inspect_err(|e| warn!(error = %e, "IMMDevice does not expose IMMEndpoint"))
        .ok()?;
    // SAFETY: `endpoint` is a live interface owned by this scope, used on the
    // thread that obtained it.
    let flow = unsafe { endpoint.GetDataFlow() }
        .inspect_err(|e| warn!(error = %e, "IMMEndpoint::GetDataFlow failed"))
        .ok()?;
    data_flow(flow)
}

/// Read `IMMDevice::GetId` and copy it into an owned `EndpointId`.
fn device_id(device: &IMMDevice) -> Result<EndpointId, CoreError> {
    // SAFETY: `device` is a live interface pointer used on the audio core
    // thread. `GetId` allocates the returned string with CoTaskMemAlloc and
    // transfers ownership to us.
    let raw = unsafe { device.GetId() }
        .map_err(|e| CoreError::DeviceEnumerationFailed(format!("IMMDevice::GetId failed: {e}")))?;

    if raw.is_null() {
        return Err(CoreError::DeviceEnumerationFailed(
            "IMMDevice::GetId returned a null string".to_owned(),
        ));
    }

    // SAFETY: `raw` is the non-null, NUL-terminated wide string just returned
    // by `GetId`; it is read once here and freed immediately afterwards with
    // the allocator that produced it. No copy of the pointer outlives this
    // block.
    let text = unsafe { raw.to_string() };
    // SAFETY: `raw` was allocated by COM on our behalf and has not been freed
    // yet; freeing it here is the documented ownership contract of `GetId`.
    unsafe { CoTaskMemFree(Some(raw.0 as *const c_void)) };

    let text = text.map_err(|e| {
        CoreError::DeviceEnumerationFailed(format!("IMMDevice::GetId returned invalid UTF-16: {e}"))
    })?;
    Ok(Arc::from(text.as_str()))
}

/// Read `PKEY_Device_FriendlyName` from the device's property store.
fn friendly_name(device: &IMMDevice) -> Result<Arc<str>, CoreError> {
    // SAFETY: `device` is a live interface pointer used on the audio core
    // thread; the property store is opened read-only and owned by this scope.
    let store: IPropertyStore = unsafe { device.OpenPropertyStore(STGM_READ) }.map_err(|e| {
        CoreError::DeviceEnumerationFailed(format!("IMMDevice::OpenPropertyStore failed: {e}"))
    })?;

    // SAFETY: `PKEY_Device_FriendlyName` is a static constant, so the pointer
    // passed in is valid for the whole call. The returned PROPVARIANT is owned
    // by us and cleared below before it goes out of scope.
    let mut value: PROPVARIANT =
        unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.map_err(|e| {
            CoreError::DeviceEnumerationFailed(format!(
                "IPropertyStore::GetValue(PKEY_Device_FriendlyName) failed: {e}"
            ))
        })?;

    // SAFETY: `value` was just initialised by `GetValue` and is still owned by
    // this scope; the string it points at is copied before the variant is
    // cleared.
    let name = unsafe { propvariant_string(&value) };

    // SAFETY: `value` is a live, owned PROPVARIANT that has not been cleared
    // yet; clearing it releases the string allocation made by `GetValue`.
    if let Err(e) = unsafe { PropVariantClear(&mut value) } {
        warn!(error = %e, "PropVariantClear failed for a friendly-name property");
    }

    name.map(|text| Arc::from(text.as_str())).ok_or_else(|| {
        CoreError::DeviceEnumerationFailed(
            "PKEY_Device_FriendlyName was not a string value".to_owned(),
        )
    })
}

/// Extract a `VT_LPWSTR` payload from a PROPVARIANT as an owned `String`.
///
/// # Safety
///
/// `value` must be a fully initialised PROPVARIANT that has not been cleared.
unsafe fn propvariant_string(value: &PROPVARIANT) -> Option<String> {
    // SAFETY: the caller guarantees `value` is initialised. Reading `vt` first
    // and only then the matching union arm is the documented way to inspect a
    // PROPVARIANT; the pointer read from `pwszVal` is valid until the variant
    // is cleared, which happens only after this function returns.
    unsafe {
        let inner = &value.Anonymous.Anonymous;
        if inner.vt != VT_LPWSTR {
            return None;
        }
        let text = inner.Anonymous.pwszVal;
        if text.is_null() {
            return None;
        }
        text.to_string().ok()
    }
}

fn endpoint_state(state: DEVICE_STATE) -> Option<EndpointState> {
    if state == DEVICE_STATE_ACTIVE {
        Some(EndpointState::Active)
    } else if state == DEVICE_STATE_DISABLED {
        Some(EndpointState::Disabled)
    } else if state == DEVICE_STATE_NOTPRESENT {
        Some(EndpointState::NotPresent)
    } else if state == DEVICE_STATE_UNPLUGGED {
        Some(EndpointState::Unplugged)
    } else {
        None
    }
}

fn data_flow(flow: EDataFlow) -> Option<DataFlow> {
    if flow == eRender {
        Some(DataFlow::Render)
    } else if flow == eCapture {
        Some(DataFlow::Capture)
    } else {
        None
    }
}

fn endpoint_role(role: ERole) -> Option<Role> {
    if role == eConsole {
        Some(Role::Console)
    } else if role == eMultimedia {
        Some(Role::Multimedia)
    } else if role == eCommunications {
        Some(Role::Communications)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The checks a route relies on, against this test's own process: it is
    /// running, its creation time is stable, and it runs the test binary.
    #[test]
    fn a_process_handle_reads_the_identity_a_route_is_checked_against() {
        let pid = std::process::id();
        let handle = ProcessHandle::open(pid).expect("own process opens");
        assert!(handle.is_running());
        let created = handle.creation_time().expect("creation time");
        assert_eq!(
            ProcessHandle::open(pid).and_then(|h| h.creation_time()),
            Some(created)
        );
        let exe = std::env::current_exe().expect("test binary");
        let name = exe
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_lowercase);
        assert_eq!(handle.image_name(), name);
        assert!(ProcessHandle::open(0).is_none(), "pid 0 is never opened");
    }
    use crossbeam_channel::unbounded;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::Mutex;
    use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL, S_FALSE};
    use windows::Win32::Media::Audio::{
        AudioSessionStateInactive, IAudioSessionControl2_Impl, IAudioSessionControl_Impl,
        ISimpleAudioVolume_Impl,
    };
    use windows::Win32::System::Com::CoTaskMemAlloc;
    use windows_core::ComObject;

    const TEST_ID: &str = "{0.0.0.00000000}.{11111111-2222-3333-4444-555555555555}";

    /// Drives the sink through the real COM vtable, the same way the audio
    /// service does, and checks that each callback turns into the expected
    /// owned value. This exercises the translation layer only; that Windows
    /// actually delivers these callbacks is verified by running the binary
    /// against real hardware.
    ///
    /// `OnDeviceAdded`, `OnDeviceStateChanged` and `OnDeviceRemoved` are
    /// checked on the internal channel rather than the event channel on
    /// purpose; the removal rides along only to keep its order. The callbacks may not
    /// call into COM, so all they can do is capture the id; their events are
    /// not formed until the core thread has looked the device's display name
    /// and flow up. That second half needs a
    /// live device and an initialised apartment, so it is exercised by running
    /// against real hardware rather than here.
    #[test]
    fn notification_callbacks_enqueue_owned_events() {
        let (tx, rx) = unbounded();
        let (raw_tx, raw_rx) = unbounded();
        let client: IMMNotificationClient = DeviceNotifySink { tx, raw_tx }.into();
        let id = wide_nul(TEST_ID);

        // SAFETY: `client` is our own object, not a foreign one, and `id` is a
        // NUL-terminated wide string that outlives every call below — exactly
        // the contract the audio service follows when it calls these methods.
        unsafe {
            client.OnDeviceAdded(PCWSTR(id.as_ptr())).unwrap();
            client
                .OnDeviceStateChanged(PCWSTR(id.as_ptr()), DEVICE_STATE_UNPLUGGED)
                .unwrap();
            client
                .OnDefaultDeviceChanged(eRender, eMultimedia, PCWSTR(id.as_ptr()))
                .unwrap();
            client
                .OnDefaultDeviceChanged(eCapture, eConsole, PCWSTR::null())
                .unwrap();
            client.OnDeviceRemoved(PCWSTR(id.as_ptr())).unwrap();
        }

        match raw_rx.try_recv().expect("DeviceAdded") {
            RawCoreEvent::DeviceAdded { id } => assert_eq!(&*id, TEST_ID),
            _ => panic!("expected DeviceAdded"),
        }
        match raw_rx.try_recv().expect("DeviceStateChanged") {
            RawCoreEvent::DeviceStateChanged { id, state } => {
                assert_eq!(&*id, TEST_ID);
                assert_eq!(state, EndpointState::Unplugged);
            }
            _ => panic!("expected DeviceStateChanged"),
        }
        // The removal comes after the state change on the same channel, so
        // the core can never hand the reducer a state change for a device
        // already reported gone.
        match raw_rx.try_recv().expect("DeviceRemoved") {
            RawCoreEvent::DeviceRemoved { id } => assert_eq!(&*id, TEST_ID),
            _ => panic!("expected DeviceRemoved"),
        }
        assert!(
            raw_rx.try_recv().is_err(),
            "only the device callbacks use the internal channel here"
        );
        match rx.try_recv().expect("DefaultEndpointChanged") {
            AudioEvent::DefaultEndpointChanged { flow, role, id } => {
                assert_eq!(flow, DataFlow::Render);
                assert_eq!(role, Role::Multimedia);
                assert_eq!(id.as_deref(), Some(TEST_ID));
            }
            _ => panic!("expected DefaultEndpointChanged"),
        }
        match rx
            .try_recv()
            .expect("DefaultEndpointChanged with no device")
        {
            AudioEvent::DefaultEndpointChanged { flow, role, id } => {
                assert_eq!(flow, DataFlow::Capture);
                assert_eq!(role, Role::Console);
                assert!(id.is_none(), "a null device id must become None");
            }
            _ => panic!("expected DefaultEndpointChanged"),
        }
        assert!(rx.try_recv().is_err(), "no extra events expected");
    }

    #[test]
    fn property_changes_are_not_forwarded_yet() {
        let (tx, rx) = unbounded();
        let (raw_tx, raw_rx) = unbounded();
        let client: IMMNotificationClient = DeviceNotifySink { tx, raw_tx }.into();
        let id = wide_nul(TEST_ID);

        // SAFETY: as above — our own object, and `id` outlives the call.
        unsafe {
            client
                .OnPropertyValueChanged(PCWSTR(id.as_ptr()), PKEY_Device_FriendlyName)
                .unwrap();
        }

        assert!(rx.try_recv().is_err(), "property changes emit no event yet");
        assert!(
            raw_rx.try_recv().is_err(),
            "property changes need no core-thread follow-up either"
        );
    }

    const TEST_INSTANCE: &str = "{0.0.0.00000000}.{1111}|\\Device\\HarddiskVolume4\\a.exe%b{2222}";

    fn test_sink() -> (IAudioSessionEvents, Receiver<AudioEvent>) {
        let (sink, rx, _raw) = test_sink_with_raw();
        (sink, rx)
    }

    fn test_sink_with_raw() -> (
        IAudioSessionEvents,
        Receiver<AudioEvent>,
        Receiver<RawCoreEvent>,
    ) {
        let (tx, rx) = unbounded();
        let (raw_tx, raw_rx) = unbounded();
        let instance: SessionInstanceId = Arc::from(TEST_INSTANCE);
        let events = Arc::new(SessionEventGate::closed(tx));
        events.open();
        let sink: IAudioSessionEvents = SessionEventSink {
            instance,
            events,
            raw_tx,
        }
        .into();
        (sink, rx, raw_rx)
    }

    /// An expiry or a disconnect asks the core thread to release the
    /// session's handle; other state changes do not.
    #[test]
    fn an_ended_session_asks_the_core_to_release_its_handle() {
        let ended = |raw: &Receiver<RawCoreEvent>| -> Vec<String> {
            raw.try_iter()
                .map(|event| match event {
                    RawCoreEvent::SessionEnded { instance } => instance.to_string(),
                    _ => panic!("only SessionEnded is expected"),
                })
                .collect()
        };

        let (sink, _rx, raw) = test_sink_with_raw();
        // SAFETY: our own object, called the way the audio service calls it.
        unsafe {
            sink.OnStateChanged(AudioSessionStateActive).unwrap();
            sink.OnStateChanged(AudioSessionStateInactive).unwrap();
        }
        assert!(ended(&raw).is_empty(), "a live session keeps its handle");
        // SAFETY: as above.
        unsafe { sink.OnStateChanged(AudioSessionStateExpired).unwrap() };
        assert_eq!(ended(&raw), [TEST_INSTANCE]);

        let (sink, _rx, raw) = test_sink_with_raw();
        // SAFETY: as above.
        unsafe {
            sink.OnSessionDisconnected(DisconnectReasonDeviceRemoval)
                .unwrap()
        };
        assert_eq!(ended(&raw), [TEST_INSTANCE]);
    }

    /// Echo filtering (R3): a volume change carrying our process-wide event
    /// context is our own write and must be reported as such; anything else —
    /// another application's context, or no context at all — is a user action.
    #[test]
    fn session_volume_callback_flags_only_our_own_writes() {
        let ours = init_event_context().expect("event context");
        let foreign = GUID::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
        assert_ne!(ours, foreign);

        let (sink, rx) = test_sink();

        // SAFETY: `sink` is our own object, not a foreign one, and both GUIDs
        // are stack values that outlive the calls — exactly the contract the
        // audio service follows when it invokes this method.
        unsafe {
            sink.OnSimpleVolumeChanged(0.42, false, &ours).unwrap();
            sink.OnSimpleVolumeChanged(0.13, true, &foreign).unwrap();
            sink.OnSimpleVolumeChanged(0.99, false, std::ptr::null())
                .unwrap();
        }

        let expected = [
            (0.42_f32, false, true),
            (0.13, true, false),
            (0.99, false, false),
        ];
        for (volume, muted, own_change) in expected {
            match rx.try_recv().expect("SessionVolumeChanged") {
                AudioEvent::SessionVolumeChanged {
                    instance,
                    volume: got_volume,
                    muted: got_muted,
                    own_change: got_own,
                } => {
                    assert_eq!(&*instance, TEST_INSTANCE);
                    assert_eq!(got_volume, volume);
                    assert_eq!(got_muted, muted);
                    assert_eq!(got_own, own_change, "own_change for volume {volume}");
                }
                _ => panic!("expected SessionVolumeChanged"),
            }
        }
        assert!(rx.try_recv().is_err(), "no extra events expected");
    }

    #[test]
    fn session_state_and_disconnect_callbacks_map_to_events() {
        let (sink, rx) = test_sink();
        let text = wide_nul("whatever");

        // SAFETY: our own object; `text` is a NUL-terminated wide string that
        // outlives every call, and the channel slice is a live stack array.
        unsafe {
            sink.OnStateChanged(AudioSessionStateActive).unwrap();
            sink.OnSessionDisconnected(DisconnectReasonFormatChanged)
                .unwrap();
            sink.OnDisplayNameChanged(PCWSTR(text.as_ptr()), std::ptr::null())
                .unwrap();
            sink.OnIconPathChanged(PCWSTR(text.as_ptr()), std::ptr::null())
                .unwrap();
            sink.OnChannelVolumeChanged(&[0.5_f32, 0.5], 0, std::ptr::null())
                .unwrap();
            sink.OnGroupingParamChanged(std::ptr::null(), std::ptr::null())
                .unwrap();
        }

        match rx.try_recv().expect("SessionStateChanged") {
            AudioEvent::SessionStateChanged { instance, state } => {
                assert_eq!(&*instance, TEST_INSTANCE);
                assert_eq!(state, SessionState::Active);
            }
            _ => panic!("expected SessionStateChanged"),
        }
        match rx.try_recv().expect("SessionDisconnected") {
            AudioEvent::SessionDisconnected { instance, reason } => {
                assert_eq!(&*instance, TEST_INSTANCE);
                assert_eq!(reason, DisconnectReason::FormatChanged);
            }
            _ => panic!("expected SessionDisconnected"),
        }
        assert!(
            rx.try_recv().is_err(),
            "display name, icon, per-channel and grouping changes emit no event"
        );
    }

    #[test]
    fn session_notification_callback_ignores_a_null_session() {
        let (tx, rx) = unbounded::<RawCoreEvent>();
        let endpoint: EndpointId = Arc::from(TEST_ID);
        let notifier: IAudioSessionNotification = SessionNotifier { endpoint, tx }.into();

        // SAFETY: our own object; a null session is what the audio service
        // would pass if it had nothing to announce, and must not be
        // dereferenced.
        unsafe {
            notifier
                .OnSessionCreated(None::<&IAudioSessionControl>)
                .unwrap();
        }

        assert!(rx.try_recv().is_err(), "a null session enqueues nothing");
    }

    #[test]
    fn session_state_conversion_covers_every_documented_value() {
        assert_eq!(
            SessionState::from(AudioSessionStateActive),
            SessionState::Active
        );
        assert_eq!(
            SessionState::from(AudioSessionStateInactive),
            SessionState::Inactive
        );
        assert_eq!(
            SessionState::from(AudioSessionStateExpired),
            SessionState::Expired
        );
        assert_eq!(
            SessionState::from(AudioSessionState(99)),
            SessionState::Inactive,
            "an unknown state must not be reported as active"
        );
    }

    #[test]
    fn disconnect_reason_conversion_covers_every_documented_value() {
        let pairs = [
            (
                DisconnectReasonDeviceRemoval,
                DisconnectReason::DeviceRemoval,
            ),
            (
                DisconnectReasonServerShutdown,
                DisconnectReason::ServerShutdown,
            ),
            (
                DisconnectReasonFormatChanged,
                DisconnectReason::FormatChanged,
            ),
            (
                DisconnectReasonSessionLogoff,
                DisconnectReason::SessionLogoff,
            ),
            (
                DisconnectReasonSessionDisconnected,
                DisconnectReason::SessionDisconnected,
            ),
            (
                DisconnectReasonExclusiveModeOverride,
                DisconnectReason::ExclusiveModeOverride,
            ),
        ];
        for (raw, expected) in pairs {
            assert_eq!(DisconnectReason::from(raw), expected);
        }
        assert_eq!(
            DisconnectReason::from(AudioSessionDisconnectReason(99)),
            DisconnectReason::ServerShutdown
        );
    }

    #[test]
    fn process_key_falls_back_to_the_session_identifier_then_to_the_pid() {
        // pid 0 is never a real application session, so `OpenProcess` is not
        // even attempted and the identifier is used instead.
        let identifier =
            "{0.0.0.00000000}.{abcd}|\\Device\\HarddiskVolume4\\Program Files\\Spotify\\Spotify.EXE%b{ef01}";
        assert_eq!(&*resolve_process_key(0, Some(identifier)), "spotify.exe");
        assert_eq!(&*resolve_process_key(0, None), "pid:0");
        assert_eq!(&*resolve_process_key(0, Some("no path here")), "pid:0");
    }

    #[test]
    fn executable_name_is_recovered_from_a_session_identifier() {
        assert_eq!(
            exe_name_from_session_identifier("{0.0.0}.{1}|\\Device\\Harddisk\\Chrome.exe%b{2}")
                .as_deref(),
            Some("chrome.exe")
        );
        assert_eq!(
            exe_name_from_session_identifier("{0.0.0}.{1}|\\Device\\Harddisk\\Chrome.exe")
                .as_deref(),
            Some("chrome.exe")
        );
        assert_eq!(
            exe_name_from_session_identifier("{0.0.0}.{1}|\\Device\\Harddisk\\something%b{2}"),
            None,
            "only an .exe path is a usable process key"
        );
        assert_eq!(exe_name_from_session_identifier(""), None);
    }

    #[test]
    fn file_names_are_lowercased_and_stripped_of_their_directory() {
        assert_eq!(
            file_name_lowercase("C:\\Program Files\\App\\App.EXE").as_deref(),
            Some("app.exe")
        );
        assert_eq!(file_name_lowercase("App.exe").as_deref(), Some("app.exe"));
        assert_eq!(file_name_lowercase("C:\\dir\\"), None);
        assert_eq!(file_name_lowercase(""), None);
    }

    /// What a scripted session does the moment its callbacks are registered.
    #[derive(Clone, Copy)]
    enum OnRegister {
        Nothing,
        /// Moves to this state, and says so through the callbacks.
        State(AudioSessionState),
        /// Its application sets this level, and the callbacks say so.
        Volume(f32),
    }

    /// A session control as the audio service hands one out, scripted: it
    /// answers `GetState` and `GetMasterVolume` from its fields, and changes
    /// as `on_register` says the moment callbacks are registered, which is
    /// what a session does when it changes in the instant between being
    /// hooked and being read. [`Self::change_state`] and
    /// [`Self::change_volume`] change it later, through the same callbacks.
    #[implement(IAudioSessionControl2, ISimpleAudioVolume)]
    struct ScriptedSession {
        state: Mutex<AudioSessionState>,
        volume: Mutex<f32>,
        on_register: OnRegister,
        /// The registered callbacks, until they are unregistered.
        sink: Mutex<Option<IAudioSessionEvents>>,
        registered: AtomicUsize,
        unregistered: AtomicUsize,
        /// A gate whose lock must never be held while one of this session's
        /// methods runs: a callback the audio service delivers then would
        /// wait on it, and the service may hold a lock the method needs.
        watched_gate: Mutex<Option<Arc<SessionEventGate>>>,
        /// Methods called while the watched gate was locked, and in all.
        calls_under_gate_lock: AtomicUsize,
        reads: AtomicUsize,
        /// A level its application sets while `GetMute` is being answered,
        /// once: a change that comes after the level was read.
        set_during_mute_read: Mutex<Option<f32>>,
    }

    impl ScriptedSession {
        fn new(state: AudioSessionState, on_register: OnRegister) -> Self {
            Self {
                state: Mutex::new(state),
                volume: Mutex::new(0.5),
                on_register,
                sink: Mutex::new(None),
                registered: AtomicUsize::new(0),
                unregistered: AtomicUsize::new(0),
                watched_gate: Mutex::new(None),
                calls_under_gate_lock: AtomicUsize::new(0),
                reads: AtomicUsize::new(0),
                set_during_mute_read: Mutex::new(None),
            }
        }

        fn watch_gate(&self, gate: &Arc<SessionEventGate>) {
            *self.watched_gate.lock().unwrap() = Some(Arc::clone(gate));
        }

        /// Notes a read, and whether the watched gate's lock was held.
        fn read(&self) {
            self.reads.fetch_add(1, AtomicOrdering::SeqCst);
            let gate = self.watched_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                if gate.held.try_lock().is_err() {
                    self.calls_under_gate_lock
                        .fetch_add(1, AtomicOrdering::SeqCst);
                }
            }
        }

        fn registered_sink(&self) -> IAudioSessionEvents {
            self.sink
                .lock()
                .unwrap()
                .clone()
                .expect("callbacks registered")
        }

        fn change_state(&self, state: AudioSessionState) {
            *self.state.lock().unwrap() = state;
            // SAFETY: our own sink, called the way the audio service calls it.
            unsafe { self.registered_sink().OnStateChanged(state) }.unwrap();
        }

        fn change_volume(&self, volume: f32) {
            *self.volume.lock().unwrap() = volume;
            // SAFETY: as above; a null context is another application's write.
            unsafe {
                self.registered_sink()
                    .OnSimpleVolumeChanged(volume, false, std::ptr::null())
            }
            .unwrap();
        }

        fn disconnect(&self) {
            // SAFETY: as above.
            unsafe {
                self.registered_sink()
                    .OnSessionDisconnected(DisconnectReasonDeviceRemoval)
            }
            .unwrap();
        }
    }

    /// A string the caller frees with `CoTaskMemFree`, as COM hands them out.
    fn co_task_string(text: &str) -> PWSTR {
        let wide = wide_nul(text);
        let bytes = wide.len() * std::mem::size_of::<u16>();
        // SAFETY: a fresh allocation of `bytes`, filled with exactly that
        // many bytes; ownership passes to the caller.
        unsafe {
            let raw = CoTaskMemAlloc(bytes).cast::<u16>();
            assert!(!raw.is_null(), "CoTaskMemAlloc");
            std::ptr::copy_nonoverlapping(wide.as_ptr(), raw, wide.len());
            PWSTR(raw)
        }
    }

    fn not_implemented<T>() -> ComResult<T> {
        Err(ComError::from_hresult(E_NOTIMPL))
    }

    #[allow(non_snake_case)]
    impl IAudioSessionControl_Impl for ScriptedSession_Impl {
        fn GetState(&self) -> ComResult<AudioSessionState> {
            self.read();
            Ok(*self.state.lock().unwrap())
        }
        fn GetDisplayName(&self) -> ComResult<PWSTR> {
            not_implemented()
        }
        fn SetDisplayName(&self, _value: &PCWSTR, _context: *const GUID) -> ComResult<()> {
            not_implemented()
        }
        fn GetIconPath(&self) -> ComResult<PWSTR> {
            not_implemented()
        }
        fn SetIconPath(&self, _value: &PCWSTR, _context: *const GUID) -> ComResult<()> {
            not_implemented()
        }
        fn GetGroupingParam(&self) -> ComResult<GUID> {
            not_implemented()
        }
        fn SetGroupingParam(&self, _param: *const GUID, _context: *const GUID) -> ComResult<()> {
            not_implemented()
        }
        fn RegisterAudioSessionNotification(
            &self,
            sink: Ref<'_, IAudioSessionEvents>,
        ) -> ComResult<()> {
            let sink = sink.ok()?;
            *self.sink.lock().unwrap() = Some(sink.clone());
            self.registered.fetch_add(1, AtomicOrdering::SeqCst);
            match self.on_register {
                OnRegister::Nothing => {}
                OnRegister::State(state) => self.change_state(state),
                OnRegister::Volume(volume) => self.change_volume(volume),
            }
            Ok(())
        }
        fn UnregisterAudioSessionNotification(
            &self,
            sink: Ref<'_, IAudioSessionEvents>,
        ) -> ComResult<()> {
            let sink = sink.ok()?;
            let mut registered = self.sink.lock().unwrap();
            if registered.as_ref() != Some(sink) {
                return Err(ComError::from_hresult(E_INVALIDARG));
            }
            *registered = None;
            self.unregistered.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(())
        }
    }

    #[allow(non_snake_case)]
    impl IAudioSessionControl2_Impl for ScriptedSession_Impl {
        fn GetSessionIdentifier(&self) -> ComResult<PWSTR> {
            Ok(co_task_string("{0.0.0.00000000}.{1111}|test.exe%b{2222}"))
        }
        fn GetSessionInstanceIdentifier(&self) -> ComResult<PWSTR> {
            Ok(co_task_string(TEST_INSTANCE))
        }
        fn GetProcessId(&self) -> ComResult<u32> {
            Ok(std::process::id())
        }
        fn IsSystemSoundsSession(&self) -> windows_core::HRESULT {
            S_FALSE
        }
        fn SetDuckingPreference(&self, _optout: BOOL) -> ComResult<()> {
            not_implemented()
        }
    }

    #[allow(non_snake_case)]
    impl ISimpleAudioVolume_Impl for ScriptedSession_Impl {
        fn SetMasterVolume(&self, _level: f32, _context: *const GUID) -> ComResult<()> {
            not_implemented()
        }
        fn GetMasterVolume(&self) -> ComResult<f32> {
            self.read();
            Ok(*self.volume.lock().unwrap())
        }
        fn SetMute(&self, _mute: BOOL, _context: *const GUID) -> ComResult<()> {
            not_implemented()
        }
        fn GetMute(&self) -> ComResult<BOOL> {
            self.read();
            let later = self.set_during_mute_read.lock().unwrap().take();
            if let Some(volume) = later {
                self.change_volume(volume);
            }
            Ok(false.into())
        }
    }

    /// Hooks `session` the way the core thread does, on its own channels.
    fn hook_scripted(
        session: &ComObject<ScriptedSession>,
    ) -> (
        Option<(SessionInfo, SessionHandle)>,
        Receiver<AudioEvent>,
        Receiver<RawCoreEvent>,
    ) {
        let (tx, rx) = unbounded();
        let (raw_tx, raw_rx) = unbounded();
        let endpoint: EndpointId = Arc::from(TEST_ID);
        let control: IAudioSessionControl = session
            .to_interface::<IAudioSessionControl2>()
            .cast()
            .expect("the base interface");
        let hooked = hook_session(&endpoint, control, &tx, &raw_tx).expect("hook");
        (hooked, rx, raw_rx)
    }

    /// A session that expires between its first reading and the
    /// registration of its callbacks is not kept: its callbacks are
    /// unregistered at once, and the reducer never hears of it.
    #[test]
    fn a_session_that_expires_while_it_is_hooked_is_released() {
        let session = ComObject::new(ScriptedSession::new(
            AudioSessionStateInactive,
            OnRegister::State(AudioSessionStateExpired),
        ));
        let (hooked, rx, _raw) = hook_scripted(&session);

        assert!(hooked.is_none(), "an expired session is not kept");
        assert_eq!(session.registered.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(
            session.unregistered.load(AtomicOrdering::SeqCst),
            1,
            "no dead handle stays registered"
        );
        assert!(
            rx.try_recv().is_err(),
            "nothing reaches the reducer about a session it never saw"
        );
    }

    /// Announces a hooked session as `on_session_created` does and returns
    /// what reaches the reducer, in order.
    fn announce(
        info: SessionInfo,
        handle: &SessionHandle,
        rx: &Receiver<AudioEvent>,
    ) -> Vec<AudioEvent> {
        announce_session(&handle.events.tx, info, handle);
        rx.try_iter().collect()
    }

    /// A session that starts playing between its first reading and the
    /// registration of its callbacks is announced as playing, so its
    /// application's preferred output is applied at once. Its callback about
    /// it is not sent after the announcement: the reading already says so,
    /// and a second Active would only route the session again.
    #[test]
    fn a_session_that_starts_playing_while_it_is_hooked_is_announced_playing() {
        let session = ComObject::new(ScriptedSession::new(
            AudioSessionStateInactive,
            OnRegister::State(AudioSessionStateActive),
        ));
        let (hooked, rx, _raw) = hook_scripted(&session);

        let (info, handle) = hooked.expect("a live session is kept");
        assert_eq!(info.state, SessionState::Active);
        assert_eq!(info.volume, 0.5);
        assert!(
            rx.try_recv().is_err(),
            "the callback is held until the session is announced"
        );

        let events = announce(info, &handle, &rx);
        assert!(
            matches!(
                events.as_slice(),
                [AudioEvent::SessionCreated { session, .. }]
                    if session.state == SessionState::Active
            ),
            "the reading already covers the held Active"
        );

        drop(handle);
        assert_eq!(session.unregistered.load(AtomicOrdering::SeqCst), 1);
    }

    /// An application that sets its own level while its session is hooked
    /// is announced at that level, and the callback about it is not sent
    /// after the announcement as a change someone just made: the reducer
    /// would record it over the saved level the announcement restores.
    #[test]
    fn a_volume_change_held_while_hooking_is_not_replayed() {
        let session = ComObject::new(ScriptedSession::new(
            AudioSessionStateActive,
            OnRegister::Volume(0.3),
        ));
        let (hooked, rx, _raw) = hook_scripted(&session);
        let (info, handle) = hooked.expect("kept");
        assert_eq!(info.volume, 0.3);

        let events = announce(info, &handle, &rx);
        assert!(
            matches!(
                events.as_slice(),
                [AudioEvent::SessionCreated { session, .. }] if session.volume == 0.3
            ),
            "only the announcement reaches the reducer"
        );
    }

    /// A change after the reading but before the announcement reaches the
    /// reducer after it: the state as a state change, the level as a
    /// reading, which a restore in flight does not record. Later changes go
    /// straight through, as changes.
    #[test]
    fn a_change_after_the_reading_follows_the_announcement_as_a_reading() {
        let session = ComObject::new(ScriptedSession::new(
            AudioSessionStateInactive,
            OnRegister::Nothing,
        ));
        let (hooked, rx, _raw) = hook_scripted(&session);
        let (info, handle) = hooked.expect("kept");
        session.change_state(AudioSessionStateActive);
        session.change_volume(0.2);
        assert!(rx.try_recv().is_err(), "held until the announcement");

        let events = announce(info, &handle, &rx);
        assert!(
            matches!(
                events.as_slice(),
                [
                    AudioEvent::SessionCreated { session, .. },
                    AudioEvent::SessionStateChanged {
                        state: SessionState::Active,
                        ..
                    },
                    AudioEvent::SessionVolumeRead { volume, muted: false, .. },
                ] if session.state == SessionState::Inactive
                    && session.volume == 0.5
                    && *volume == 0.2
            ),
            "the reducer's last word is the latest state and level"
        );

        session.change_volume(0.7);
        let later: Vec<AudioEvent> = rx.try_iter().collect();
        assert!(matches!(
            later.as_slice(),
            [AudioEvent::SessionVolumeChanged {
                volume,
                own_change: false,
                ..
            }] if *volume == 0.7
        ));
    }

    /// A disconnect held while the session is hooked is still sent after
    /// the announcement, so the reducer drops the row it just added.
    #[test]
    fn a_disconnect_held_while_hooking_is_still_sent() {
        let session = ComObject::new(ScriptedSession::new(
            AudioSessionStateActive,
            OnRegister::Nothing,
        ));
        let (hooked, rx, _raw) = hook_scripted(&session);
        let (info, handle) = hooked.expect("kept");
        session.disconnect();

        let events = announce(info, &handle, &rx);
        assert!(matches!(
            events.as_slice(),
            [
                AudioEvent::SessionCreated { .. },
                AudioEvent::SessionDisconnected { .. },
            ]
        ));
    }

    /// The session is read again when it is announced, but never while the
    /// gate's lock is held: a callback waits on that lock, and the audio
    /// service may deliver one while holding a lock the reads need.
    #[test]
    fn no_session_method_runs_while_the_gate_is_locked() {
        let session = ComObject::new(ScriptedSession::new(
            AudioSessionStateInactive,
            OnRegister::Nothing,
        ));
        let (hooked, rx, _raw) = hook_scripted(&session);
        let (info, handle) = hooked.expect("kept");
        session.change_volume(0.2);
        session.watch_gate(&handle.events);
        let before = session.reads.load(AtomicOrdering::SeqCst);

        announce(info, &handle, &rx);
        assert!(
            session.reads.load(AtomicOrdering::SeqCst) > before,
            "the session is read again"
        );
        assert_eq!(
            session.calls_under_gate_lock.load(AtomicOrdering::SeqCst),
            0
        );
    }

    /// A callback that comes while the session is read again, after the
    /// level was read, may be newer than the reading: it is still sent, as
    /// a reading, so the reducer ends on the latest level. One the reading
    /// already holds is not repeated.
    #[test]
    fn a_change_during_the_second_reading_is_sent_as_a_reading() {
        let session = ComObject::new(ScriptedSession::new(
            AudioSessionStateInactive,
            OnRegister::Nothing,
        ));
        let (hooked, rx, _raw) = hook_scripted(&session);
        let (info, handle) = hooked.expect("kept");
        session.change_state(AudioSessionStateActive);
        *session.set_during_mute_read.lock().unwrap() = Some(0.9);

        let events = announce(info, &handle, &rx);
        assert!(
            matches!(
                events.as_slice(),
                [
                    AudioEvent::SessionCreated { .. },
                    AudioEvent::SessionStateChanged {
                        state: SessionState::Active,
                        ..
                    },
                    AudioEvent::SessionVolumeRead { volume, .. },
                ] if *volume == 0.9
            ),
            "the Active held before the reading is sent once, the later level as a reading"
        );
    }

    /// Settling sends a change held after the reading only where it differs
    /// from what the reducer was told by then.
    #[test]
    fn settling_repeats_nothing_the_reducer_already_has() {
        let reported = SessionInfo {
            instance: Arc::from(TEST_INSTANCE),
            process: ProcessKey::from("a.exe"),
            pid: 1,
            endpoint: Arc::from(TEST_ID),
            volume: 0.5,
            muted: false,
            state: SessionState::Inactive,
        };
        let state = |state| AudioEvent::SessionStateChanged {
            instance: Arc::from(TEST_INSTANCE),
            state,
        };
        let volume = |volume| AudioEvent::SessionVolumeChanged {
            instance: Arc::from(TEST_INSTANCE),
            volume,
            muted: false,
            own_change: false,
        };
        let held = vec![
            volume(0.3),
            state(SessionState::Active),
            state(SessionState::Active),
            volume(0.5),
        ];
        // Read after the first two: Active, at 0.3.
        let events =
            settle_held_events(&reported, SessionState::Active, Some((0.3, false)), held, 2);
        let told: Vec<String> = events
            .iter()
            .map(|event| match event {
                AudioEvent::SessionStateChanged { state, .. } => format!("{state:?}"),
                AudioEvent::SessionVolumeRead { volume, .. } => format!("read {volume}"),
                _ => "other".to_owned(),
            })
            .collect();
        assert_eq!(told, ["Active", "read 0.3", "read 0.5"]);
    }

    /// The gate holds events in order while closed, sends them in that order
    /// when opened, and lets later ones straight through; a gate never
    /// opened sends nothing.
    #[test]
    fn the_session_event_gate_replays_held_events_in_order() {
        let state = |state| AudioEvent::SessionStateChanged {
            instance: Arc::from(TEST_INSTANCE),
            state,
        };
        let states = |rx: &Receiver<AudioEvent>| -> Vec<SessionState> {
            rx.try_iter()
                .map(|event| match event {
                    AudioEvent::SessionStateChanged { state, .. } => state,
                    _ => panic!("only state changes are sent here"),
                })
                .collect()
        };

        let (tx, rx) = unbounded();
        let gate = SessionEventGate::closed(tx);
        gate.send(state(SessionState::Active));
        gate.send(state(SessionState::Inactive));
        assert!(states(&rx).is_empty());
        gate.open();
        assert_eq!(states(&rx), [SessionState::Active, SessionState::Inactive]);
        gate.send(state(SessionState::Active));
        assert_eq!(states(&rx), [SessionState::Active]);
        gate.open();
        assert!(states(&rx).is_empty(), "opening twice sends nothing again");

        let (tx, rx) = unbounded();
        let gate = SessionEventGate::closed(tx);
        gate.send(state(SessionState::Expired));
        drop(gate);
        assert!(states(&rx).is_empty());
    }

    /// An idle session that stays idle is announced idle and stays hooked
    /// until its handle goes.
    #[test]
    fn an_idle_session_is_hooked_idle() {
        let session = ComObject::new(ScriptedSession::new(
            AudioSessionStateInactive,
            OnRegister::Nothing,
        ));
        let (hooked, rx, _raw) = hook_scripted(&session);

        let (info, handle) = hooked.expect("kept");
        assert_eq!(info.state, SessionState::Inactive);
        assert_eq!(session.unregistered.load(AtomicOrdering::SeqCst), 0);
        assert!(rx.try_recv().is_err());
        drop(handle);
        assert_eq!(session.unregistered.load(AtomicOrdering::SeqCst), 1);
    }
}
