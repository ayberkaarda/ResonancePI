# ADR-0008: Device priority — a choice made by hand wins, and the rule applies at startup

## Status

Accepted. The rule engine, its triggers and its persistence are covered by
unit tests; its behaviour against real hardware is still to be checked on a
desktop (see TEST-MATRIX.md, "Device priority").

## Context

The roadmap asks for an opt-in priority list of endpoints: when a device is
added or becomes active, the default should move to the highest-priority
device that is present. There is one list for outputs and one for inputs,
each with its own switch, both off by default. Inputs use the existing
capture default switch (ADR-0007).

An automatic switch has to live beside three other things that move the
default: the user (in Resonance, in Windows' sound settings, or in another
tool), Windows itself (which often makes a newly connected device the
default a moment after it arrives, and picks a new default when the default
leaves), and other tools that may enforce rules of their own. The rule must
not fight any of them in a loop, and must not undo a choice the user just
made. Windows reports every default change the same way
(`OnDefaultDeviceChanged`), with no word on who made it.

Two questions have no single obvious answer: when does a choice made by
hand stop holding the rule back, and does the rule apply when Resonance
starts.

## Decision

- **The rule.** For each flow the first device of the list that is
  connected and enabled becomes the default, for the roles a switch
  changes (`Settings.switch_roles`), through the same `SetDefaultEndpoint`
  command a switch from the panel sends. When that device already holds
  every one of those roles nothing is sent, nor while a request for it is
  on its way (2.5 s).
- **Triggers.** A device of the flow arriving (becoming active, or added
  while active) or leaving (becoming inactive, or removed), a new default
  reported for a switch role, a change to the list or its switch, the end
  of a pause, and the start of the application. Windows announces a device
  when it is installed or paired, connected or not; one announced while not
  active has not arrived.
- **A choice made by hand wins until a listed device arrives or leaves, or
  the chosen device leaves.** A choice is a switch asked for in Resonance
  (panel, corner icon, shortcut), recognised from the command itself, or a
  new default Windows reports while no device change is settling. A device
  that is not in the list coming and going does not lift it: such a device
  cannot change what the list wants, and a display that sleeps and wakes
  would otherwise undo the choice every time. While a choice holds it is
  the device the rule keeps the default on: when Windows, settling after a
  device change, moves the default elsewhere, the chosen device is put
  back, exactly as the list's first would be without a choice.
- **Settling.** A new default reported within 5 s of a device of the flow
  arriving or leaving is taken for Windows' own reaction to that change,
  not for a choice, and the rule puts its own device back (the chosen one
  while a choice holds, else the list's first). A switch the
  user makes in Windows' settings within those 5 s is therefore undone
  once; one made in Resonance never is.
- **Flapping guard.** The rule reuses the volume lock's sliding-window
  guard (`LoopGuard`): at most 3 switches by one rule within 10 s. Past
  that it stands aside for 60 s, says so in the log and with a toast, and
  shows "Paused" in the settings. A device change does not lift the pause
  (a device whose connection keeps dropping is exactly what it guards
  against); a change to the list does, and so does the end of the
  cooldown: the reducer has no timer, so the wiring layer ticks it with the
  persistence poll it already runs, and a rule whose cooldown is over
  applies again by itself. A choice recorded during the pause holds the
  default and is what the settings show. Outside a settling window the
  rule never fights at all: another tool's change counts as a choice.
- **Startup: the rule applies once.** The devices and defaults the audio
  core reports at startup are seeded first and are not treated as
  arrivals; the rules are then started, which counts as every connected
  device arriving at once. A rule that is on therefore makes the first
  connected device of its list the default as Resonance starts, and
  Windows' reaction in the next 5 s is settled like any other. The
  reasoning: the most common moment a device set changes is while the
  machine is off or asleep (docking, plugging a headset in before signing
  in); a rule that waited for the next plug event would leave the wrong
  device the default after every sign-in. A choice made by hand before the
  previous exit is not remembered across restarts: the list is the
  standing preference, the choice a momentary one.
- **Switching unavailable.** Without the `switching` feature, or when
  Windows refuses `IPolicyConfig` at startup, the rule sends nothing, and
  the settings do not offer it. The lists are kept.
- **Storage.** The lists are a settings key (`device_priority`) read
  leniently like every other; a device is kept with the name it last had,
  so one that is unplugged, or known only from another machine's export,
  can still be named; a name that is only the id (the core could not read
  the real one) never replaces it. No schema bump: a document without the key reads as
  both rules off and empty. The lists travel with the settings in an
  export, and a device in a list is never forgotten by a cleanup.

## Consequences

- Plugging in a preferred headset makes it the default even when Windows
  picked something else for it; unplugging the default hands over to the
  next listed device rather than to Windows' pick.
- A user who switches by hand keeps that device until the set of listed
  devices changes, which matches the expectation that "the next time I
  plug something in, the list takes over again".
- The settling window is a heuristic: Windows gives no source for a default
  change. The window is short, the guard bounds the worst case, and a
  switch made from Resonance is always recognised as the user's.
- The run state (choice, pending request, pause) is not persisted. Only
  the lists and their switches are settings.
