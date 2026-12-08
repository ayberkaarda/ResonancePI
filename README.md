<div align="center">

# Resonance

**A small Windows tray tool that remembers every app's volume and mute on each audio device, and puts them back the moment the default device changes.**

English | [Türkçe](README.tr.md)

[![CI](https://github.com/ayberkaarda/ResonancePI/actions/workflows/ci.yml/badge.svg)](https://github.com/ayberkaarda/ResonancePI/actions/workflows/ci.yml)
[![fmt, clippy, test](https://img.shields.io/github/check-runs/ayberkaarda/ResonancePI/main?nameFilter=fmt%2C%20clippy%2C%20test&label=fmt%2C%20clippy%2C%20test)](https://github.com/ayberkaarda/ResonancePI/actions/workflows/ci.yml)
[![clippy, test (all features)](https://img.shields.io/github/check-runs/ayberkaarda/ResonancePI/main?nameFilter=clippy%2C%20test%20%28all%20features%29&label=clippy%2C%20test%20%28all%20features%29)](https://github.com/ayberkaarda/ResonancePI/actions/workflows/ci.yml)
[![cargo deny](https://img.shields.io/github/check-runs/ayberkaarda/ResonancePI/main?nameFilter=cargo%20deny&label=cargo%20deny)](https://github.com/ayberkaarda/ResonancePI/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

<img src="docs/images/hero-panel.png" alt="Two Resonance panels side by side. Left, dark: the Headphones output with Spotify, Discord and Firefox on volume sliders and a saved level for Zoom, which is not playing. Right, light: the same panel with Spotify's rules open, Lock volume switched on and the Play on list showing Default, Speakers, Headphones and USB Headset" width="900">

</div>

**Worth a look:**

- **Levels kept per app and per device.** A volume or mute change is saved for that app on that output; when the default output changes, or the app opens a new audio session, the saved level is applied again. Resonance tags its own volume writes with a process-wide event-context GUID, so it never records its own echo as your change, and each switch carries a generation number, so a restore queued for a device you already switched away from is dropped instead of applied. See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).
- **Two undocumented Windows interfaces, cross-checked.** Windows has no public API to change the default device or an app's output. The `IPolicyConfig` vtable was rebuilt from four independent reimplementations (three agree slot for slot; the outlier, which drops a method, was not followed) and confirmed by a real switch on hardware ([ADR-0002](docs/ADR-0002-ipolicyconfig.md)). The `AudioPolicyConfig` factory follows EarTrumpet's two interface IDs, with the routing slots corroborated by SoundSwitch's direct vtable indexing ([ADR-0006](docs/ADR-0006-per-app-routing.md)). Both are probed at startup and missing ones turn their feature off instead of failing; before routing a process, the core opens it and checks its creation time and, where readable, its image, so a reused process id is never routed.
- **Microphone levels are deliberately not saved.** For a shared-mode recording stream Windows ties every app's level to the microphone's own, so "Discord's microphone level" is the microphone's level, and restoring it per app would move every other recorder too. Microphones are listed, can be made the default input and adjusted by hand, but never saved, restored or locked ([ADR-0007](docs/ADR-0007-recording-devices.md)).
- **Device priority that does not fight you.** A switch you make yourself wins until a listed device is plugged in or removed, or the chosen device goes away; a new default within 5 s of a device change is taken for Windows settling, not for your choice; and after 3 switches in 10 s the rule stands aside for a minute ([ADR-0008](docs/ADR-0008-device-priority.md)).
- **A memory budget that is measured.** The tray, hotkeys, corner widget and toasts are plain Win32 threads without a GPU context, and the egui panel's OpenGL context exists only while the panel is open: about 14 MB working set with the panel never opened. What the OpenGL driver keeps resident once the panel has been opened was measured and the budget revised to match ([ADR-0004](docs/ADR-0004-overlay-memory-budget.md), with [ADR-0003](docs/ADR-0003-ui-framework.md) and [ADR-0005](docs/ADR-0005-corner-widget.md)).
- **Five languages from one compiled-in table.** No i18n crate and no resource files: each string is one entry with five literals, filled through numbered placeholders and singular/plural pairs. A test draws every view and state in every language and fails when any of the interface's own words is cut short, and another fails on a capitalised string literal written into the interface outside the table ([docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#localization)).
- **An update check that says exactly what it sends.** Off by default. When on, it makes one HTTPS `GET` to GitHub's latest-release endpoint with three fixed headers, through WinHTTP with cookies, authentication and redirects turned off, and it never downloads anything ([ADR-0009](docs/ADR-0009-update-check.md)).

## Features

- **Per-app levels per device.** Volume and mute are saved per application and per output device when you change them, from Resonance or from anywhere else, and restored when the default output changes or the app opens a new audio session. Saved levels of apps that are not playing are listed with when each was last seen, and can be forgotten.
- **Volume lock.** Locks an app's saved level on a device: a change from another app or from the Windows mixer is put back. A session that keeps fighting the lock is put back at most four times a second, then left alone for 30 seconds.
- **Per-app output.** "Play on" sends an app to a chosen output whatever the default is, through the undocumented `AudioPolicyConfig` interface that EarTrumpet and SoundSwitch also use. If Windows does not offer it, the choice is shown disabled and everything else keeps working. Moving a playing app has not yet been verified live on real Windows ([ADR-0006](docs/ADR-0006-per-app-routing.md)).
- **Default device switching.** "Make default" in the panel, a click in the corner widget or a shortcut makes an output the default, by default for all three Windows roles (console, multimedia and communications). If Windows refuses the private interface, Resonance runs in profile-only mode: levels still follow when you switch in Windows.
- **Microphones.** The panel's Output / Input switch lists recording devices and the apps recording from each, with their level and mute, and "Make default" for the default input.
- **Device priority.** An opt-in list of outputs and one of inputs, most wanted first: when a listed device is plugged in or the default goes away, the first connected device of the list becomes the default, and a toast says so.
- **Shortcuts.** System-wide shortcuts for showing the panel (`Ctrl+Alt+V` by default), for the next output, and one per output device. A combination already used elsewhere in Resonance or owned by another app is reported, never bound twice.
- **Corner widget.** A 48 px badge in a corner of the screen. Hovering over it lists the connected outputs to switch to with a click; clicking the badge opens the panel; it can be dragged anywhere and hidden from its right-click menu. It is drawn with GDI on its own thread, with no GPU context.
- **Toasts.** A small notice that cannot take focus confirms a switch (or says it failed or only partly happened), a device priority switch or pause, and a newly found release.
- **Themes and accent.** Six presets (Violet, Midnight, Graphite, Sakura, Ember, Forest), each with a light and a dark table, an optional accent from seven, and "Follow Windows light/dark" or a fixed Light or Dark. The panel's opacity and an opaque mode are in Settings. Changes reach the panel, the widget, the toasts and the tray icon at once.
- **Profiles: export, import, cleanup.** Export saved levels, locks and output choices (and, optionally, settings) to a JSON file; import one with a preview of what it adds or replaces, as a Merge or a Replace; remove levels of apps not seen for 7 days to a year (90 by default, or never), at each start or on demand. Locked levels, levels of apps with an output choice and anything playing are never removed.
- **Five languages.** English, Turkish, German, French and Spanish, following the Windows display language or pinned in Settings, applied everywhere at once without a restart.
- **Update check.** Opt-in, about once a day, or on demand with "Check now". A newer release is named in Settings with a link to its page, a dot on the settings gear, and a toast once per release.
- **Tray.** A tray icon drawn in the active theme, with "Open Resonance" (showing the panel's shortcut), "Show corner icon", "Start with Windows" and "Quit Resonance".
- **Start with Windows and one instance.** "Start with Windows" writes one per-user `Run` entry; a second copy started while one runs exits quietly.

## Architecture

```mermaid
flowchart LR
    WASAPI["Windows audio<br/>WASAPI sessions and devices"]
    Private["IPolicyConfig and AudioPolicyConfig<br/>(undocumented, probed at startup)"]

    subgraph coreCrate["resonance-core"]
        Core["Audio core thread (MTA)<br/>owns every audio COM pointer"]
    end

    subgraph stateCrate["resonance-state"]
        Reducer["Reducer thread<br/>StateManager, ProfileStore,<br/>volume lock, device priority"]
        Persist["Persistence thread<br/>profiles.json: tmp, fsync, rename, .bak"]
    end

    subgraph uiCrate["resonance-ui"]
        Bridge["Snapshot bridge thread"]
        Panel["UI thread: egui panel<br/>OpenGL only while open"]
        Native["Tray, hotkey, corner widget, toast<br/>Win32 threads, no GPU"]
        Update["Update check<br/>WinHTTP, opt-in"]
    end

    App["resonance-app<br/>starts and wires the threads,<br/>single instance, autostart, logging"]

    WASAPI -- "COM callbacks: AudioEvent" --> Reducer
    Core <--> WASAPI
    Core --> Private
    Core -- "AudioEvent" --> Reducer
    Reducer -- "CoreCommand" --> Core
    Reducer -- "writes, 300 ms debounce" --> Persist
    Reducer -- "Snapshot" --> Bridge
    Bridge --> Panel
    Bridge --> Native
    Panel -- "UiCommand" --> Reducer
    Native -- "UiCommand" --> Reducer
    Update -- "UiCommand" --> Reducer
    App -.-> Core
    App -.-> Reducer
    App -.-> Bridge
```

Windows calls back on its own threads; those callbacks only queue an `AudioEvent` and return. Every audio COM interface pointer lives on the audio core thread, which applies volumes, switches devices and routes apps when the reducer sends it a `CoreCommand`. The reducer is the only owner of the profile store: it records changes, decides what to restore, runs the volume lock and the device priority rules, hands writes to the persistence thread, and publishes a read-only `Snapshot` after each step. The interface only ever reads snapshots and sends `UiCommand`s; the egui panel exists only while it is open, and the tray, hotkey, widget and toast run on their own Win32 message loops. `resonance-state` is built without the `windows` crate, so its state machine is tested with plain event streams. Threads, ownership, the restore and rule algorithms, storage and the reasons behind them are in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Screenshots

Every image is drawn offscreen, without opening a window, by the app's own drawing code (the egui panel rasterised from its own tessellation, the widget and toast through GDI) with sample devices and apps; app icons show as letter tiles because the sample has none. They come from the `readme_previews`, `readme_widget_previews` and `readme_toast_previews` tests in `crates/resonance-ui`.

### Panel, outputs

| Light | Dark |
|---|---|
| ![Panel with the Headphones output: Spotify with a locked level, Discord, Firefox not saved yet, and Zoom saved but not playing, light](docs/images/panel-outputs-light.png) | ![Panel with the Headphones output, dark](docs/images/panel-outputs-dark.png) |

### Panel, inputs

| Light | Dark |
|---|---|
| ![Input view of the default microphone with Discord and Firefox recording at the same level and the note that the microphone has one level, light](docs/images/panel-inputs-light.png) | ![Input view of the default microphone, dark](docs/images/panel-inputs-dark.png) |

### App rules: volume lock and output

| Light | Dark |
|---|---|
| ![Spotify's rules card with Lock volume on and the Play on list open, light](docs/images/app-rules-light.png) | ![Spotify's rules card with Lock volume on and the Play on list open, dark](docs/images/app-rules-dark.png) |

### Settings

| Light | Dark |
|---|---|
| ![Settings: shortcuts, profiles, device priority, language, startup options and the theme, light](docs/images/settings-light.png) | ![Settings, dark](docs/images/settings-dark.png) |

### Shortcuts

| Light | Dark |
|---|---|
| ![Shortcuts: show or hide the panel, next device, and per-device shortcuts for Speakers and Headphones, light](docs/images/shortcuts-light.png) | ![Shortcuts, dark](docs/images/shortcuts-dark.png) |

### Appearance and themes

| Light | Dark |
|---|---|
| ![Appearance view with the six presets, the accent colours and the light and dark choice, light](docs/images/appearance-light.png) | ![Appearance view, dark](docs/images/appearance-dark.png) |

The six presets, left to right and top to bottom: Violet, Midnight, Graphite, Sakura, Ember and Forest.

| Light | Dark |
|---|---|
| ![The panel in each of the six presets, light](docs/images/themes-light.png) | ![The panel in each of the six presets, dark](docs/images/themes-dark.png) |

### Profiles

| Light | Dark |
|---|---|
| ![Profiles: export with settings, import, the result of an export and the cleanup age with two entries to remove, light](docs/images/profiles-light.png) | ![Profiles, dark](docs/images/profiles-dark.png) |

### Device priority

| Light | Dark |
|---|---|
| ![Device priority for outputs, switched on: Headphones, USB Headset and Speakers in order, and a TV that is not connected to add, light](docs/images/device-priority-light.png) | ![Device priority for outputs, dark](docs/images/device-priority-dark.png) |

### Language

| Light | Dark |
|---|---|
| ![Language view: Same as Windows, English, Türkçe, Deutsch, Français and Español, light](docs/images/language-light.png) | ![Language view, dark](docs/images/language-dark.png) |

### Update check

| Light | Dark |
|---|---|
| ![Settings scrolled to Updates: Check for updates on, a newer version available, Check now, Open release page and what the check sends, light](docs/images/updates-light.png) | ![Settings scrolled to Updates, dark](docs/images/updates-dark.png) |

### Corner widget

| | Light | Dark |
|---|---|---|
| At rest | ![The corner widget at rest, a round badge, light](docs/images/widget-rest-light.png) | ![The corner widget at rest, dark](docs/images/widget-rest-dark.png) |
| On hover | ![The widget grown into the list of outputs, Headphones marked as the default and USB Headset under the pointer, light](docs/images/widget-hover-light.png) | ![The widget grown into the list of outputs, dark](docs/images/widget-hover-dark.png) |

### Toast

| Light | Dark |
|---|---|
| ![Toast confirming the switch to USB Headset, light](docs/images/toast-light.png) | ![Toast confirming the switch to USB Headset, dark](docs/images/toast-dark.png) |

The tray menu is a native Windows menu and is not part of this offscreen rendering.

## Requirements

- Windows 10 or Windows 11, 64-bit (x86-64).
- To build from source: Rust 1.95 or newer on the stable channel with the MSVC toolchain (`rust-toolchain.toml` selects stable).

## Install

**From a release.** Each tagged release on the [Releases](https://github.com/ayberkaarda/ResonancePI/releases) page carries `resonance-<version>-x86_64-windows.zip` and its `.sha256` file. The ZIP holds `resonance-app.exe`, `LICENSE-MIT`, `LICENSE-APACHE` and `README.md`. There is no installer: unzip it anywhere and start the executable with `--overlay` as shown under [Usage](#usage); a double-click alone gives it no mode, and it exits without showing anything. To check the download in PowerShell, compare `(Get-FileHash resonance-<version>-x86_64-windows.zip).Hash` with the first word of the `.sha256` file.

Release builds include default-device switching and per-app output (the `switching` and `app-routing` features), as described in [docs/RELEASING.md](docs/RELEASING.md).

**WinGet.** Manifest templates for the package `AyberkArda.Resonance` are in [packaging/winget](packaging/winget). Once a release has been submitted to and accepted by the WinGet community repository, `winget install AyberkArda.Resonance` installs it and adds the command alias `resonance`, which starts the application as `resonance --overlay`.

## Usage

```powershell
resonance-app.exe --overlay
```

`--overlay` starts the application: the audio backend, the tray icon, the shortcuts and the corner widget. The panel opens with `Ctrl+Alt+V`, a click on the corner widget, or "Open Resonance" in the tray menu, and closes again with Escape or its close button.

- Pick a device tab, then move an app's slider or mute it; that level is now saved for that device. The dot after an app's name marks a saved level, the padlock a locked one, and the line at the bottom counts what is saved on the device.
- The rules button beside mute opens the app's card: "Lock volume" and "Play on".
- The Output / Input switch in the title bar shows the microphones instead.
- The gear opens Settings: Shortcuts, Profiles, Device priority, Language, startup, Appearance (theme, opacity, opaque mode) and Updates.
- "Start with Windows" (in Settings or the tray menu) runs `resonance-app.exe --overlay` at sign-in.

Saved levels and settings are kept in `%APPDATA%\Resonance\profiles.json`. Two more modes exist for checking the backend without any interface: `--dump-events` starts the audio core alone and prints device and session events, and `--run` runs the full backend without the interface. `resonance-app --help` describes them, and `RESONANCE_LOG` sets the log filter (default `info`).

`resonance-app.exe` is a Windows GUI program and always needs a mode on its command line. With `--overlay` (as "Start with Windows" runs it) it opens no console window, and if it cannot start, a message box says why. Without a mode, for example after a double-click in Explorer, it shows nothing and exits at once with a failure code; to start it from Explorer, use a shortcut whose target ends in `--overlay`. `--help`, `--run` and `--dump-events` print to the terminal that starts them. cmd and PowerShell do not wait for a GUI program, so start the interactive mode with `start /wait resonance-app --run` (cmd) or `Start-Process -NoNewWindow -Wait resonance-app -ArgumentList --run` (PowerShell). The log goes to standard error, so `resonance-app --overlay 2> resonance.log` keeps it in a file. Windows PowerShell 5.1's `>` does not wait for a GUI program, so there pipe standard error along with the output: `resonance-app --overlay 2>&1 | ForEach-Object { "$_" } | Out-File resonance.log` (the `ForEach-Object` keeps each log line as plain text).

## Tech stack

| Part | Path | Stack |
|---|---|---|
| audio core | [`crates/resonance-core`](crates/resonance-core) | Rust 2021, `windows` 0.62.2 (pinned) for WASAPI, MMDevice and the private `IPolicyConfig` and WinRT `AudioPolicyConfig` interfaces; message types shared by every crate |
| state | [`crates/resonance-state`](crates/resonance-state) | Reducer, profile store, rules, device priority, profile transfer, JSON repository; `serde`, `serde_json`, `crossbeam-channel`; no `windows` dependency |
| interface | [`crates/resonance-ui`](crates/resonance-ui) | egui and eframe 0.36.2 with the glow (OpenGL) renderer for the panel, Win32 layered windows drawn with GDI for the widget and toasts, `tray-icon` 0.25, WinHTTP for the update check; Segoe UI Variable, or the embedded Inter face when it is missing |
| application | [`crates/resonance-app`](crates/resonance-app) | Wires the threads; single-instance mutex, autostart registry entry, panic hook, `tracing` logging |
| CI and release | [`.github/workflows`](.github/workflows) | GitHub Actions on `windows-latest`: format, Clippy and tests with default and all features, `cargo deny`; a tag starts the release build, ZIP and checksum |
| packaging | [`packaging/winget`](packaging/winget) | WinGet manifest templates (portable ZIP) |

## Building from source and testing

```powershell
# What CI runs: the "fmt, clippy, test" job
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# The "clippy, test (all features)" job: the switching and app-routing code too
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features

# The "cargo deny" job: licenses, advisories, bans and sources
cargo deny check

# The release build, with the features the published ZIP has
cargo build --release -p resonance-app --locked --features resonance-core/switching,resonance-core/app-routing
```

A plain `cargo build` leaves out the `switching` and `app-routing` features, which use the undocumented interfaces, so that build runs in profile-only mode without per-app output. The tests replace the hotkey table, the file dialogs and the network with stand-ins.

The screenshots above are drawn again by the ignored preview tests (in PowerShell, set the variable with `$env:RESONANCE_PREVIEW_DIR = "<dir>"`):

```sh
RESONANCE_PREVIEW_DIR=<dir> cargo test -p resonance-ui readme_ -- --ignored
```

The other ignored `*_previews` tests in `crates/resonance-ui` draw every view in every language and state for review. Checks that need real devices, a real desktop or other display scales are listed, with their results, in [docs/TEST-MATRIX.md](docs/TEST-MATRIX.md).

## Privacy

- No telemetry, no account, no analytics.
- The only network request is the update check, and only when you turn it on or press "Check now": one `GET https://api.github.com/repos/ayberkaarda/ResonancePI/releases/latest` with `User-Agent: Resonance/<version>`, `Accept: application/vnd.github+json` and `X-GitHub-Api-Version: 2022-11-28`. No cookies, credentials, identifiers, settings, device names or app names are sent, and redirects are not followed. GitHub sees the address the request comes from, as with any connection.
- The request uses WinHTTP and your system proxy settings and gives up after a few seconds. With "Automatically detect settings" on (the Windows default), Windows may first look for a proxy on your network (WPAD) and load its configuration file; if a proxy is used, it sees that the request is for `api.github.com`.
- Saved levels and settings stay in `%APPDATA%\Resonance\profiles.json` (with a `.bak` copy of the previous version beside it, and a `.tmp` file while saving). The log goes to standard error only, and is kept only if you redirect it. Apart from that file, a profile export you save to a file of your choice (written under a temporary name beside it, then moved into place) and the `Run` entry that "Start with Windows" adds, nothing is written.

## Known limitations

- **Switching depends on an undocumented interface.** Windows has no public API for changing the default audio device; Resonance uses the private `IPolicyConfig` interface, as other audio switchers such as EarTrumpet and SoundSwitch do. It is checked at startup; if a Windows update removes it, Resonance runs in profile-only mode and still restores levels when you switch in Windows.
- **Per-app output depends on another undocumented interface** (`Windows.Media.Internal.AudioPolicyConfig`). Without it the "Play on" choice is shown disabled and everything else works. A stream that is already playing may need to restart before Windows moves it. Routing has not yet been verified live on real Windows with either of its interface IDs ([ADR-0006](docs/ADR-0006-per-app-routing.md), [docs/TEST-MATRIX.md](docs/TEST-MATRIX.md)).
- **Microphone levels are not per app.** Windows ties every app's recording level to the microphone's own ([Microsoft's documentation](https://learn.microsoft.com/en-us/windows/win32/api/endpointvolume/nn-endpointvolume-iaudioendpointvolume)), so Resonance shows and changes them but never saves or restores them.
- **Going back to an earlier version** forgets the remembered microphones (it does not know them); every output level is kept.
- **One saved entry per executable, not per session.** An app with several audio sessions at once shares one saved level and mute.
- **Protected, elevated or sandboxed processes** may not be identifiable by name. Their sessions are shown and controlled for the current run, but no level is saved for them, since a process id is not a stable identity.
- **The panel does not grow with Windows display scaling.** It stays a fixed size at 125 %, 150 % and above.
- **The corner widget's device rows all use one icon.** Nothing tells a headphone from a speaker reliably, so each row shows the device's name instead.
- **Not every path has been checked on real hardware.** The volume lock, per-app output, device priority, microphones, profile transfer and update check are covered by unit tests; the hardware and desktop checks still open are marked *pending* in [docs/TEST-MATRIX.md](docs/TEST-MATRIX.md). The memory figures in ADR-0004 come from one AMD GPU and will differ on other drivers.
- **Proxies that need credentials** cannot be used by the update check, which never sends credentials; it then reports that GitHub could not be reached.

## Project structure

```text
ResonancePI/
├── crates/
│   ├── resonance-core/      Audio core thread, device and session hooks, private interface bindings, message types
│   ├── resonance-state/     Reducer, profile store, volume lock, device priority, profile transfer, JSON repository
│   ├── resonance-ui/        egui panel, GDI widget and toasts, tray, hotkeys, themes, language catalog, update check
│   └── resonance-app/       The executable: wiring, single instance, autostart, panic hook, logging
├── docs/                    Architecture, ADRs, test matrix, release steps, README images
├── packaging/winget/        WinGet manifest templates
├── .github/workflows/       CI (ci.yml) and release (release.yml)
├── deny.toml                cargo-deny policy
└── rust-toolchain.toml      Stable toolchain
```

## Documentation

| Document | Contents |
|---|---|
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | Threads and ownership, overlay lifecycle, corner widget, shortcuts and toasts, per-app rules, recording devices, device priority, profiles, themes, localization, persistence, update check, hardening |
| [ADR-0001](docs/ADR-0001-language.md) | Rust as the implementation language |
| [ADR-0002](docs/ADR-0002-ipolicyconfig.md) | Default device switching through the undocumented `IPolicyConfig` |
| [ADR-0003](docs/ADR-0003-ui-framework.md) | egui and eframe with the glow renderer |
| [ADR-0004](docs/ADR-0004-overlay-memory-budget.md) | The revised memory budget and the OpenGL driver's resident cost |
| [ADR-0005](docs/ADR-0005-corner-widget.md) | A persistent corner widget drawn without egui |
| [ADR-0006](docs/ADR-0006-per-app-routing.md) | Per-app output through the undocumented `AudioPolicyConfig` |
| [ADR-0007](docs/ADR-0007-recording-devices.md) | Recording devices are shown and switched, but their levels are never saved |
| [ADR-0008](docs/ADR-0008-device-priority.md) | Device priority: a choice made by hand wins, and the rule applies at startup |
| [ADR-0009](docs/ADR-0009-update-check.md) | The opt-in update check: one request, WinHTTP |
| [docs/TEST-MATRIX.md](docs/TEST-MATRIX.md) | Manual checks on real hardware, with method and result, and those still pending |
| [docs/RELEASING.md](docs/RELEASING.md) | Publishing a release and submitting it to WinGet |

## License

Licensed under either of the [MIT License](LICENSE-MIT) or the [Apache License, Version 2.0](LICENSE-APACHE), at your option. The embedded Inter font is under the SIL Open Font License 1.1 ([its license](crates/resonance-ui/assets/Inter-LICENSE.txt)). `cargo deny check licenses` lists the licenses of every third-party dependency.
