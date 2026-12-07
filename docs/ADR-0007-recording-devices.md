# ADR-0007: Recording devices are shown and switched, but their levels are never saved

## Status

Accepted.

## Context

Resonance saved per-application levels for playback devices only; the
reducer dropped recording devices outright. The plan for microphone support
asked for the same per-application profile on recording devices: hook their
sessions, save each application's microphone level apart from its output
level, and restore it.

For a playback session that works because the session's level
(`ISimpleAudioVolume`) is its own: Windows multiplies it with the device's
level. For a recording session it does not. Microsoft's documentation of
`IAudioEndpointVolume` says:

> For a shared-mode capture stream, the per-session volume controls that
> the ISimpleAudioVolume and IChannelAudioVolume interfaces implement are
> tied directly to the endpoint volume control implemented by the
> IAudioEndpointVolume interface. Changing the per-session volume control
> through the methods in the ISimpleAudioVolume and IChannelAudioVolume
> interfaces changes the setting of the IAudioEndpointVolume interface's
> volume control, and the reverse is also true.

(<https://learn.microsoft.com/en-us/windows/win32/api/endpointvolume/nn-endpointvolume-iaudioendpointvolume>)

So "Discord's microphone level" is the microphone's level. Restoring a
saved 20% for Discord as it starts would drop OBS, recording from the same
microphone, to 20% as well; a lock on it would fight every other
application's level. Well-known open-source mixers draw the same line:
EarTrumpet offers per-application levels for playback devices only, and
its users ask for a default-microphone switch rather than per-application
microphone levels
(<https://github.com/File-New-Project/EarTrumpet/discussions/650>).

## Decision

- **Recording devices are listed, and can be made the default input**, with
  the same roles as an output (`IPolicyConfig` takes any endpoint id).
- **Their sessions are shown** under the panel's Input switch, with each
  application's level and mute. **A level is only ever changed by hand**,
  and the view says what it does: "One level for the whole microphone.
  Windows sets the microphone itself, so these levels move together and are
  not saved."
- **Nothing is saved, restored or locked for a recording device.** The
  reducer never records an entry on one (`record_entry` refuses it), never
  restores on a session or a new default input, and an input row has no
  saved mark, rules or lock. Entries found on a recording device in a
  document are dropped on load and on import.
- **Storage.** The store stays one map keyed by endpoint id, each device
  tagged with its flow, so the reducer can still tell a remembered
  microphone from an output. On disk the playback devices stay under
  `endpoints`, where every release reads them, and the recording devices go
  under a key of their own, `capture_endpoints` (schema 3). A release that
  does not know recording devices ignores that key and drops it on its next
  save, so it can never read a microphone as an output; re-upgraded, the
  microphone is remembered again the next time it is seen, from the flow
  the device itself reports. A remembered device whose stored flow
  disagrees with the device takes the device's word.
- **Exports stay version 1** and carry the playback devices only: there is
  nothing of a recording device to carry, and the previous release reads
  the files this one writes. A backup of a newer schema than the build
  knows is refused rather than half read.

## Consequences

- An application's output level is saved and restored exactly as before;
  its microphone level never interferes with it or with another
  application's.
- What the brief called "per-app microphone levels" is a manual,
  unsaved control. If a later Windows release makes capture session levels
  independent, this decision can be revisited: the hooks and the live view
  are in place, and only `record_entry`'s refusal and the panel's wording
  would change.
- Per-app routing stays a playback rule, as before.
