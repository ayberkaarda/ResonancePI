# ADR-0007: Recording devices share the store, keyed by endpoint, tagged with their flow

## Status

Accepted.

## Context

Resonance saved per-application levels for playback devices only; the
reducer dropped recording devices outright. Supporting microphones means
saving an application's capture level as well, and the plan asked for the
store to be keyed by flow so that an application's microphone level can
never overwrite its output level.

The store keeps one `EndpointProfile` per endpoint id, each with one
`SessionEntry` per process. Two shapes were considered:

1. A second map beside `endpoints` for recording devices
   (`capture_endpoints: HashMap<EndpointId, EndpointProfile>`), with every
   lookup choosing the map by flow.
2. One map, keyed by endpoint id as before, with each profile recording
   its flow.

Windows gives each endpoint an id that names one flow: the playback and the
recording side of one headset are two endpoints with two ids
(`{0.0.0.…}.{…}` for render, `{0.0.1.…}.{…}` for capture). The key the
reducer already uses, endpoint id then process, therefore never puts a
microphone level and an output level in one slot.

## Decision

Keep one map keyed by endpoint id, and record the flow on each profile
(`EndpointProfile.flow`, `"render"` or `"capture"`). Bump the store schema
to 3; a store of schema 2 or older only ever held playback devices and is
read with every device marked as one, then written back.

The flow is needed for what the id alone cannot answer once the device is
gone: which remembered devices may be offered for a device shortcut
(playback only), and which list an exported device belongs to.

The export format moves to version 2, which carries the flow. Version 1
files are still read, as playback devices. A build that knows only version
1 refuses a version 2 file as a newer format rather than reading its
microphones as outputs.

The live view keeps the two flows apart where it matters to consumers: the
snapshot publishes recording devices in their own list
(`capture_endpoints`, `capture_default`), so the widget, the tray, the
cycle and the device shortcuts, which only ever deal with playback, keep
reading the list they always read.

## Consequences

- Every lookup, restore, lock and cleanup path works for recording devices
  without a second code path; the volume lock applies to microphone levels
  as it does to output levels.
- A hand-edited or damaged flow value reads as playback, the same lenient
  rule every other stored field follows.
- Per-app routing stays a playback rule: a recording session is never
  routed and a recording device is never a preferred output. Choosing an
  application's default microphone would need the capture side of the
  private `AudioPolicyConfig` interface (ADR-0006) and is left out.
- Older builds cannot import a version 2 export. Export with this build,
  import with this build or later.
