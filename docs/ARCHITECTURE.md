# Resonance — Architecture

Kept current as the implementation progresses. See ADR-0001 (language),
ADR-0002 (the undocumented `IPolicyConfig` API), ADR-0003 (UI framework),
ADR-0004 (the overlay memory budget), ADR-0005 (the corner widget),
ADR-0006 (per-app routing through the undocumented `AudioPolicyConfig`),
ADR-0007 (recording devices, and why their levels are never saved),
ADR-0008 (device priority: when a choice made by hand wins, and why the
rules apply at startup) and ADR-0009 (the opt-in update check: what it
sends, and why WinHTTP) for the reasoning behind the choices below.

## Problem

WASAPI keeps per-application (audio session) volume/mute state attached to
the physical endpoint the session was created on. When the default
playback endpoint changes, Windows does not restore each running
application's volume/mute according to a per-endpoint profile. Resonance
is a lightweight background tool that maintains that profile itself: it
observes live sessions, records user-initiated volume/mute changes per
endpoint, and re-applies the right profile whenever the default endpoint
changes or a new session appears — surfaced through a small always-on-top
overlay, a tray icon, and configurable global keyboard shortcuts: one that
shows the overlay, one that moves to the next output device, and one per
device. Recording devices are listed and can be made the default input,
but their levels are not saved: Windows ties a capture session's level to
the microphone's own (see "Recording devices" below).

## Component diagram

```mermaid
flowchart LR
    subgraph OS["Windows Audio Stack"]
        AudioSrv[AudioSrv / WASAPI]
        Policy[IPolicyConfig - undocumented, switching feature]
        AppPolicy[AudioPolicyConfig factory - undocumented, app-routing feature]
    end

    subgraph Core["Audio Core thread (MTA, CoInitializeEx COINIT_MULTITHREADED)"]
        Enum[IMMDeviceEnumerator]
        DevNotif[IMMNotificationClient impl]
        SessMgr[IAudioSessionManager2 per endpoint]
        SessNotif[IAudioSessionNotification impl]
        SessEv[IAudioSessionEvents impl per session]
        Registry[SessionRegistry: instance_id -> SessionHandle]
        Applier[VolumeApplier: ISimpleAudioVolume + own EventContext GUID]
        PolicyImpl[PolicyConfig::set_default]
        RouterImpl[AppRouter::set/clear_process_endpoint]
    end

    subgraph Reducer["Reducer thread"]
        Store[ProfileStore in-memory authoritative]
        Manager[StateManager: reducer + restore algorithm]
        Debounce[300ms write-behind debounce]
        Gen[switch_generation: drops stale Dispatch commands]
    end

    subgraph Persist["Persistence thread"]
        Repo[ProfileRepository trait]
        Json[JsonFileRepository: tmp write + fsync + rename, .bak fallback]
    end

    subgraph UITh["UI-owning thread (main)"]
        Overlay["eframe::run_native — only while the overlay is open"]
        Bridge[Snapshot receiver + UiCommand sender]
    end

    subgraph TrayTh["Tray thread (independent Win32 message loop)"]
        Tray[Tray icon + menu]
    end

    subgraph HotkeyTh["Hotkey thread (independent Win32 message loop)"]
        Hotkey["RegisterHotKey / WM_HOTKEY, one id per shortcut"]
    end

    subgraph ToastTh["Toast thread (independent Win32 message loop, started on first use)"]
        Toast["Click-through layered window"]
    end

    subgraph WidgetTh["Corner widget thread (independent Win32 message loop)"]
        Widget["Layered window, badge + device list"]
    end

    AudioSrv -- COM callbacks on arbitrary MTA threads --> DevNotif
    AudioSrv -- COM callbacks --> SessNotif
    AudioSrv -- COM callbacks --> SessEv
    DevNotif -- AudioEvent via crossbeam --> Manager
    SessNotif -- AudioEvent --> Manager
    SessEv -- AudioEvent --> Manager
    Manager --> Store
    Manager -- CoreCommand: ApplyVolume/SetDefault/Resync --> Applier
    Applier --> AudioSrv
    PolicyImpl --> Policy
    Manager -- CoreCommand: SetDefaultEndpoint --> PolicyImpl
    RouterImpl --> AppPolicy
    Manager -- CoreCommand: Set/ClearProcessEndpoint --> RouterImpl
    Manager -- Snapshot clone --> Bridge
    Bridge -- UiCommand --> Manager
    Store -- dirty --> Debounce
    Debounce -- persist request --> Repo
    Repo --> Json
    Overlay --> Bridge
    Tray -- ToggleOverlay / Quit / settings --> Bridge
    Hotkey -- ToggleOverlay / SwitchEndpoint --> Bridge
    Hotkey -- switch confirmation --> Toast
    Widget -- ToggleOverlay --> Bridge
```

## Threads and ownership

