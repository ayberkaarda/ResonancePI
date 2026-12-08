# Resonance

[English](README.md) | [Türkçe](README.tr.md)

A lightweight Windows background tool that remembers each application's
volume and mute state per audio output device, and restores it
automatically whenever the default device changes. Microphones are listed
too, and can be made the default input from the same panel.

WASAPI keeps a running application's session volume attached to whichever
physical output it was created on; Windows itself does nothing to restore
it when you switch, say, from headphones to speakers. Resonance watches
live audio sessions, records volume/mute changes you make per device, and
re-applies the right values the moment a session appears or the default
device changes — surfaced through a small always-on-top overlay, a tray
icon, and global keyboard shortcuts: `Ctrl+Alt+V` by default to show the
overlay, plus optional ones that switch straight to a given output device
or to the next one, each confirmed by a small on-screen toast. All of them
are set from the overlay's settings panel, under Shortcuts.

## Requirements

- Windows 10 or later, 64-bit.
- No installer; a single executable (`resonance-app.exe`).

## Usage

Run `resonance-app.exe --overlay`. By default a small icon docks in the
bottom-right corner of the screen (if Resonance cannot start, a message box
says why):

<img src="docs/screenshots/widget-rest.png" alt="The corner widget at rest, a small circular icon" width="72">

Hover over it (no click needed) to see the connected devices and click one
to switch to it directly:

<img src="docs/screenshots/widget-hover.png" alt="Hovering over the widget expands it into a list of connected audio devices" width="320">

Click the icon itself (or press the global shortcut, or use the tray icon)
to open the full overlay, pick a device tab, and adjust or forget
per-application entries — the corner icon steps aside while the full
overlay is open and comes back once it's closed:

<img src="docs/screenshots/panel.png" alt="The full overlay panel, showing device tabs and a per-application volume slider" width="320">

The **Output / Input** switch in the panel's title bar turns the same view
to the recording devices: a tab per microphone, the applications recording
from it with their level and mute, and "Make default" to make it the
default input. Windows does not keep a separate microphone level per
application: an application's input level *is* the microphone's level, so
moving one moves them all. The Input view says so, and those levels are
only ever changed by hand — never saved, restored or locked. The corner
widget, the tray and the device shortcuts stay on the outputs.

Press and hold the icon to drag it anywhere on screen; it stays there
across restarts. Right-click it and choose "Hide icon" to hide it; bring it
back from the tray menu's "Show corner icon" item or the panel's settings.
"Start with Windows" (in the tray menu or the settings) launches it
automatically at sign-in. Settings › Theme opens the Appearance view: six
colour presets (Violet, Midnight, Graphite, Sakura, Ember, Forest), an
optional accent colour, and "Follow Windows light/dark" or a fixed Light or
Dark. Changes apply at once to the panel, the corner icon and the tray
icon.

The screenshots above predate the current visual design and will be
refreshed.

## Device priority

