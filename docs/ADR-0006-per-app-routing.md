# ADR-0006: Per-app render routing through the undocumented `IAudioPolicyConfig`

## Status

Accepted. The module compiles against the pinned `windows` 0.62.2 with
`--features app-routing`, and its slot table, IIDs, activation path, path
wrapping and clear semantics were checked against the sources cited below.
Live behaviour on both IIDs is still to be verified on real Windows; see
TEST-MATRIX.md.

## Context

Resonance needs to persist a render endpoint preference for an application
identified by a running process ID. ADR-0002 covers the system-wide default
endpoint. Windows offers per-app routing in Settings and exposes no documented
API for another application to set that preference programmatically.
EarTrumpet and SoundSwitch both use the private
`Windows.Media.Internal.AudioPolicyConfig` activation factory.

A successful `RoGetActivationFactory` confirms that the runtime class answers
to the requested IID. The interface has no published header. A missing or
extra vtable slot before the routing methods can compile cleanly and dispatch
to the wrong native function. The binding uses the layout below.

| Source | Layout evidence |
|---|---|
| EarTrumpet's [21H2 interface](https://github.com/File-New-Project/EarTrumpet/blob/master/EarTrumpet/Interop/MMDeviceAPI/IAudioPolicyConfigFactoryVariantFor21H2.cs) | `IInspectable` followed by 19 placeholders, then Set/Get/ClearAll in that order. |
| EarTrumpet's [downlevel interface](https://github.com/File-New-Project/EarTrumpet/blob/master/EarTrumpet/Interop/MMDeviceAPI/IAudioPolicyConfigFactoryVariantForDownlevel.cs) | Same layout and called signatures with a different IID. |
| SoundSwitch's [native `AudioPolicyConfig` wrapper](https://github.com/Belphemur/SoundSwitch/blob/dev/SoundSwitch.Audio.Manager/Interop/Client/Extended/AudioPolicyConfig.cs) | Dispatches directly at indices 25, 26 and 27 with the same native parameter and return types. Its wrapper gives the absolute indices for the called methods. |

The method names in slots 6–24 follow EarTrumpet's incomplete declarations.
SoundSwitch corroborates the routing indices by indexing the vtable directly.
The resulting zero-based slot table is the same for both supported IIDs.

| Slot | Method |
|------|--------|
| 0–2 | `IUnknown` (`QueryInterface`, `AddRef`, `Release`) |
| 3 | `GetIids` |
| 4 | `GetRuntimeClassName` |
| 5 | `GetTrustLevel` |
| 6 | `add_CtxVolumeChange` |
| 7 | `remove_CtxVolumeChanged` |
| 8 | `add_RingerVibrateStateChanged` |
| 9 | `remove_RingerVibrateStateChange` |
| 10 | `SetVolumeGroupGainForId` |
| 11 | `GetVolumeGroupGainForId` |
| 12 | `GetActiveVolumeGroupForEndpointId` |
| 13 | `GetVolumeGroupsForEndpoint` |
| 14 | `GetCurrentVolumeContext` |
| 15 | `SetVolumeGroupMuteForId` |
| 16 | `GetVolumeGroupMuteForId` |
| 17 | `SetRingerVibrateState` |
| 18 | `GetRingerVibrateState` |
| 19 | `SetPreferredChatApplication` |
| 20 | `ResetPreferredChatApplication` |
| 21 | `GetPreferredChatApplication` |
| 22 | `GetCurrentChatApplications` |
| 23 | `add_ChatContextChanged` |
| 24 | `remove_ChatContextChanged` |
| **25** | **`SetPersistedDefaultAudioEndpoint`** |
| **26** | **`GetPersistedDefaultAudioEndpoint`** |
| 27 | `ClearAllPersistedApplicationDefaultEndpoints` |