| Thread | COM apartment | Owns | Receives | Sends |
|---|---|---|---|---|
| **Audio Core** | MTA | All COM interface pointers, session registry, volume applier, process-wide event-context GUID, `PolicyConfig` (behind the `switching` feature), `AppRouter` and its WinRT initialisation (behind the `app-routing` feature) | `CoreCommand` | `AudioEvent` |
| **COM callback threads** (spawned by AudioSrv) | MTA | Nothing — only a cloned event sender | — | `AudioEvent` (enqueue and return immediately) |
| **Reducer** | none | `StateManager` (the live `ProfileStore`, restore logic, `switch_generation` counter, the volume lock's per-session loop limit, the pids routed this run) | `AudioEvent`, `UiCommand` | `CoreCommand`, `Snapshot`, persist requests |
| **Persistence** | none | file handle, last-written hash, `.bak` rotation | persist requests | persist results (logged only) |
| **UI (main)** | STA (winit, only while `eframe::run_native` is actually running) | egui context, the overlay window itself | `Snapshot` | `UiCommand` |
| **Tray** | STA (its own Win32 message loop) | tray icon, its menu | menu clicks | `ToggleOverlay`, `Quit`, `ShowWidget`/`HideWidget`, `SetAutostart` (via a signal channel into the UI thread) |
| **Hotkey** | STA (its own Win32 message loop, `RegisterHotKey`/`WM_HOTKEY`) | every registered global shortcut, each under its own id | `WM_HOTKEY`; a re-registration request (a thread message) whenever a shortcut is recorded, cleared, paused for the recorder or resumed | `ToggleOverlay` (same signal channel); `UiCommand::SwitchEndpoint` directly; a toast to show |
| **Toast** | STA (its own Win32 message loop, started the first time a toast is shown) | one hidden layered window, `WS_EX_LAYERED \| WS_EX_NOACTIVATE \| WS_EX_TRANSPARENT \| WS_EX_TOOLWINDOW \| WS_EX_TOPMOST` | the toast to show (a thread message), its hold and fade timers | nothing |
| **Corner widget** | STA (its own Win32 message loop) | one layered window, `WS_EX_LAYERED \| WS_EX_TOPMOST \| WS_EX_TOOLWINDOW`: a badge at rest, a device list on hover | clicks, `WM_SETTINGCHANGE` | `ToggleOverlay` on a click on the badge or "Open panel"; `UiCommand::SwitchEndpoint` / `SetWidgetPosition` directly; `HideWidget` from its right-click "Hide icon" |
| **Icon worker** | STA (started the first time the overlay asks for an icon, then idle in its queue) | nothing but the shell objects of the extraction in progress | process ids | RGBA pixels of application icons, back to the overlay |
| **Update check** | none (one short-lived thread per "Check now", only while it runs; the automatic check's thread sleeps 20 s, then looks every hour for as long as the process lives) | the WinHTTP session, connection and request of the check in progress | — | `UiCommand::UpdateChecked` / `UpdateFound`; what it found, back to the overlay through `SharedSettings`; a toast, once per release |
| **Release page opener** | STA (one short-lived thread per click on "Open release page") | nothing but the `ShellExecuteW` call | the page's URL | nothing |
| **Profile file worker** | STA (one short-lived thread per export or import, only while it runs) | the Save or Open dialog, owned by the overlay's window; the file being written or read | the backend's reply (`ExportProfiles`, `PreviewImport`) | `UiCommand::ExportProfiles` / `PreviewImport`; the outcome, back to the overlay |

The audio core is its own dedicated thread, explicitly initialized as MTA,
because `RegisterSessionNotification` silently drops session notifications
unless the enumerating application first calls `GetSessionEnumerator` and
`GetCount`, and separately requires COM to have been initialized as MTA on
a non-UI thread — Microsoft's own documentation calls this out explicitly.
No COM interface pointer ever crosses a thread boundary except through one
explicit, narrowly-scoped `unsafe impl Send` wrapper (`MtaSessionControl`)
used to hand a session's `IAudioSessionControl` from the AudioSrv worker
thread that delivers `OnSessionCreated` to the audio core thread — both
sides are in the same MTA apartment, which is what makes this sound; no
other type in the codebase does this.

The tray and hotkey threads are deliberately **not** part of the
`eframe`/`winit` event loop: `eframe::run_native` is only invoked while the
overlay window is actually open, and returns (destroying the GL context)
the moment it closes. This is what keeps idle memory down — see
"Overlay lifecycle" below.

## Overlay lifecycle

Early in development the overlay's `eframe` runtime ran continuously
(hidden host window) so the tray and hotkey always had an event loop to
live on. That cost 65 MB of idle working set — almost entirely graphics
driver/OpenGL ICD residency — for an overlay the user hadn't even opened
yet, blowing past the whole idle budget just to keep a window nobody can
see registered. The fix moves the tray and hotkey onto their own
Win32-native message-loop threads (no `eframe` dependency at all), and
`eframe::run_native` is now called only when `ToggleOverlay` arrives and
returns as soon as the window closes — the overlay's window *is* the root
viewport, not a child of a permanent host. Idle working set with the
overlay never opened: ~14 MB. Opening it costs real, unavoidable OpenGL
driver residency (measured ~76 MB open / ~49 MB closed-after-having-been-
opened-once on this machine's AMD driver) that the ADR-0004 budget
revision accounts for.

## Corner widget

A small, draggable badge docked in a corner of the screen (48 px at rest),
visible by default, that stays on screen for as long as the application
runs (unless hidden). Left-clicking it opens the full overlay panel, the
same action the tray icon and the global shortcut already trigger; resting
the pointer on it grows it into a list of the connected output devices
(32 px rows, the default marked in the accent), each clickable to switch
the default directly, with an "Open panel" footer. In profile-only mode the
list is read-only and says where to change the device instead.
Right-clicking it shows a one-item menu, "Hide icon"; the tray menu's
"Show corner icon" check item and the panel's settings bring it back. See
ADR-0005 for why
this is deliberately **not** rendered through `eframe`/`egui` like the
full panel: a persistent second `eframe` viewport would keep an OpenGL
context resident for most of the application's running time, undoing the
whole point of the overlay's lazy lifecycle above. It is instead a plain
Win32 layered window (`UpdateLayeredWindow`, premultiplied BGRA) on its
own dedicated thread with its own message pump — structurally identical
to how the tray icon and the global hotkey are already built, and costing
nothing while idle for the same reason they do.

## Device shortcuts and the switch toast

Besides the shortcut that shows the panel (`Settings.hotkey`, unchanged),
the user can bind one that moves to the next output device
(`Settings.cycle_hotkey`) and one per device (`Settings.device_hotkeys`,
each an endpoint id and a combination). `ShortcutSet` in `resonance-core`
holds all of them and owns the one rule: no combination is bound twice.
The panel checks it before it registers anything, and the reducer checks
it again before it stores `SetHotkey`, `SetCycleHotkey` or
`SetDeviceHotkey`, refusing a conflict; a hand-edited document that breaks
it keeps the first binding of each combination when it is loaded.

All the shortcuts are registered on the one hotkey thread. A change is
applied there as a difference — a combination still wanted keeps its
registration, new ones are taken before old ones are released — and the
combinations the system refused (another application owns them) are
reported back and shown in the panel. A newly recorded combination the
system refuses is never bound; the shortcut it was meant to replace keeps
working. While the panel's recorder listens every combination is released,
so pressing one this application already uses reaches the recorder and is
reported as taken instead of firing. A combination another application
registered never reaches the recorder at all, so it gives up after ten
seconds — checked before any key is read — says so (keeping a conflict it
already reported) and takes the shortcuts back; it also stops when its
device's row disappears. A combination without a modifier is never bound,
and one found in a stored document is dropped. A post to the hotkey, toast
or widget thread that fails is retried briefly and then reported, never
taken for delivered; such a thread is joined only once it has been told to
quit, and only for a bounded time. A shortcut change the hotkey thread has
not taken in time is withdrawn, so it is never applied late; one it has
taken is waited for only a bounded time, and if it may still land the
wanted state is queued behind it.

A device shortcut resolves its device against the newest snapshot. Only
playback endpoints count: endpoint events and views carry their flow, read
from the device on the core thread (a flow the device will not report stays
unknown, and such an endpoint is never switched or cycled to), and the
reducer lists recording devices apart (`Snapshot.capture_endpoints`), so
they never reach the shortcuts, the cycle or the widget; a device shortcut
for a recording device is refused. Removals reach the reducer through the
core thread too, after any state change reported before them, and the
reducer ignores state changes for an endpoint it saw removed until it is
added again. A device that is not present is left alone; the cycle goes to the
next present device in the panel's tab order, moving on from the pending
device or else from the one holding the configured roles. A device counts
as already the default only when every role a switch changes
(`Settings.switch_roles`) is on it, so the snapshot carries the default for
each role; a role Windows did not report at startup stays unknown. Presses,
snapshots and the confirmation deadline are handled by one state machine on
the snapshot bridge thread (`switching.rs`): a press is followed before its
command leaves, each snapshot is published before it settles the pending
switch, the latest press always replaces a pending one, and a deadline that
has passed is settled before the next press. A switch is confirmed only by
a snapshot whose `role_sequence` (which moves only when Windows reports a
new default for a role) is newer than the request and has every configured
role on the device; after 2.5 s without one it is reported as partly done
if at least one role moved to the device during the request, and as failed
otherwise. The widget, the panel and the reducer all refuse to switch to a
device whose flow is unknown. In profile-only mode nothing is switched. Each outcome is confirmed by a
toast — a switch only once it is confirmed, and a failed one without
naming the device it never reached: the brand mark, a caption and the device's name, in the active
preset and accent, held for 1.2 s and then faded (at once when Windows'
animation effects are off). It is drawn with GDI like the widget — the
painting plumbing both share is `layered.rs` — centred above the widget
when the widget is on screen and near the bottom centre of the work area
otherwise. It cannot take focus or catch a click: besides its extended
styles it answers every hit test with `HTTRANSPARENT` and refuses mouse
activation. Its thread and window exist only once a toast has been shown,
and no bitmap outlives the call that pushes a frame, so at rest it costs a
thread and a hidden window handle.

## Per-application rules

An application row can carry two rules, opened from the row's rules button
(two rails with knobs, next to mute) on a card under the row: "Lock volume"
and "Play on". Only a named program gets them — a `pid:` key is not an
identity — and the system's own sounds (pid 0) are never routed.

- **Volume lock** (`SessionEntry.locked`, per device and application, like
  the level it holds; `UiCommand::SetVolumeLock`). Locking an application
  with no saved level saves the one it has. A change from outside Resonance
  (`own_change: false`) that moves a locked session more than half a percent
  away from the saved volume, or changes its mute, is not recorded: the
  reducer sends the saved level back through the ordinary
  `ApplySessionVolume`, whose echo is tagged as our own. Locking also puts
  every live session of the entry on the saved level at once. The panel
  still moves a locked level; the lock then holds the new one. Each session
  may be put back at most four times within any one second (a sliding
  window, `rules.rs`); past that the lock stands aside for 30 seconds, so an
  application that fights it cannot loop, and the reducer queues a
  `RuleNotice` that the reducer thread logs (the state crate has no logging
  dependency). After the pause the next drift is put back again. A resync's
  reading arrives as its own event (`SessionVolumeRead`): it is not put back
  and does not count, since the restore queued with the resync applies the
  level anyway. A `pid:` entry, which only an older build could have
  stored, never takes part in a lock.
- **Preferred output** (`ProfileStore.apps[process].preferred_endpoint`,
  one per application: an application plays on one output, so a copy per
  device entry could only disagree; `UiCommand::SetPreferredEndpoint`). The
  audio core probes the private `AudioPolicyConfig` factory at startup
  behind the `app-routing` feature (ADR-0006) and reports
  `routing_available`; without it the choice is shown disabled with a note,
  nothing is stored, and a preference kept from an earlier run is not
  published as in effect. Only a present playback device can be chosen.
  Only a playing (`Active`), name-keyed session is routed: an inactive or
  expired session's pid may already belong to another program. The reducer
  sends `SetProcessEndpoint` for each such process of the application once,
  for a new session as it appears or starts playing, and for sessions
  waiting on their device when it comes back. Every change of preference
  is a new intent with a new request id; each command carries its
  application's current id and the core's `ProcessRouteResult` echoes it,
  so only the newest intent's result counts and an older success can never
  settle a newer clear. Each command also names the program: the core opens
  the process, checks that it is running, that its creation time is the one
  recorded when its session was hooked and, where readable, its image, and
  keeps that handle open through both role writes, so the pid cannot be
  handed to another process between the check and the write. The result is
  applied only when both roles were written. What a process instance (pid
  and program) was sent is remembered with its request id, so it never
  suppresses a later intent; a request the core did not apply is forgotten,
  and a session of that process that arrived while it was in flight is
  routed again at once (otherwise the next session asks again, so a
  failing process cannot loop). Choosing Default sends
  `ClearProcessEndpoint` to the routable processes and marks the release
  `clear_pending`; since Windows keeps the override for the application
  itself, that mark is stored and retried at each session until the core
  confirms a release of the newest intent. An existing stream may need to
  reopen before Windows moves it. The core hooks the sessions of a playback
  endpoint that becomes active after startup; when it releases a hook (the
  endpoint left or went away) it reports each of its sessions disconnected,
  so the reducer never keeps rows nothing backs. A `pid:` session never
  gets a saved level restored, on creation or on a switch.

A locked row shows a padlock after its saved mark (a saved row that is not
playing shows it before its level), and a routed row names its output in a
caption ("on Headphones"). A saved level of an application that is not
playing has the same rules button and card. A card belongs to one row (a
session, or a saved level), so two sessions of one program never share one,
and it closes when its row leaves the screen. Without routing the disabled
choice reads "Unavailable", since Windows may still hold an earlier
override. The card's controls are reached by Tab with the usual focus ring;
Escape closes the list of outputs, then the card, then the panel.

## Recording devices

The panel's title bar carries an Output/Input switch (the segmented control
of the design system). On Input the device tabs, the device line and the
application rows show the recording devices instead; each side keeps its
own selected device. See ADR-0007: for a shared-mode capture stream,
Windows ties the session level to the endpoint level, so an application's
microphone level is the microphone's level.

- **Core.** The bootstrap lists the active capture endpoints beside the
  render ones and hooks the sessions of each with the same
  `IAudioSessionManager2` machinery; a recording device added or enabled
  later is hooked too. A capture list that cannot be read is logged and
  skipped, so playback is managed either way. `CoreStartup` carries the
  capture endpoints and the capture default of each role. An expired
  session is never hooked, and a session that expires or is disconnected
  has its handle released at once (its sink posts `SessionEnded` to the
  core thread), for playback and recording alike, so a recorder started and
  closed over and over leaves nothing behind. The reducer drops an expired
  session from the live view at once, as it does a disconnected one. `SessionInfo.state` carries
  whether a session was playing when it was hooked. A session's callbacks
  are registered before its state and level are read, so a session that
  expires in that instant is released at once and never announced, and one
  that starts playing is announced playing. Its callbacks' events wait in
  the session's `SessionEventGate` until the core thread has sent
  `SessionCreated`, so the reducer never drops news of a session it does
  not know yet. They are then settled against a fresh reading rather than
  replayed: a state that differs from the announcement follows as a state
  change, a level as a reading (`SessionVolumeRead`, which a restore in
  flight does not record), and only an expiry or a disconnect is passed on
  as it came. The fresh reading is taken outside the gate's lock, which a
  callback waits on, so no COM call ever runs while a callback is blocked;
  a callback held after the reading started is sent only where it differs
  from what the reducer has, a level again as a reading.
- **Reducer.** Recording devices are kept in the live view with their flow
  and published apart (`capture_endpoints`, `capture_default` for the
  multimedia role, `capture_role_defaults` for all three). Their sessions
  are shown live; a level set from the panel is applied to the sessions it
  names. Nothing is recorded, restored or locked on a recording device
  (`record_entry` refuses one), and a new default input restores nothing
  and starts no switch generation. `SwitchEndpoint` takes a present
  recording device too and sends the configured roles
  (`Settings.switch_roles`); `IPolicyConfig` takes any endpoint id, and an
  id names one flow, so the same call makes a microphone the default input.
- **Storage.** Each stored device records its flow (`EndpointProfile.flow`,
  schema 3), so a remembered microphone is never offered for a device
  shortcut. On disk recording devices sit under `capture_endpoints` and
  playback devices under `endpoints`, so a release that does not know
  recording devices drops them instead of reading them as outputs. A
  remembered device whose stored flow disagrees with what the device
  reports, and one learned from a default-input notification that arrived
  before the device, takes the device's flow; whichever way a device is
  found to record, its levels and locks are dropped. A device listed under
  both keys (a hand-merged file) keeps its playback record.
- **Rules.** Per-app output and the volume lock stay playback rules: a
  session on a recording device is never routed, a recording device is
  never a preferred output, and an input row has no rules card.
- **What stays on the outputs.** The corner widget, the tray, the device
  shortcuts and the "next device" shortcut read the playback list only.
- The Input view carries a note above its rows ("One level for the whole
  microphone"); an input row mutes with a microphone glyph and has no saved
  mark; the empty state says "Nothing recording from …" and a machine with
  no recording device says so.
- **Default status.** The tab mark goes to the device holding the roles a
  switch changes (`Snapshot::default_holder`: the default of the first
  configured role, multimedia first). With switching available, a device
  line says "Default output" or "Default input" only when the device holds
  every configured role; a device that is the multimedia default while
  calls go elsewhere still offers "Make default".

## Device priority

An opt-in list of devices per flow, most wanted first; the first one
connected becomes the default. See ADR-0008 for the policy.

- **Settings.** `Settings.device_priority` holds `outputs` and `inputs`,
  each a `PriorityList` (`enabled`, and `devices`: id and last known name,
  at most `MAX_PRIORITY_DEVICES`, each once). Read leniently; a document
  without the key reads as both off and empty, so the schema stays 3. The
  lists travel inside the settings object of an export, and a listed
  device is never forgotten by a cleanup.
- **Engine.** `resonance-state/src/priority.rs` is pure: a `PriorityRule`
  per flow holds the request on its way, a choice made by hand, the end of
  the settling window and a `LoopGuard` (the volume lock's sliding window,
  now taking its limits as a value). The reducer feeds it: a change in the
  set of connected devices of a flow (from `EndpointAdded`,
  `EndpointStateChanged` and `EndpointRemoved`) opens a 5 s settling window
  and, when a listed device or the chosen one is among the changes, lifts
  a choice; a default reported for a switch role is the rule's own
  request, Windows settling (the rule applies again, putting back the
  chosen device while a choice holds, else the list's first) or a choice;
  `UiCommand::SwitchEndpoint` is always a choice. `EndpointAdded` carries
  the device's state, so a device installed or paired while not connected
  is no arrival. A pause ends with its cooldown: the reducer thread calls
  `StateManager::on_priority_tick` on its persistence poll, since the
  reducer has no timer of its own. A decision to switch is
  a `SetDefaultEndpoint` with the configured roles, dispatched under the
  current switch generation like a switch from the panel. Nothing is sent
  while switching is unavailable, no role is configured, the rule is off,
  or the rules have not been started.
- **Startup.** `spawn_backend` calls `StateManager::start_priority_rules`
  after seeding (see "Startup seeding"), which applies each rule that is on
  once.
- **Snapshot.** `Snapshot.priority` carries each flow's `PriorityView`
  (the list with each device's name and whether it is connected, the other
  known devices of the flow that can be added, and a `PriorityStatus`:
  off, empty, none connected, following, held by a choice, paused) and the
  last `PriorityEvent` with a sequence number.
- **Interface.** Settings › Device priority (shown only while switching is
  available) has an Output/Input switch in its title bar, the rule's
  switch with a sentence saying what it is doing, the list in 32 px rows
  with 28 px up, down and remove buttons (Ctrl+Up / Ctrl+Down, or Alt,
  move the row whose button has focus), and the devices that can be added.
  The settings view now scrolls, to make room for the row. The snapshot
  bridge shows the switch toast once per new `PriorityEvent`.
- **Logging.** `RuleNotice::PrioritySwitch` and `PriorityPaused` are
  logged by the wiring layer, like the lock's notice.

## Profiles: export, import and cleanup

Settings › Profiles exports the saved levels to a file, imports one, and
cleans up levels of applications not seen for a while. The pure document
work lives in `resonance-state::profile_transfer` (`export_document`,
`parse_import`, `apply_import`, `prune_stale`, no I/O); the reducer is the
only thing that applies it, so the store keeps one owner.

- **Export.** A worker thread shows the system Save dialog
  (`IFileSaveDialog`, owned by the overlay's window so it stays above the
  always-on-top panel, suggesting `resonance-profiles-YYYY-MM-DD.json` for
  the local date) and sends `UiCommand::ExportProfiles { include_settings,
  reply }`. The reducer refuses a store whose document could not be
  imported again: past the size limits below (device shortcuts count only
  when the settings are exported), or with nothing an import would take
  (`profile_transfer::has_content`, which the import goes by too). The worker refuses a target
  that is one of the store's own files (`profiles.json`, `.bak`, `.tmp`),
  compared by file identity (the volume serial number with the 128-bit
  `FILE_ID_INFO` id, or the 64-bit file index where that is missing; a zero
  id counts as unknown) when the target exists, and by its folder's
  identity and its name (trailing dots and spaces dropped, as Windows
  does) when it does not,
  so a network share exposing the store's folder is no way around it, and
  as canonical paths without regard to case where no identity can be read.
  It writes to a staging
  file of its own (a fresh, uniquely named file, created exclusively, so no
  existing file is ever truncated) and moves it into place. The document is
  `{ "format": "resonance-profiles", "version": 1, "exported_at", "store" }`,
  where `store` has the repository's own shape (the playback devices with
  their locks, the application rules, and the settings unless they are
  left out). Recording devices hold no levels and are not exported; every
  device an import reads is a playback device. A backup of a store schema
  newer than the build knows is refused as a newer format rather than half
  read, so a Replace can never trade the saved levels for what little of it
  was understood.
- **Import.** A worker shows the Open dialog and reads the file through a
  reader capped at `MAX_DOCUMENT_BYTES` (8 MiB, shared with the export), so
  a file that grows while it is read cannot run away with memory; a
  byte-order mark is dropped. It sends `UiCommand::PreviewImport`; the
  reducer parses the document and counts it against the store
  (`ImportSummary`: devices, entries, new, replaced, whether it holds
  settings, how many applications would play on another output after a
  Merge and after a Replace, a newly pending release included) without
  changing anything. The parser refuses a document over 8 MiB, and then,
  in a first reading that counts as it goes and keeps nothing, one past
  1,000 devices (or device shortcuts), 10,000 entries, 10,000 application
  rules or 250,000 JSON values, at the record that crosses the limit; only
  a document within them is built into a tree. The first reading counts
  the top level and an export's `store` apart and a repeated key once, as
  the parser reads them; it is stricter only for files Resonance never
  writes (an ignored section past the limits, a repeated device). A file
  it has already seen is foreign (a top level that is not an object, or a
  `format` that is not ours) is refused as not a profile file rather than
  as too large. A damaged record (an entry without a level
  in range, a mute or lock that is not a flag, a device that is not an
  object, settings that are not an object) is skipped, never read as a
  default full-volume entry, as is an entry or rule under a blank or `pid:`
  key, and the document is judged after that: one with no usable entry,
  rule or settings is refused as holding no usable profiles (a device
  remembered with nothing on it is not content). The panel then shows the preview; the user picks Merge or
  Replace and whether to take the file's settings, and confirms with
  `UiCommand::ImportProfiles`. A bare copy of `profiles.json` is accepted
  too. Every failure is named: not JSON, not a profile file, a newer
  format, nothing usable, too large, a file that cannot be read, a backend
  that did not answer, a write that failed.
- **Applying an import.** Merge keeps the other entries and the metadata of
  known devices; replace keeps only the file's. Imported entries count as
  seen now, so the next cleanup does not undo the import. Application rules
  follow the mode. A pending release in the file is honoured on Replace
  (restoring a backup after the local profiles were lost) and on Merge only
  for an application Resonance already routes or releases here, so a
  release from another machine never clears an output chosen in Windows
  itself; it never undoes a preference kept here. A release pending here is
  never dropped, and an application that loses its preferred output is
  marked for release. Imported shortcuts that would share a combination keep the
  first, as on load (checked with sets, so thousands of bindings cost
  nothing). Changes still waiting for the debounce are written first, so
  the backup the import's own write rotates into `.bak` holds them; the
  import waits for that write (and any already in flight) and is refused as
  not saved if it fails, so the edits are never lost from both files. The
  reducer then sends every live session whose entry the file carries its
  level, even when the saved level was already the same: a resync may have
  saved it while an older restore is still queued, and an outside change
  may have moved only one session of the application. The core runs
  commands in order, so this write lands after any queued restore. It
  restarts the lock's loop limit only of sessions whose entry changed, and
  routes applications whose rules changed. The import is written at once,
  and answered only when the persistence thread confirms that write; a
  failed write is answered as not saved (and retried as usual).
- **Imported settings.** The reducer publishes the settings an import put
  into effect in the snapshot (`imported_settings`, with a
  `settings_sequence` that moves on each such import). The UI's snapshot
  bridge — not the panel's drawing, so it happens even if the panel has
  closed — applies them once to the theme, the shortcuts and autostart's
  flag, and shows or hides the corner widget through the loop that owns
  it; the reducer thread applies an autostart change to the registry like
  the toggle.
- **Cleanup.** `Settings.prune_after_days` (default 90) is read into
  `7..=365`, with zero meaning never; `UiCommand::SetPruneAfterDays` stores
  it the same way and prunes at once. `StateManager::prune` removes the
  entries whose time is strictly older than the age (an unknown time, the
  epoch, is kept) and forgets a device left with no entry once it has not
  been seen for as long, unless it is present, the default or bound to a
  shortcut. It never removes a locked entry, an entry of an application
  with rules (a preferred output or a pending release), or one that is
  playing (the playing set is built once per pass, not searched per entry).
  An entry's time is when its level was last set or, at most a
  day stale, when its application was last seen playing on the device, so
  a level in daily use is never removed for being old. The reducer thread
  prunes once at startup, after folding in the sessions the core hooked
  during its bootstrap, and writes the result at once. The panel counts
  what a cleanup would remove from the snapshot's `stored_entries` (every
  named entry's time, zero for one a cleanup never removes); stepping to an
  age that would remove entries, like "Clean up now", waits for a
  confirmation.
- **Upgrading.** Store schema version 2 marks that entry times mean "last
  seen". A store of version 1 only knew when each level was last set: on
  its first load every entry counts as seen now and the startup cleanup is
  skipped in that run (`StateManager::prune_at_startup`); a cleanup the
  user confirms later in the same run goes ahead. Schema version 3 adds
  each device's flow and the `capture_endpoints` key; a store of version 2
  or older only held playback devices, so each of its devices is marked as
  one. Either upgrade is written back at once at the current version, and
  the repository's usual rotation leaves the old document in `.bak`. So is
  a document of the current version laid out differently from what this
  build writes (`ProfileRepository::needs_rewrite`): a schema 3 file from
  before recording devices had a key of their own keeps a microphone under
  `endpoints`, and a downgrade before the next change would read it as an
  output. Keys only a later release writes do not count, inside list
  entries either, and a document of a newer schema is never rewritten on
  load, so a downgrade keeps the newer values until something changes.
- **Resync and restore.** A switch queues a resync and then each restore.
  The resync's reading of a session describes it before the restore lands,
  so it is not recorded while that restore is in flight (`restoring`, set
  when a saved level is sent; cleared by the session's next change, by a
  seed or a forget of its entry, and ignored after two seconds, so a write
  that never echoes cannot hide a later reading); otherwise it would
  replace the saved level with the very one being undone.
- **Imports and recording devices.** An import gives no level to a
  recording device this machine knows, present or remembered, nor to a
  present device whose flow is not known yet, and never stores one as a
  playback device; only a session on a device known to play gets a level
  applied live. Whether a file brings anything is judged after those
  levels are left out, so a file whose only level was a microphone's is
  refused as empty instead of letting a Replace erase every saved output.
  A version or schema number that is present but cannot be read is refused
  as a format this build does not know. The export limits count the
  playback devices only, since nothing else is exported.
- **Last seen.** A saved row of an application that is not playing shows
  that time as a caption ("Seen 3 days ago") when it is known.

The dialog's owner is shared with the worker as a `DialogOwner`. The
worker pins it from before it reads the window's handle until `Show`
returns, and the panel lets its window go before it closes; while a dialog
holds the window, a close (the panel's own, its shortcut, a restart, or
one Windows asks for) waits until the dialog has closed, so the handle can
never be freed and given to another window under the dialog. Quit waits
too, and also for an export or import in flight, before it stops the
backend, so a file the user confirmed is never silently left unwritten. A
waiting exit is tried again every 100 ms, so it follows the dialog as soon
as it returns, and a second press of the panel's shortcut takes back a
close that is still waiting. Pins are counted per window: a dialog left
open by a panel that is gone never holds the next one. A panel that has
already let its window go owns no new dialog: it is shown without an
owner. The pinned handle is still checked (a window, of this process)
right before `Show`, for a window lost some other way; on any doubt the
dialog has no owner. A worker that cannot enter its
single-threaded apartment reports that instead of trying the dialog.
The file dialogs sit behind the `FileDialogs` trait (`file_dialog.rs`), and
the flow around them in `transfer.rs`; the tests replace the dialogs with a
scripted stand-in and play the backend's part on the command channel, so no
dialog is ever shown by a test.

## Visual language and themes

Both renderers — the `egui` panel and the GDI widget — draw from one
token-based theme module (`resonance-ui/src/theme.rs`):

- A `Palette` of thirteen colour tokens (surface, surface.raised,
  fill.hover, fill.pressed, track, hairline, ink.primary/secondary/disabled,
  accent, accent.tint, on-accent, danger). A theme is a pair of static
  light and dark tables reached through `ThemeId`: Violet (the default) in
  `theme.rs`, and Midnight, Graphite, Sakura, Ember and Forest in
  `theme_presets.rs`. Presets are tables, not code.
- An optional accent override (`Settings.accent_override`, one of seven
  `ACCENTS`) replaces the preset's accent; the tint is derived from it (12%
  light, 18% dark) and on-accent is whichever of white and the theme's dark
  ink has more contrast against it.
- `metrics`: radii, the spacing and type scales, and component sizes (panel
  340 x 420, title bar 40, device tab 28, app row 58, icon buttons 28,
  switches 32 x 18, widget 48 at rest with 32 px rows, toast 56 tall and
  200 to 340 wide).
- `Settings.theme_mode` (System, Light or Dark; `UiCommand::SetThemeMode`)
  is resolved against Windows' `AppsUseLightTheme` value when following
  the system. `Settings.theme_id` and `Settings.accent_override`
  (`UiCommand::SetTheme`, `UiCommand::SetAccent`) are picked in the panel's
  Appearance view. All of it lives in one shared `Appearance` read by the
  panel, the widget and the tray; the widget, being the one window that
  always exists, listens for `WM_SETTINGCHANGE` and refreshes it for the
  panel too. The widget's window and the tray thread's hidden listener
  window register with `Appearance` and are posted a window message when
  the user changes the mode, preset or accent (a real change only), so they
  redraw at once; a window message rather than a thread message, because a
  modal menu loop drops the latter. The tray icon is drawn from the active
  preset's table for the taskbar's own `SystemUsesLightTheme`; the same
  listener window hears that broadcast and redraws it.
- Every `Settings` field, and the settings object itself, is read from any
  JSON value: `null`, a wrong type or an out-of-range number falls back to
  the field's default rather than rejecting the stored profiles.
  The tray's process-wide event handlers hold only weak references, so the
  shortcut and the shared settings are released when the interface ends.
- One font cut: Segoe UI Variable read from the Windows font folder when
  present, the embedded Latin face otherwise (the widget asks GDI for the
  same face by name).

The overlay shows each application's real icon. A single icon worker thread,
shared by every panel the process opens, resolves a session's process id to
its executable path
(and, for a packaged application, its AppUserModelID), extracts the icon at
the slot's pixel size — the package logo through the shell first, then the
executable's embedded icon, then the shell's image for the file — and hands
straight RGBA back. Windows' own scaling to a size the file lacks
darkens the edges against transparent black, so the worker extracts an
executable's largest image as it is (read from its first icon group) and
lets the shell return a larger picture than asked, then scales down
itself, averaging in linear light weighted by alpha; an image smaller than
the slot is left for the panel to stretch. The panel uploads it once as a texture cached by
executable path (or package identity). The textures belong to the panel's
window and are dropped with it, and while it is open the textures of
programs whose sessions have ended are released at each new snapshot. The
worker's queue is bounded and requests from a closed panel are skipped, so
a stalled shell icon provider delays icons without piling up work; a
process whose icon cannot be read keeps an initial tile.

## Localization

Every word the interface shows comes from one compiled-in table,
`resonance-ui/src/i18n.rs`, in English, Turkish, German, French and Spanish.
No i18n crate and no resource files: a lookup is two `match`es on a `Key`
and a `Lang`, and the table is `&'static str` literals, which keeps the
binary and the memory small.

- **Language in effect.** `Settings.language` (`Language`: System, English,
  Turkish, German, French or Spanish; `UiCommand::SetLanguage`) is stored
  as `"system"` or a language code and read leniently: a document from
  before the setting, an unknown code or a wrong type follows the system.
  It travels with the other settings in an export and an import; an
  import whose settings name no language it can read (every export from
  before the setting) keeps the language in use rather than resetting it.
  `SharedSettings` holds it next to the Windows display language, read once
  at startup with `GetUserDefaultUILanguage` (primary language only, so
  every regional variant counts; anything else is English), and
  `SharedSettings::lang()` resolves the two. Tests always run with English
  as the system language, so they read the same on every machine.
- **Live switching.** Nothing caches a word. The panel looks every string
  up as it draws, so a change shows on the next frame; the tray re-labels
  its menu items on each event the icon receives, which always comes
  before the menu opens; the widget composes its words as it repaints; a
  toast is worded when it is raised, and the Save and Open dialogs when
  they open. What the panel reports after the fact — an export's or
  import's result, a shortcut notice — is kept as what happened
  (`transfer::Message`, `NoticeText`) and worded when it is drawn, so a
  report already on screen follows a language change too. Shortcut key
  names are part of the table (`Strg+Umschalt` in German, `Maj` in French,
  `Mayús` in Spanish); log lines keep the English names.
- **Sentences, not fragments.** Numbers and names go in through numbered
  placeholders that `i18n::fmt` fills, so each language orders them its own
  way. Anything counted is a pair of keys, one and many, picked by
  `i18n::pick` and filled by `i18n::count` or `i18n::count_in`: enough for
  these five languages (Turkish uses the singular after any number; French
  counts zero as singular). A test fails on a template that opens on a
  count without being such a pair. Percentages go through
  `i18n::percent` (`64%`, `%64`, `64 %`).
- **Fit.** Each string fits its control at 100% DPI in every language; the
  long ones are kept short by wording, and the places that cannot be (a
  shortcut's name beside a long combination, a notice, the empty state's
  title with a long device name) wrap to two lines instead of being cut.
  `overlay::tests::every_view_fits_in_every_language` walks every view and
  state in every language with the embedded face (wider than Segoe UI
  Variable) and fails on any of the interface's own words cut short with an
  ellipsis; the user's own data (device and file names) may still be.
  The widget's and the toast's words are measured with GDI the same way.
  `language_previews` and `widget_previews` draw them for a person to look
  at.

To add a string: add a `Key` to the `catalog!` table with all five
languages, look it up with `i18n::tr` or `i18n::fmt` where it is drawn, and
run the tests. They check that every key has text in every language, that
the placeholders match English and are numbered from zero, that every view
still fits, and that no capitalised string literal has been written into the
interface's code outside the table (the few that are not words for the
user are listed in `lib.rs`). To add a language: add a `Lang` variant (with
its `Language` setting, its storage code in `resonance-state`'s
`mod language`, its Windows primary language id in `Lang::from_langid` and
its native name), add a column to `catalog!`, give every key its text, and
add it to the language view's list; the compiler points at every match
that needs it.

## Crate layout

```
resonance/
├── Cargo.toml                  workspace
├── crates/
│   ├── resonance-core/         audio core (COM), message types; no UI deps
│   ├── resonance-state/        ProfileStore, reducer, repository; no COM deps
│   ├── resonance-ui/           egui overlay, GDI corner widget, tray, hotkey, theme, i18n
│   └── resonance-app/          binary: wires threads, single-instance, autostart, logging
└── docs/
    ├── ARCHITECTURE.md         this file
    ├── ADR-0001-language.md
    ├── ADR-0002-ipolicyconfig.md
    ├── ADR-0003-ui-framework.md
    ├── ADR-0004-overlay-memory-budget.md
    ├── ADR-0005-corner-widget.md
    ├── ADR-0006-per-app-routing.md
    ├── ADR-0007-recording-devices.md
    ├── ADR-0008-device-priority.md
    └── ADR-0009-update-check.md
```

`resonance-state` must compile and test on any OS, with no dependency on
the `windows` crate, so its state machine can be exercised with pure event
streams independent of the audio backend. This is enforced structurally:
`resonance-core`'s COM-facing code sits behind a Cargo feature
(`com-backend`, default-on), with `windows`/`windows-core` as *optional*
dependencies gated on that feature. `resonance-state` depends on
`resonance-core` with `default-features = false`, so its build never
touches the `windows` crate at all — verified with
`cargo tree -p resonance-state -e normal` showing no `windows`/
`windows-core` entry, while the same command for `resonance-app` (which
needs the real backend) does show them. `resonance-state` also has no
dependency on `resonance-ui`.

`resonance-ui` depends on `windows` directly — for the global hotkey
(`RegisterHotKey`/`WM_HOTKEY`), the tray's message loop, the corner
widget's layered window, the light/dark registry values, and the shell and
GDI calls that extract application icons — but no audio or COM interface
from `resonance-core` is ever touched there.

## Message types

Single source of truth: `crates/resonance-core/src/messages.rs`.

- `AudioEvent` — emitted by the audio core (endpoint/session changes) and
  consumed by the reducer. `EndpointAdded` carries both the id and a real
  friendly name: the id alone is what a passive `IMMNotificationClient`
  callback can safely provide (see "COM callback implementations" below),
  so the friendly name is resolved on the audio core thread itself (an
  `IMMDeviceEnumerator::GetDevice` lookup, safe there) before the event is
  forwarded — a callback never performs that lookup itself.
- `CoreCommand` — issued by the reducer, executed by the audio core (apply
  a session's volume, switch the default endpoint, set or clear a process's
  output, resync, or shut down).
- `UiCommand` — issued by the UI/tray/hotkey/widget, consumed by the
  reducer (switch endpoint, set a session's volume/mute, forget a saved
  entry, lock a saved level, choose an application's output, set the panel's, the cycle's or a device's shortcut, set
  autostart, set the theme mode, preset or accent, set the corner
  widget's visibility or position, set the cleanup age, set a flow's device
  priority list, turn the update check on or off and record when it got an
  answer and the release it found, export, preview or import the
  profiles — those three answered on a reply channel — toggle the overlay,
  quit).
- `Snapshot` — an owned, cheaply-cloneable read model published by the
  reducer after each step; the only thing the UI thread ever sees of the
  rest of the system. Besides the playback endpoints, the recording ones
  (`capture_endpoints`, with `capture_default`) and live sessions on both
  (each with its process id, for the icon lookup) it carries every playback
  endpoint the store
  remembers (so a shortcut can name a device that is unplugged), the saved
  entries for the endpoints present (each with its lock) and whether switching is available — reported by the
  audio core at startup, false in a build without the `switching`
  feature, which is what puts the UI into profile-only mode. Likewise each
  application's preferred output and whether routing is available, false
  without the `app-routing` feature. And the cleanup age, every saved
  entry's time (for counting what a cleanup would remove), how many devices
  hold one, and when each listed saved entry was last seen. And both device
  priority rules with what they last did (`priority`).
- `ImportMode` / `ImportSummary` / `ImportProblem` / `ImportedSettings` /
  `ImportOutcome` — what the profile transfer commands carry and answer.
- `ShortcutSet` / `DeviceHotkey` / `ShortcutAction` — every global shortcut
  and what it does, with the conflict rule described above.
- `HotkeyConfig` / `RoleSet` / `ThemeMode` / `ThemeId` / `AccentId` — small
  platform-neutral value types persisted as part of `Settings` (in
  `resonance-state`) via hand-written serde shims, since none derives
  `Serialize`/`Deserialize` in `resonance-core` itself. `ThemeMode`,
  `ThemeId` and `AccentId` are stored as lower-case names; an unknown value
  degrades to following the system, the Violet preset and the preset's own
  accent respectively.

COM callback implementations hold nothing but a cloned event sender (and,
for session events, the session's instance id); they never call a COM
method themselves and never lock anything the audio core thread might
hold — they enqueue an `AudioEvent` and return immediately. All volume
writes issued by the audio core carry a process-wide event-context GUID;
when that GUID comes back on a volume-changed callback, the event is
tagged `own_change: true` so the reducer does not record it as a
user-initiated profile change (preventing feedback loops between writing
a profile and observing our own write).

Endpoint switches carry a monotonically increasing `switch_generation`
inside a `Dispatch` wrapper the reducer produces internally; a
`CoreCommand` belonging to a stale generation (superseded by a newer
switch before it was sent) is dropped rather than applied, so two quick
switches in succession cannot apply the wrong profile to the wrong
endpoint.

## Startup seeding

The audio core's one-shot bootstrap (`CoreStartup`) already knows the full
active-endpoint list and the current default the moment it finishes —
before the reducer thread even starts. `spawn_backend` feeds that
directly into the freshly-created `StateManager` (synchronous
`handle_audio_event` calls, not routed through the `AudioEvent` channel)
before the reducer thread takes ownership of it, so the very first
published `Snapshot` already reflects reality. Without this, the live
view stayed empty until some later hot-plug or default-switch event
happened to occur, since live `AudioEvent`s only ever report *changes*
after startup, never what was already there — a real, measured defect
(both the overlay panel and the corner widget showed no devices at all on
a plain fresh launch, indefinitely, on hardware with three real active
endpoints) rather than a hypothetical one.

The device priority rules are started only once this seeding is done, so
the devices that were already there are not taken for devices arriving one
by one; starting applies each rule that is on once (ADR-0008).

## Persistence

`resonance-state::JsonFileRepository` is the only thing that ever touches
`%APPDATA%\Resonance\profiles.json`, and only from the persistence thread.
A save writes a `.tmp` file, flushes it (`File::sync_all`), then does an
atomic `rename` over the real path — the closest windows-independent
equivalent of `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`
available without pulling `windows` into `resonance-state`. A save also
rotates the previous good document into `.bak` first. On load, a corrupt
main file falls back to `.bak`; a corrupt `.bak` too falls back to an
empty store rather than failing to start.

Every field of the persisted `Settings` carries an explicit serde default
matching `Settings::default()` (not the field type's zero value), so a
document written by an older build — one written before a field existed —
still loads instead of having the *whole* document rejected and silently
replaced with an empty store on the next save. This was a real,
measured failure mode once (a `hotkey` field added without a default broke
loading of every profile file written before it), not a theoretical one.
The per-application rules follow the same rule: `SessionEntry.locked` and
every field of `ProfileStore.apps` read any JSON value, and a rule that
cannot be read — or one under a `pid:` key — is dropped on its own.

Saved levels not seen for `Settings.prune_after_days` are removed once at
startup and whenever the age changes, and that write, like an import's, is
handed to the persistence thread at once instead of after the debounce (see
"Profiles: export, import and cleanup"). The persistence thread writes every
request it was given, in order, even once the reducer has stopped listening;
on shutdown the reducer hands over every pending write and waits (at most
five seconds) for the answers to all writes in flight, including ones sent
before shutdown, so an import queued behind an earlier save is never lost.

## Update check

Opt-in and off by default (`Settings.check_for_updates`, read leniently:
an older document reads as off). See ADR-0009 for the reasoning.

- **What is sent, exactly.** To GitHub, one HTTPS request,
  `GET https://api.github.com/repos/ayberkaarda/ResonancePI/releases/latest`,
  with `User-Agent: Resonance/<version>`, `Accept: application/vnd.github+json`
  and `X-GitHub-Api-Version: 2022-11-28`. Cookies, every kind of
  authentication and redirects are turned off on the request, so no
  cookie, credential or identifier is sent and no second request follows a
  3xx; no setting, device or application name is sent either. GitHub sees
  the address the request comes from, as with any connection. The system's
  proxy settings apply: with "Automatically detect settings" on, Windows
  may first look for a proxy (WPAD) and fetch its PAC file, and a proxy in
  use sees a `CONNECT` to `api.github.com:443` with the same `User-Agent`.
- **When.** When the switch is on and the last answer is 20 hours old or
  more (`update::is_due`, a pure function): the automatic check looks 20 s
  after startup and then every hour, sleeping in between, so it runs about
  daily whether Resonance is restarted every morning or kept running for
  days. And whenever the user presses "Check now" in Settings, switch on
  or off. A request that never reached GitHub does not count, so the next
  look tries again. One check runs at a time.
- **Where.** `resonance-ui/src/update.rs`: WinHTTP through the `windows`
  crate (TLS, certificates and proxy settings from Windows; 5 s to resolve,
  connect and send, 10 s to receive; at most 1 MiB read), on a thread of
  its own. The answer is judged by pure functions: `tag_name` compared as
  semver with or without a `v` against `CARGO_PKG_VERSION`, drafts and
  pre-releases ignored, 404 read as "nothing published yet", 429 or 403
  with no requests left as rate limited.
- **What the user sees.** The settings view's Updates card: the switch,
  a status line (the installed version; checking; up to date; a newer
  version; could not reach GitHub, rate limited, or an unexpected answer)
  beside "Check now", and, when a newer release exists, "Open release
  page", which opens its page on github.com with `ShellExecuteW` (only a
  clean path under this project's releases) and closes the panel. A check
  that fails keeps a release already found on show. A dot on the
  settings gear hints at it from the apps view, and the automatic check
  announces each newer release once with a toast. Nothing is ever
  downloaded or installed.
- **What is stored.** The switch travels with the settings in an export.
  When the last answer came (`last_update_check`) and the newest release
  found (`known_update`, which keeps "available" showing after a restart
  until this build reaches it) belong to the machine: an export leaves
  them out, an import keeps this machine's.

## Hardening

- **Single instance:** a named mutex (`Local\Resonance.SingleInstance`)
  guards the two modes that start the backend (`--run`, and the overlay,
  started with `--overlay` or with no arguments) —
  the modes that actually contend for the global hotkey and the on-disk
  profile store. The read-only diagnostic mode (`--dump-events`) is
  deliberately left unguarded: it starts the audio core alone, writes
  nothing, and running it alongside a live instance to observe it is the
  entire reason it exists. A second launch of a guarded mode exits
  quietly (exit code 0) rather than fighting the first for either
  resource; this is also what a second double-click on the executable
  does while Resonance runs.
- **No arguments start the overlay:** a double-click in Explorer, the
  WinGet alias `resonance` and a Start menu shortcut pass no arguments,
  and that starts the overlay exactly like `--overlay` (no console
  attach, fatal errors in a message box). `--overlay` stays, because the
  autostart entry writes it.
- **No console window:** `resonance-app.exe` is built for the Windows GUI
  subsystem (`windows_subsystem = "windows"` in `main.rs`), so starting it
  from Explorer or the autostart entry creates no console, and there is no
  console window whose closing would end the application. Every
  invocation except the overlay calls `AttachConsole(ATTACH_PARENT_PROCESS)`
  first and points any missing standard handle at `CONOUT$`/`CONIN$`;
  handles that were set before attaching (a redirect, a pipe) are put
  back, because attaching can replace a handle cmd's `>` passed down. `std`
  re-reads the standard handles on every write, so `println!`, `eprintln!`
  and the `tracing` output reach the terminal without further work. The
  overlay never attaches: sharing the terminal's console would let closing
  the terminal end it. With neither a parent console nor redirected output
  (for example a shortcut to `--help`) the process exits quietly with a
  failure code rather than showing a message box; see
  `crates/resonance-app/src/console.rs`. `--run`, which reads its commands
  from standard input, exits with an error when it has output but no input
  (a console-less parent that redirected only the output) instead of
  stopping right after it starts; it does not allocate a console window of
  its own. The `tracing` log is written to stderr, so stdout carries only
  what the developer modes print and `--overlay 2> log.txt` captures the
  log.
- **Fatal errors in the overlay:** with no console, a backend that fails to
  start, a UI that fails, or a panic (through the panic hook, after the
  emergency flush) is shown in one plain English message box, "Resonance
  could not start: <error>", with an error icon, shown from a thread of its
  own so the failing UI thread is not re-entered. Nothing is written to
  disk for it (`crates/resonance-app/src/fatal.rs`).
- **Autostart:** a single `REG_SZ` value (`Resonance`) under the per-user
  `HKCU\...\Run` key, pointing at the current executable quoted plus
  `--overlay`. The setting itself (`Settings.autostart`) is reduced and
  persisted by `resonance-state` exactly like any other setting; only the
  registry side effect lives in `resonance-app`, which is the one place
  that touches machine-wide configuration. Applied both when the user
  toggles it and once at every startup, so a user who removes the entry
  via Task Manager's Startup tab (visible there because `HKCU\...\Run` is
  what that tab reads) gets it reconciled back to the saved setting rather
  than silently diverging forever.
- **Panic safety:** the release profile aborts on any panic
  (`panic = "abort"`), so a panic hook is the only code that runs before
  the process disappears — there is no unwinding, no `Drop`, no ordinary
  shutdown path. The installed hook logs the panic (thread, location,
  message) and makes a bounded (250 ms), best-effort attempt to trigger
  the same synchronous flush the orderly shutdown path uses, via a
  cloneable channel handle published once the backend starts. This is
  explicitly not airtight — a panic on the reducer thread itself can never
  answer its own flush request, and even the successful case is a bounded
  wait, not a join — but the on-disk store's atomic-replace-plus-backup
  design means the worst case is losing only the single most recent
  unsaved change, never a corrupted file.
- **Dependency and license auditing:** `cargo deny check` (licenses,
  advisories, bans, sources) runs clean, with the dependency graph scoped
  to the one target this project actually ships on
  (`x86_64-pc-windows-msvc`) so platform-conditional dependencies pulled
  in by cross-platform crates (e.g. the tray icon library's Linux/GTK
  backend) are not evaluated against a platform this application never
  runs on.

## Current implementation status

All of Phases 0 through 6 (language decision, endpoint enumeration,
session hooking, default-endpoint switching, state manager and
persistence, the overlay UI, and the hardening pass above) are complete,
measured against the project's memory/CPU/latency budgets, and verified
on real hardware.

Headline measurements on this development machine (AMD Radeon RX 9060 XT,
Windows 11): core-only working set ~11–12 MB; overlay-open working set
~76 MB / overlay-closed-after-opening ~49 MB (revised budget in
ADR-0004, driven by the OpenGL driver's own resident footprint, not a
code-level leak — confirmed leak-free across repeated open/close cycles);
idle CPU with the overlay open, sampled over five minutes with no
interaction, averaged 0.003% with no periodic polling; a session
volume/mute round trip and default-endpoint switch have both been
verified end-to-end against real hardware, not just unit tests. The
release binary (`resonance-app.exe`, full workspace, pinned release
profile) is 5.49 MB.