Settings › Device priority switches the default device for you. Keep a
list of outputs and one of inputs (the **Output / Input** switch in the
view's title bar), each with the device you want most first, and turn on
"Switch outputs automatically" (or inputs). Whenever a listed device is
plugged in, becomes available, or the default one goes away, the first
connected device in the list becomes the default, and a toast says so.
Both lists are off until you turn them on.

- Add any device Resonance knows, connected or not; move rows with their
  arrows (or Ctrl+Up / Ctrl+Down) and remove them with ×. An unplugged
  device keeps its place, marked "Not connected".
- A device you pick yourself — in Resonance, in Windows' sound settings or
  in another app — stays the default until a listed device is plugged in
  or removed; then the list applies again.
- If something keeps moving the default back, the list stands aside for a
  minute instead of fighting it, and says so.
- When Resonance starts, each list that is on applies once.
- The lists are settings, so they go into an export with settings. Device
  priority needs switching, so it is not offered in profile-only mode.

## Back up and restore

Settings › Profiles keeps the saved levels safe and tidy:

- **Export…** saves every saved level, lock and preferred output to a JSON
  file (`resonance-profiles-YYYY-MM-DD.json` by default), with your
  settings too unless "Include settings" is off. The file format is the one
  earlier versions write and read.
- **Import…** opens such a file (or a copy of `profiles.json`) and shows
  what it holds before anything changes: devices, entries, how many are new
  and how many replace a saved one. Choose **Merge** to add them to what is
  saved, or **Replace** to keep only the file's, and whether to take its
  settings too. The result is saved at once.
- **Remove entries not seen for** a number of days (7 days to a year, or
  never; 90 by default) forgets the levels of applications that have not
  played on a device for that long. It runs each time Resonance starts;
  **Clean up now** runs it on the spot, after showing how many entries it
  removes. Locked levels, levels of applications with a preferred output and
  anything playing are never removed this way. A saved level not playing
  right now shows when its application was last seen.

## Language

The overlay, the corner icon, the tray menu, the toasts and the file
dialogs speak English, Turkish, German, French and Spanish. Resonance
follows the Windows display language and falls back to English for any
other; Settings › Language pins one of the five instead, each listed by
its own name. A change applies at once, everywhere, without a restart, and
travels with the settings in an export.

## Updates

Resonance can tell you when a newer release is out. It is off until you
turn on Settings › Updates › **Check for updates**; then it asks GitHub
about once a day: a little after it starts, and again each day while it
keeps running. **Check now** asks right away,
whether the switch is on or not. When a newer release exists, Settings
names it with an **Open release page** link, the settings gear gets a small
dot, and a toast announces it once. Nothing is ever downloaded or
installed: you update by hand, from the release page or with winget.

What GitHub is sent, exactly: one HTTPS request,
`GET https://api.github.com/repos/ayberkaarda/ResonancePI/releases/latest`,
with the headers `User-Agent: Resonance/<version>`,
`Accept: application/vnd.github+json` and `X-GitHub-Api-Version: 2022-11-28`.
No cookies, credentials, identifiers, settings, device names or
application names, and redirects are not followed. GitHub sees the address
the request comes from, as with any connection to it. The request uses
Windows' own HTTP stack (WinHTTP) and your system proxy settings, and gives
up after a few seconds. With "Automatically detect settings" on (the Windows
default), Windows may first look for a proxy on your network (WPAD) and
load its configuration file; if a proxy is used, the request goes through
it, and the proxy sees that it is for `api.github.com`.

Two additional command-line modes exist for diagnosing the backend without
any UI — `resonance-app --run` and `resonance-app --dump-events` — see
`resonance-app --help` for details; they are development tools, not part
of the normal user workflow. `resonance-app.exe` is a Windows GUI program:
started from Explorer or with Windows it opens no console window, while
`--help`, `--run` and `--dump-events` print to the terminal that starts
them. cmd and PowerShell do not wait for a GUI program, so start the
interactive modes with `start /wait resonance-app --run` (cmd) or
`Start-Process -NoNewWindow -Wait resonance-app -ArgumentList --run`
(PowerShell). To save the output to a file, use `>` in cmd but
`| Out-File out.txt` in Windows PowerShell, whose `>` does not wait for a
GUI program.

## Known limitations

- **Default-device switching depends on an undocumented Windows
  interface.** Windows has never shipped a public API for changing the
  system default audio output; every tool in this space (including this
  one) relies on the same private `IPolicyConfig` interface Windows
  Settings itself uses internally. Resonance checks whether it works at
  startup and, if it doesn't (a future Windows update changes or removes
  it), continues running in profile-only mode: it still restores
  volumes automatically when *you* switch the default device through
  Windows' own UI, it just can't switch the device *for* you from its own
  overlay.
- **Choosing an application's output depends on another undocumented
  interface** (`Windows.Media.Internal.AudioPolicyConfig`, the one
  Windows Settings' app volume page uses). Resonance checks it at startup;
  if it is missing, the "Play on" choice in an application's rules is shown
  disabled and everything else keeps working. A stream that is already
  playing may need to restart before Windows moves it.
- **Microphone levels are not per application.** For a recording device
  Windows ties every application's level to the microphone's own level
  ([Microsoft's documentation](https://learn.microsoft.com/en-us/windows/win32/api/endpointvolume/nn-endpointvolume-iaudioendpointvolume)),
  so Resonance shows them and lets you change them, but never saves or
  restores them per application.
- **Going back to an earlier version** forgets the remembered microphones
  (the earlier version does not know them); every output level is kept.
- **One profile entry per executable, not per session.** An application
  that opens more than one simultaneous audio session (rare, but it
  happens) shares a single saved volume/mute entry across all of them —
  Resonance cannot tell two sessions from the same program apart for the
  purposes of a saved profile.
- **Sessions belonging to protected, elevated, or UWP-sandboxed
  processes** may not be identifiable by name (Windows refuses the
  identity query). When that happens, Resonance still shows and controls
  the session for the current run, but does not save a profile entry for
  it — a process id is not a stable identity across restarts, and saving
  by pid would eventually apply the wrong saved profile to an unrelated
  process that later reuses the same id.
- **The overlay's on-screen footprint does not scale with Windows display
  scaling** (100%/125%/150%/…) — it stays a fixed physical size rather
  than growing at higher scale factors. It renders correctly at every
  scale tested; it's simply a fixed-size panel by design, not a scaling
  defect.
- **The corner widget starts in the bottom-right corner** unless you've
  already dragged it somewhere else, in which case it remembers that
  position across restarts.
- **The corner widget steps aside while the overlay panel is open.**
  Changing "Show corner icon" in the meantime (from the tray or the
  settings) is recorded at once and takes effect when the panel closes.
- **The widget's device rows all use the same icon** — there's no
  reliable way to tell a headphone from a speaker from a generic Windows
  audio endpoint, so each row shows the device's real name instead of
  guessing an icon for it.

## License

See individual dependency licenses (`cargo deny check licenses`, or
`Cargo.lock`, list the full third-party dependency tree).