Use `{ab3d4648-e242-459f-b02f-541c70306324}` first for Windows 10 21H2 and
later, including Windows 11. If activation fails, try
`{2a59116d-6c4f-45e0-a74f-707e3fef9258}` for older Windows 10 builds. SoundSwitch
also recognises `{32aa8e18-6496-4e24-9f94-b800e7eccc45}` for build 16299 and
gets its factory through `AudioSes.DllGetActivationFactory`. Resonance limits
the probe to the two IIDs used by EarTrumpet and uses `RoGetActivationFactory`
for both. [EarTrumpet activation](https://github.com/File-New-Project/EarTrumpet/blob/master/EarTrumpet/Interop/Helpers/AudioPolicyConfigFactoryImplFor21H2.cs), [SoundSwitch activation](https://github.com/Belphemur/SoundSwitch/blob/dev/SoundSwitch.Audio.Manager/Interop/Client/Extended/AudioPolicyConfig.cs).

Both implementations wrap the plain endpoint ID as
`\\?\SWD#MMDEVAPI#<endpoint id>#{e6327cad-dcec-4949-ae8a-991e976a79d2}` and
pass the resulting HSTRING by value. A null handle, the WinRT representation
of an empty HSTRING, clears an individual PID/flow/role override. The getter
returns an owned HSTRING through an out pointer. [EarTrumpet routing](https://github.com/File-New-Project/EarTrumpet/blob/master/EarTrumpet/DataModel/WindowsAudio/Internal/AudioPolicyConfigService.cs), [SoundSwitch routing](https://github.com/Belphemur/SoundSwitch/blob/dev/SoundSwitch.Audio.Manager/Interop/Client/ExtendedPolicyClient.cs).

## Decision

Declare both IIDs with `#[interface]` in `app_routing.rs` and gate the module
behind `app-routing`, **off by default**, following the `switching` precedent.
`AppRouter::new()` probes once at audio core startup. Store the router on the
audio core thread when either IID activates. When the feature is disabled or
the probe fails, the UI shows “routing unavailable” and the core continues
handling sessions, profiles and any enabled system-wide switching.

Set and clear target `eRender` for `eMultimedia` and then `eConsole`,
matching EarTrumpet's two-role policy and its order. Attempt both writes and
return the first error if either fails. Clear with an empty HSTRING in slot 25. Slot 27 is retained
for the ABI and would clear overrides for every application. Read the
console override first and try multimedia if console returns an empty
HSTRING. (EarTrumpet reads once with the two roles OR-ed together, which is
`eMultimedia`; reading each role in turn is a deliberate difference.) A
successful read with both values empty returns `None`. The getter returns
the plain ID and surfaces malformed values and failed Windows calls as
errors. Resonance does not call the getter yet.

## Consequences

- The integrating feature enables `com-backend` and
  `windows/Win32_System_WinRT`. The default build omits the factory and probe.
- The router balances `RoInitialize(RO_INIT_MULTITHREADED)` with
  `RoUninitialize` and releases its COM pointer first. The pointer and guard
  stay on the audio core thread. [WinRT initialization contract](https://learn.microsoft.com/en-us/windows/win32/api/roapi/nf-roapi-roinitialize).
- The pinned `windows` and `windows-core` versions are `0.62.2`. The local
  `IInspectable` declaration supplies the parent vtable constructor required
  by the pinned `#[interface]` macro. Recheck the generated ABI on upgrades.
- Windows stores the policy for the application it resolves from the PID.
  An existing audio stream may need to reopen to pick up the new endpoint.
  The role writes are separate calls and a failure can leave a partial
  change. SoundSwitch treats a dedicated "process has no audio" HRESULT
  (`PROCESS_NO_AUDIO` in its wrapper) as a soft failure for a process
  without an audio session; Resonance only routes processes it has seen a
  session for, and logs any failure. [SoundSwitch routing](https://github.com/Belphemur/SoundSwitch/blob/dev/SoundSwitch.Audio.Manager/Interop/Client/ExtendedPolicyClient.cs), [SoundSwitch status handling](https://github.com/Belphemur/SoundSwitch/blob/dev/SoundSwitch.Audio.Manager/Interop/Client/Extended/AudioPolicyConfig.cs).
- The compile-time size checks cover slot counts, and the unit tests cover
  device-interface path conversion. Windows may change the ordering or ABI
  behind an existing IID. Integration needs a live set/read/clear round trip
  with an actively playing process on modern and downlevel Windows, and a
  check that the unavailable path leaves the rest of the core operational.

## Integration

- `AudioCore` probes `AppRouter::new()` on the audio core thread at startup
  and reports `CoreStartup::routing_available`; the reducer publishes it in
  the snapshot. `CoreCommand::SetProcessEndpoint` / `ClearProcessEndpoint`
  are executed there, or refused without the feature or the factory.
- Each command names the program and carries the application's current
  request id. The core opens the process, checks it is running, that its
  creation time matches the one recorded when its session was hooked and,
  where readable, its image, and holds that handle through both role
  writes, so a reused pid is never routed. It reports
  `AudioEvent::ProcessRouteResult` with the request id, applied only when
  both role writes succeeded; only the newest request's result counts.
- The preference is stored per application (`ProfileStore::apps`), not per
  device entry. It is stored only while routing is available, only for a
  present playback device and never for a `pid:` process key or pid 0. Only
  playing (`Active`) sessions are routed. Each process instance is asked
  once per intent; a request the core did not apply is retried at once if
  a session of the process arrived while it was in flight, otherwise by its
  next session.
- Clearing sends `ClearProcessEndpoint` for each routable process and marks
  the release `clear_pending`. Because Windows keeps the override for the
  application, the mark is stored and retried at each session until the
  core confirms a release of the newest intent.

## Alternatives considered

- **Leave per-app routing to Windows Settings.** This avoids the private ABI
  and is the fallback when routing is unavailable. Rules cannot apply the
  user's selected endpoint from Resonance in this mode.
- **Write the persisted routing data directly.** This depends on Windows'
  private storage format and on how the audio engine notices updates. The
  activation factory delegates identity resolution and policy updates to
  Windows.
