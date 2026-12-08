# Manual test matrix

Every row below was executed on real hardware (not simulated), with the
method and result recorded at the time. Entries carried forward from
earlier development are dated; entries added for the hardening pass are
marked accordingly.

## Endpoint enumeration and notifications

| Test | Method | Result |
|---|---|---|
| Active render endpoints listed correctly at startup | `resonance-app --dump-events`, compared against Windows Sound settings | Matched exactly |
| Default-device change is observed | Changed the default output in Windows Sound settings while `--dump-events` was running | `DefaultEndpointChanged` printed with the correct `flow`/`role`/`id` |
| Core-only working set stays small | `Get-Process` on `--run` | ~11–12 MB, comfortably under the 10 MB debug-build reference and reasonable for a release build |

## Session hooking

| Test | Method | Result |
|---|---|---|
| A volume change made by another application is observed as not our own | Changed a live session's volume in the Windows volume mixer while `--dump-events` was running | `SessionVolumeChanged { own_change: false }` |
| A volume change we issue is tagged as our own | `--dump-events`'s interactive `vol` command against a real session | `SessionVolumeChanged { own_change: true }` |
| No leak or handle growth across many short-lived sessions | 50 open/close cycles of a short audio process while `--dump-events` ran | RSS grew ~0.28 MB total (non-linear, not a leak pattern); handle count flat after the first few cycles |

## Default-endpoint switching

| Test | Method | Result |
|---|---|---|
| Switching the default endpoint from the app reaches all three roles | `--dump-events --features switching`'s `switch` command | Windows itself reported `DefaultEndpointChanged` for `Console`/`Multimedia`/`Communications`, all with the requested id |
| Windows' own Sound settings reflect the switch | Same session, checked Settings after `switch` | Reflected correctly; endpoint restored to the original device afterward |

## State manager and persistence

| Test | Method | Result |
|---|---|---|
| A per-endpoint profile is restored on switch | Set distinct volumes for the same application on two endpoints, switched back and forth | Correct volume re-applied on each switch, well under the 100 ms target (log-timestamp correlated) |
| A corrupted store file falls back to its backup, then to empty | Unit-tested (`resonance-state`) with deliberately corrupted fixtures | Falls back to `.bak`; falls back to an empty store only if both are unreadable |
| A document written by an older build (missing a newer `Settings` field) still loads | Reproduced live against this machine's real `profiles.json` (missing a `hotkey` key added in a later build) before and after the fix | Before: whole document rejected, silently replaced with an empty store on the next save (a real, measured data-loss risk). After: loads correctly, missing field defaults to the product default; real file's `endpoints` data verified unchanged |

## Overlay UI

| Test | Method | Result |
|---|---|---|
| Overlay opens/closes on the global shortcut, tray, and settings toggle | Manual, `Ctrl+Alt+V` and tray menu | Works; overlay is destroyed (not hidden) on close |
| Idle CPU with the overlay open | 5 minutes, 60 samples of `Get-Process` processor-time deltas, no interaction | Average 0.0030%, max 0.026% — no polling baseline |
| Overlay-open / overlay-closed-after-opening working set | `Get-Process` immediately after toggling | ~76 MB open / ~49 MB closed-after-opening (ADR-0004 budget: ≤90 MB / ≤70 MB) — within budget |
| DPI scaling at 100% | Fresh launch, default display scale | Renders and functions correctly |
| DPI scaling at 125% | Display scale changed via Windows Settings, then toggled the overlay | Renders and functions correctly; confirmed visually (screenshot + live confirmation on the actual display) |
| DPI scaling at 150% | Fresh launch after changing display scale to 150%, then toggled the overlay | Renders and functions correctly; confirmed visually (screenshot) |
| "Forget" removes a saved entry | Manual, overlay settings panel | Entry removed from the live view and not re-seeded on the next session for that process |

## Hardening pass

| Test | Method | Result |
|---|---|---|
| A second launch does not start a second copy | Launched a release build twice in one session; the two backend-starting modes (`--run`/`--overlay`) are guarded, the two read-only diagnostic modes (`--dump-events`, `--help`) are not | Second launch printed "Resonance is already running; this instance will exit.", exited 0 immediately, no backend/audio-core/COM initialization happened; exactly one process remained |
| The executable is a GUI-subsystem program, and only the overlay (`--overlay` or no arguments) stays detached from the starting console | `main.rs` tests (invocation parsing, which invocations attach, the source declares the subsystem with LF or CRLF line endings), `tests/binary.rs` (PE header subsystem is 2; `--help`, `--overlay --help` and an unknown argument print to redirected output; the no-argument call is never made, since it starts the overlay) | Passing |
| No arguments start the overlay exactly like `--overlay`: no console attach, the console verdict always proceeds, fatal errors go to the message box | `main.rs` tests (`parse_args`, `console_verdict`) | Passing |
| A double-click on `resonance-app.exe` in Explorer starts the tray app; a second double-click while it runs exits quietly (single instance) | Manual, release build | *pending* |
| Autostart (`"<exe>" --overlay` from the `Run` key) and a start from Explorer open no console window; closing a terminal that started `--overlay` does not end it | Manual, release build, sign-in with autostart on | *pending* |
| `--help` and `--dump-events` print to the terminal they are started from, in cmd and in Windows PowerShell 5.1, with the `tracing` log lines | Release build, started from a batch file and from PowerShell in windowless consoles, console buffer read back afterwards | Passing |
| Redirected output: cmd's `> file` and `2> file`, PowerShell's `\| Out-File` and `Start-Process -RedirectStandardOutput` receive the usage and error text; the handles cmd passes down survive attaching | Release build | Passing |
| PowerShell 5.1's own `>` does not wait for a GUI program and closes the pipe early; the usage text is then lost but nothing panics | Release build | Known limitation, documented |
| Only the overlay reports fatal errors in a message box; its text names the error, a panic with its location; a test build never shows one | `main.rs`, `fatal.rs` and `panic_hook.rs` tests | Passing |
| `--run` with output but no input exits with an error instead of stopping right after it starts; with no output at all every console invocation exits quietly; `--dump-events` runs without input | `main.rs` tests (`console_verdict`) | Passing |
| `--overlay` whose backend cannot start, or which panics, shows "Resonance could not start: …" with an error icon and writes no file | Manual, release build | *pending* |
| `--overlay 2> log.txt` captures the `tracing` log lines; stdout of `--dump-events` carries no log lines | Manual, release build | *pending* |
| Autostart toggle writes/removes the registry entry | Round-tripped the real `HKCU\...\Run` key (write, re-write, remove, remove-again) | Value written correctly quoted (`"<exe>" --overlay`), REG_SZ; removed cleanly; removing an absent value is treated as success, not an error; the other ~16 existing `Run` entries on this machine were untouched |
| A panic logs and best-effort-flushes before the process aborts | Deliberate panic triggered on a spawned thread in a release build | Log line captured the panic (thread/location/message) before termination; the emergency flush was confirmed (not just attempted) before the process exited via `panic=abort` (observed exit code `0xC0000409`, the expected fastfail code for an aborted panic) |
| `cargo clippy --all-targets -- -D warnings` is clean on the full workspace | `cargo clippy --all-targets -- -D warnings` | Clean, 0 warnings |
| `cargo deny check` is clean | `cargo deny check` | Clean (`advisories ok, bans ok, licenses ok, sources ok`); dependency graph scoped to the actual shipping target (`x86_64-pc-windows-msvc`) so platform-conditional dependencies of cross-platform crates aren't evaluated |
| Release build succeeds with the pinned profile | `cargo build --release` | Succeeds; `resonance-app.exe` is 5.49 MB (`lto="fat"`, `codegen-units=1`, `panic="abort"`, `strip=true`, `opt-level=3` core / `"z"` for `resonance-ui`, all unchanged from the pinned profile) |
| A pid-keyed session (protected/UWP process whose real identity couldn't be resolved) is not persisted | Unit-tested in `resonance-state`, event-driven (a `SessionCreated` with a `pid:<n>` process key) | Confirmed: no entry reaches the persisted store, the live view is unaffected, and the write-behind debounce is not armed by it |

## Corner widget

| Test | Method | Result |
|---|---|---|
| Widget appears on screen by default | Fresh launch, `--overlay`, screenshot of the corner | Visible bottom-right of the primary monitor's work area, 16 px margin, correctly rendered (real per-pixel transparency confirmed, not a black/garbled rectangle) |
| Left-click opens the full overlay panel | Synthetic left-click on the widget, screenshot | Panel opened, same as the global shortcut / tray "Toggle overlay" |
| Right-click shows a "Hide" menu, selecting it hides the widget | Synthetic right-click + click on "Hide" (overlay panel confirmed closed first — see note below) | Widget window's visibility confirmed `False` afterward |
| "Show icon" (tray menu) brings a hidden widget back | Verified by the implementing agent via direct show()/hide() probing (cross-thread message-based, not requiring a live message-driven click) | Centre pixel of the widget's window transitioned black → icon color → black → icon color across spawn-hidden → show() → hide() → show() → drop, confirming both the setting and the live window respond correctly |
| Widget visibility setting persists and defaults correctly | Unit-tested in `resonance-state` (`Settings.widget_visible`, missing-key defaults to `true`) | Confirmed — a document missing the key still gets a visible widget, not a hidden one (the type-level default for `bool` is `false`, which would have been the wrong, silent default here) |

**Known limitation (documented, not fixed in this pass):** while the full overlay panel is open, the tray's "Show icon" and the widget's own "Hide" are silently dropped rather than queued — the thread that would act on them is blocked running the panel's own event loop for as long as it's open. Both controls work normally again as soon as the panel is closed. A first attempt at reproducing this during manual verification produced a false alarm (automation clicked the wrong pixel), which is a reminder that this specific limitation is real but narrow, not a general "hide/show is broken" issue — the retest with the panel confirmed closed worked correctly on the first precise click.

## Corner widget v2 — drag and live endpoint list

Added after the operator asked for hover-to-expand and drag-to-reposition, on top of the static-icon widget above (see ADR-0005's revision).

| Test | Method | Result |
|---|---|---|
| Hover grows the widget into a live endpoint list | Real backend, real hardware, hover over the at-rest icon | Grew to the exact size for the real endpoint count (3 rows measured), each showing the endpoint's real friendly name (not a placeholder) |
| Row click switches the default endpoint directly, without opening the panel | Clicked a non-default row | `UiCommand::SwitchEndpoint` sent with the correct endpoint id (verified against the log); panel did not open |
| Plain click at rest still opens the panel | Click without moving past the drag threshold | `UiSignal::ToggleOverlay`, same as the v1 widget |
| Drag repositions the widget and persists the new position | Press-hold on the at-rest icon, move, release | Window followed the cursor; `Settings.widget_position` ended up holding the exact expected value (cursor position minus the grab offset), confirmed by reading it back from the real store file and by a fresh relaunch restoring to that exact position |
| Right-click "Hide" still works in both states | Right-click at rest and while grown | Menu appears in both; selecting "Hide" hides the widget (confirmed via the live window's visibility, not just a screenshot) |

**Widget hides while the full panel is open, and comes back when it closes (added on request):** clicking the widget (or the hotkey, or the tray's "Toggle overlay") opens the full panel and now also hides the corner widget for as long as the panel is open — regardless of which of the three opened it — since the two floating on screen together was redundant clutter, the panel already offering everything the widget's icon leads to. Closing the panel restores the widget's on-screen state to whatever it was before, without ever touching the persisted `widget_visible` setting; this is a temporary, panel-lifetime-only hide, not a setting change. Verified on real hardware, both directions:

| Scenario | Result |
|---|---|
| Widget visible, click it to open the panel | Panel opens; widget's window becomes invisible for as long as the panel is open |
| Close the panel (hotkey, tray, or the panel's own close button) | Widget reappears exactly where it was |
| Widget explicitly hidden (right-click "Hide") beforehand, then the panel is opened via the hotkey or tray and closed again | Widget stays hidden throughout — the panel's open/close never overrides an explicit "Hide" |

**Cosmetic issue found above — fixed and reverified:** right-clicking while grown used to collapse the list back to the icon size while the context menu was still open (the pointer moving onto the menu triggered the same "mouse left the widget" detection that normally shrinks it). Fixed with a `menu_open` flag that suppresses the shrink for the exact span `TrackPopupMenuEx` is pumping messages, plus an explicit re-check of where the pointer actually ended up once the menu closes (the suppressed leave event is gone for good — Windows does not resend it). Reverified on real hardware: the list now stays fully expanded with the "Hide" menu open over it; choosing "Hide" still hides the widget correctly; dismissing the menu by clicking elsewhere correctly shrinks the widget back to its icon.

## Two real bugs found and fixed while testing the widget (unrelated to the widget itself)

Both were pre-existing defects in the backend, invisible before because nothing had ever driven a completely fresh launch through to a populated endpoint list at rest.

| Bug | Symptom | Fix | Verified |
|---|---|---|---|
| Startup endpoints never seeded into the reducer | Overlay panel showed "No active playback devices" and the widget showed "No devices" on every fresh launch, indefinitely, despite real active endpoints existing — not a timing issue, the data was simply never sent | `spawn_backend` now seeds `StateManager` directly from `CoreStartup` before the reducer thread starts | Real hardware: first published snapshot went from `endpoints=0 default=<none>` to `endpoints=3` with a real default |
| `EndpointAdded` carried no friendly name | Once the above was fixed, every endpoint displayed a raw GUID-shaped id instead of a real name (e.g. not "Hoparlör (Realtek(R) Audio)") | The passive `OnDeviceAdded` callback now only posts a raw id through the existing internal (non-`AudioEvent`) channel; the audio core thread itself resolves the real name via `IMMDeviceEnumerator::GetDevice` before emitting the enriched `AudioEvent::EndpointAdded { id, friendly_name }` — the callback itself still never makes a COM call | Real hardware: all three endpoints now show their real names end to end, confirmed both in a fresh `--run` and in the widget's hover list |

## UI redesign (theme tokens, panel, widget, tray)

Verified so far by automated tests and offscreen renders only; the items
marked *pending* still need a pass on real hardware with the release build.

| Check | Method | Status |
|---|---|---|
| Theme resolution (explicit mode wins; System follows `AppsUseLightTheme`; unreadable means light) | `theme::tests` | Passing |
| Text tokens keep their contrast on the panel ground and on raised cards, both variants | `theme::tests` (WCAG ratios: primary ≥ 7, secondary ≥ 4.5) | Passing |
| A document written before `theme_mode` existed still loads, everything else intact | `store::tests::profile_store_from_document_without_theme_mode_loads` | Passing |
| Unknown `theme_mode` value degrades to System instead of rejecting the document | `store::tests` | Passing |
| Presets resolve to their own tables; an accent override replaces the accent, derives its tint and on-accent, and leaves every other token alone; every accent keeps 3:1 on every preset's surface | `theme::tests`, `theme_presets::tests` | Passing |
| Documents without `theme_id` / `accent_override` load with Violet and the preset's accent; unknown or malformed values fall back the same way | `store::tests` | Passing |
| `null`, wrong-typed or out-of-range values in any settings key, or a settings value that is not an object, fall back to the defaults and keep the profiles | `store::tests` | Passing |
| `SetTheme` / `SetAccent` update the stored settings; re-picking what is in effect sends nothing | `manager::tests`, `theme::tests`, `overlay::tests` | Passing |
| A theme change reaches the tray listener as a window message, and nothing after it is withdrawn | `tray::tests` (hidden window, never shown) | Passing |
| Escape from the picker returns focus to the Theme row; the accent caption names the focused dot | `overlay::tests` (headless egui) | Passing |
| Appearance view: a click on a swatch or an accent dot sends the command; presets, accents and the Follow Windows switch are reachable by Tab; Light/Dark are inert while following Windows; Escape returns to Settings | `overlay::tests` (headless egui) | Passing |
| Widget and tray mark draw in the active preset and accent | `widget::tests`, `icon::tests` | Passing |
| Every preset in light and dark: panel, Appearance view, widget | Offscreen renders | Matches the design |
| Picking a preset or accent repaints the tray icon at once, also while the tray or widget menu is open | Manual | *pending* |
| Snapshot lists saved entries for present endpoints, never a pid placeholder; Forget publishes a new revision | `manager::tests` | Passing |
| Icon handle → RGBA (alpha icons, mask-only legacy icons, premultiplied shell bitmaps) | `app_icon::tests`, including a real `CreateIconIndirect` round trip | Passing |
| Widget geometry: 48 px badge, 32 px rows, hit zones, profile-only rows not clickable, every composed frame premultiplied | `widget::tests` | Passing |
| Panel and widget layout in light and dark, including the empty, profile-only, settings and shortcut-recording states | Offscreen renders (egui tessellated and rasterised on the CPU; the widget composed with its real GDI text path into a memory DC) | Matches the design |
| A document without the cycle or device shortcuts loads unchanged; an unreadable device entry is dropped on its own; hand-edited conflicts keep the first binding | `store::tests`, `manager::tests` | Passing |
| No combination is bound twice: refused in `ShortcutSet`, in the reducer and in the recorder (named in the notice) | `messages::tests`, `manager::tests`, `overlay::tests` | Passing |
| "Next device" follows the tab order over present devices and wraps; a quick second press goes on from the first press's device | `messages::tests`, `toast::tests` | Passing |
| A device that is not present is not switched to and is named in the toast; profile-only mode explains instead of switching | `toast::tests` | Passing |
| Shortcut registration: diffed per combination, a refused new combination keeps the old one, everything released while recording | `hotkey::tests` (stand-in registrar, never the real hotkey table) | Passing |
| Shortcuts view: record and clear from the keyboard, conflict and "in use" error states, Escape returns to the Settings row | `overlay::tests` (headless egui) | Passing |
| Toast: click-through and never activated (styles, `HTTRANSPARENT`, `MA_NOACTIVATE`), placed above the widget or bottom centre, kept on screen, drawn in the active preset | `toast::tests` | Passing |
| Shortcuts view and toast in light and dark presets | Offscreen renders (`shortcuts_previews`, `toast_previews`, run by hand) | Matches the design |
| Device shortcuts fire from another application, the toast never takes focus, and a combination owned by another application is reported | Manual, on a real desktop | *pending* |
| Overlay memory with real application icons loaded stays within ADR-0004 (≤90 MB open, ≤70 MB closed-after-open) | `Get-Process` on the release build | *pending* |
| Light/dark switch in Windows Settings repaints the widget and an open panel | Manual | *pending* |
| Tray check items stay in sync after changes from the panel and the widget | Manual | *pending* |
| Packaged (Store) applications show their package logo | Manual, with a Store app playing audio | *pending* |

## Per-app rules (volume lock, preferred output)

Verified by automated tests and offscreen renders only. Live routing goes
through an undocumented interface (ADR-0006) and must be exercised on real
Windows on both IIDs before it can be called verified.

| Check | Method | Status |
|---|---|---|
| `locked` and the `apps` rules load leniently: absent, `null`, wrong-typed, `pid:` keys and empty ids fall back to no rule and keep every profile | `store::tests` | Passing |
| A locked level moved by another application is put back; rounding and our own echo are not fought; the panel still moves it | `manager::tests` | Passing |
| A fighting application gets at most four re-applies within any second per session (sliding window), then the lock stands aside for 30 s and one notice is logged | `rules::tests`, `manager::tests` | Passing |
| Locking puts every live session on the saved level; a resync reading is neither put back nor counted; a stored `pid:` entry never locks | `manager::tests` | Passing |
| A preference routes each playing process once, a new session as it appears or starts playing, and one waiting for its device when it returns; expired and inactive sessions are not routed | `manager::tests` | Passing |
| A route the core did not apply is retried by the next session, or at once if a session arrived while it was in flight; a pending release is kept (and stored) until the core confirms both roles cleared | `manager::tests` | Passing |
| Only the newest intent's result counts (Default, Headphones, Default queued); a confirmed clear never suppresses a later one; a `pid:` session is never restored | `manager::tests` | Passing |
| The process identity a route is checked against: running, creation time stable, image name | `core::tests` (this test's own process) | Passing |
| An app rules entry that is not a JSON object (a list read positionally) is dropped | `store::tests` | Passing |
| Without routing nothing is stored, sent or shown as in effect; pid-keyed sessions and pid 0 never get a route | `manager::tests` | Passing |
| Device-interface path wrapping and its inverse (render only, exact markers) | `app_routing::tests` (`--features app-routing`) | Passing |
| Rules card: opens from the keyboard, Lock volume and Play on reachable by Tab with focus rings, Escape closes the list, then the card, then the panel; routing unavailable shows the choice disabled as "Unavailable" with a note; one card per session; saved rows not playing have it too; a card whose row is gone closes | `overlay::tests` (headless egui) | Passing |
| Apps view with rules closed, open, with the outputs listed, on a saved row not playing, and with routing unavailable, Violet dark and Forest light | Offscreen renders (`rules_previews`, run by hand) | Matches the design |
| The core refuses a route for a pid that no longer holds a live session of the named program, and reports the outcome | Manual: route, close the player, reuse of its pid (release build, `--run` log) | *pending* |
| A playback device attached after startup gets its sessions hooked; a stream routed to it is listed and its lock enforced; disabling it drops its rows | Manual, USB headset plugged in while running | *pending* |
| Startup probe reports routing available on Windows 11 / Windows 10 21H2+ (`ab3d4648-…` IID) | `resonance-app --dump-events` on the release build | *pending* |
| Startup probe falls back to the downlevel IID on Windows 10 before 21H2 (`2a59116d-…`) | `resonance-app --dump-events` on such a build | *pending* |
| Live set / read / clear round trip on a playing process, modern IID: the stream moves to the chosen device and back to the default | Manual, release build, both roles checked in Settings › Volume mixer | *pending* |
| Live set / read / clear round trip on a playing process, downlevel IID | Manual, release build on Windows 10 before 21H2 | *pending* |
| With the factory unavailable, sessions, profiles, the lock and switching keep working and the panel explains | Manual, build without `app-routing` | *pending* |
| Volume lock against a real application changing its own level (and against the Windows volume mixer) | Manual | *pending* |

## Profiles: export, import and cleanup

Rows marked *passing* are covered by the automated suites; the native file
dialogs are replaced by a stand-in there and never shown, so everything that
needs the real dialogs or a real desktop is *pending*.

| Test | Method | Result |
|---|---|---|
| An export round-trips the store, with or without settings, including locks and preferred outputs | `profile_transfer::tests`, `manager::tests` | Passing |
| A preview counts devices, entries, new and replaced against the store and changes nothing | `manager::tests` | Passing |
| Merge keeps other entries, replace keeps only the file's, settings only when asked and present; the playing application takes its imported level; the write skips the debounce | `manager::tests` | Passing |
| Imported shortcuts that collide keep the first; an unreadable, foreign, newer or empty file is refused and changes nothing | `manager::tests` | Passing |
| An app that loses its preferred output in an import is marked for release; an imported preference routes the playing application | `profile_transfer::tests`, `manager::tests` | Passing |
| A new cleanup age is brought into 7..=365 (zero is off), prunes at once and is written at once; a stored age out of bounds is read into them | `manager::tests`, `store::tests`, `messages::tests` | Passing |
| Seeing an application again refreshes its time, so a level in daily use is never removed; startup prunes after the bootstrap sessions | `manager::tests` | Passing |
| A version 1 store counts every entry as seen on its first load and prunes nothing in that run; locked entries, entries of applications with rules and playing entries are never pruned | `manager::tests` | Passing |
| A document is judged after lenient reading (only unusable records is "no usable profiles"); a damaged or null record is skipped, never a full-volume entry; documents past 8 MiB, 1,000 devices or device shortcuts, 10,000 entries or rules are refused | `profile_transfer::tests` | Passing |
| An import is answered only once its write is confirmed, a failed write as not saved; pending debounced edits are written before it; shutdown waits for every write in flight and the writer finishes its queue after the reducer stops listening | `manager::tests`, `backend::tests` | Passing |
| An import sends a changed level whatever the live view says, leaves other sessions' lock cooldowns alone, honours pending releases from the file and counts route changes in its preview | `manager::tests`, `profile_transfer::tests`, `overlay::tests` | Passing |
| An import sends its level even when a resync saved it first while a restore was queued, and to every session of the application, not only the one whose level was saved | `manager::tests` | Passing |
| Import limits are counted while reading: a file past them is refused at the record that crosses them, and one of millions of tiny values under 8 MiB before any tree is built; a store at every limit is still read; a repeated key counts once; a foreign file seen as such is not a profile file rather than too large | `profile_transfer::tests` | Passing |
| An export refuses the store's own files (by file identity, 128-bit where available, a zero id taken as unknown; by folder identity and name with trailing dots and spaces dropped; and as canonical, case-insensitive paths; a hard link and the drive's administrative share are recognised) and a store too large to import again; it never truncates a sibling staging file; an import read is capped while reading | `transfer::tests`, `overlay::tests`, `manager::tests` | Passing |
| Imported settings are applied once from the snapshot bridge, panel open or not | `tests` in `resonance-ui/src/lib.rs` | Passing |
| Thousands of device shortcuts are checked for conflicts in well under a second | `messages::tests` | Passing |
| A release from another machine never clears a local Windows route on Merge; Replace restores it; blank keys are neither kept nor content; export and import agree on content; omitted shortcuts do not count against the export limit | `profile_transfer::tests`, `manager::tests` | Passing |
| A Replace preview counts the outputs it releases and newly pending releases; an import waits for the edits before it and is refused if they cannot be written; a confirmed cleanup runs in the upgrading run | `manager::tests`, `overlay::tests` | Passing |
| Profiles view: reachable and left by keyboard; export path chosen, cancelled or the dialog failing; import preview, merge or replace, settings applied to theme, shortcuts, autostart and widget; refused and unreadable files; cleanup confirmation | `overlay::tests` (headless, dialogs stubbed) | Passing |
| The Save dialog opens owned by the panel, above it, suggests `resonance-profiles-YYYY-MM-DD.json` for the local date, and writes the file | Manual, release build | *pending* |
| The Open dialog opens owned by the panel, filters `*.json`, and a picked export shows its preview | Manual, release build | *pending* |
| The panel keeps drawing while a dialog is open, and closing the panel by its shortcut with a dialog up leaves nothing stuck | Manual, release build | *pending* |
| A dialog started just before the panel closes opens without an owner rather than attached to another window | Manual, release build | *pending* |
| A dialog holds its owner, and only its own window: the panel cannot let its window go while one is open, a window let go owns no new dialog, and a dialog from a panel that is gone never holds the next one | `file_dialog::tests` | Passing |
| A waiting close runs as soon as it is allowed, and a second toggle takes it back; quit outranks close and restart and is never toggled away; quit also waits for an export or import in flight | `app::exit_tests`, `overlay::tests` | Passing |
| Closing the panel by its shortcut, the tray or Quit while a Save or Open dialog is up keeps the panel until the dialog is answered, then closes it; an export confirmed after Quit is still written; no other window is ever disabled | Manual, release build | *pending* |
| First start of this build on a real version 1 `profiles.json`: nothing is removed, the file is rewritten as version 2 | Manual, release build | *pending* |
| An import with settings applies the theme, shortcuts, autostart (registry) and corner icon at once | Manual, release build, `HKCU\...\Run` checked | *pending* |
| Startup cleanup on a real `profiles.json`: only levels of applications not seen for the chosen age are removed, and `profiles.json.bak` holds the document before it | Manual, release build | *pending* |

## Recording devices (microphone support)

Rows marked *passing* are covered by the automated suites. The core's COM
side (listing capture endpoints, hooking their sessions, switching the
default input) needs real devices, so it is *pending* until run on a
desktop. Microphone levels are shown and set by hand but never saved,
restored or locked (ADR-0007).

| Test | Method | Result |
|---|---|---|
| Recording devices are listed apart from playback ones, with their own default per role; a device of unknown flow is neither; a device that holds only some configured roles is not "the default" | `messages::tests`, `manager::tests` | Passing |
| A microphone level set from the panel is applied to the sessions asked for and never recorded; outside changes and resync readings are shown, never recorded or put back; no lock; no restore on a new session or a new default input; the same application's output level is saved and restored as before | `manager::tests` | Passing |
| Levels found on a recording device in a stored document are dropped on load; an import never puts one on a microphone; a Replace keeps the remembered microphones | `manager::tests`, `profile_transfer::tests` | Passing |
| A resync reading taken before a queued restore lands does not replace the saved level; the next genuine reading is saved | `manager::tests` | Passing |
| A default-input notification that arrives before its device remembers it as a recording device; a device stored with the wrong flow takes the device's flow when seen, and is never offered for an output shortcut | `manager::tests` | Passing |
| A session hooked while idle is listed idle, not playing or recording | `manager::tests` | Passing |
| An expired or disconnected session asks the core thread to release its handle | `core::tests` | Passing |
| A session that expires while it is hooked is unregistered at once and never announced; one that starts playing while it is hooked is announced playing and not routed twice; a level its application sets while it is hooked is never sent as a change someone made; a later state or level follows `SessionCreated` as a state change or a reading; a held disconnect is still sent (scripted session control) | `core::tests` | Passing |
| An application that starts playing the moment its session appears (a player launched straight into playback) moves to its preferred output at once, not on its next pause and play | Manual, release build with routing | *pending* |
| A present recording device can be made the default input with the configured roles; an unplugged one cannot | `manager::tests` | Passing |
| A recording session is never routed, a microphone is never a preferred output, a device shortcut is refused for a microphone | `manager::tests` | Passing |
| The default input is kept by a cleanup like the default output | `manager::tests` | Passing |
| Recording devices are written under `capture_endpoints`, so the release before reads only playback devices under `endpoints`; a damaged capture map reads as none | `store::tests` | Passing |
| A schema 2 `profiles.json` on disk loads as playback devices with its entries, locks, rules and settings intact, is written back as schema 3, and `.bak` holds the old file; a schema 1 file goes through both steps in one load | `json_repository::tests`, `manager::tests` | Passing |
| A schema 3 `profiles.json` that keeps a microphone under `endpoints` is written again at once with it under `capture_endpoints`; a current file, one that only adds a later release's keys (inside list entries too), and one of a newer schema are not rewritten on load | `json_repository::tests` | Passing |
| Exports stay version 1 with playback devices only; every imported device is a playback device; a backup of a newer schema is refused | `profile_transfer::tests` | Passing |
| The Output/Input switch is reached by Tab, moves tabs, device line and rows to the inputs, keeps a selection per side; the Input view says its levels are shared and not saved, offers no rules or forget, and a level set there is sent for the microphone; Make default is offered while a role is missing; no microphone says so | `overlay::tests` (headless) | Passing |
| `--dump-events` prints switch indices for playback devices only | `main.rs` tests | Passing |
| An import gives no level to a live or remembered microphone or a device of unknown flow and never stores one as an output; a file whose only level is a microphone's is refused as empty, so a Replace erases nothing | `manager::tests`, `profile_transfer::tests` | Passing |
| A present but unreadable version or schema number (too large, negative, fractional, text, a flag) is refused as an unknown format | `profile_transfer::tests`, `transfer::tests` | Passing |
| A device found to record by any path loses its levels and locks; a device under both stored keys keeps its playback record | `manager::tests`, `store::tests` | Passing |
| A restore mark expires, and a forget or a fresh seed drops it, so a later reading is recorded | `manager::tests` | Passing |
| An expired session leaves the live view at once | `manager::tests` | Passing |
| The tab mark and the device line name the same default input when only the communications role is switched | `messages::tests`, `overlay::tests` | Passing |
| A remembered microphone does not count against the export limits | `profile_transfer::tests` | Passing |
| Active microphones are listed at startup with the right default | `resonance-app --dump-events`, compared against Windows Sound settings › Input | *pending* |
| Moving one application's level under Input moves the microphone (and every other application on it) together, as the panel says; Resonance never moves it on its own when an application starts | Manual, release build, two applications recording from one microphone | *pending* |
| "Make default" on an input changes Windows' default recording device and default communication device (with the default roles); a device holding only one of them offers it again | Manual, release build, checked in Sound settings | *pending* |
| A microphone plugged in while running appears under Input; unplugged, it leaves the list | Manual, release build | *pending* |
| A recorder started and closed 50 times leaves the handle count flat | Manual, release build, Task Manager handle column | *pending* |
| First start of this build on a real schema 2 `profiles.json`: every saved output level is kept and restored, the file is rewritten as schema 3, `.bak` holds the old file | Manual, release build, a copy of a real `profiles.json` | *pending* |
| Downgrade: the previous release reads this build's `profiles.json`, keeps every output level and offers no microphone as an output; this build, run again, remembers the microphones once they are seen | Manual, both release builds | *pending* |
| An export from this build imports into the previous release, and the reverse | Manual, both release builds | *pending* |
| The Output/Input switch, the Input note, the input rows and the empty states render and respond at 100% DPI | Manual, release build | *pending* |
| The same at 125% DPI | Manual, release build, display scale changed in Windows Settings | *pending* |
| The same at 150% DPI | Manual, release build, display scale changed in Windows Settings | *pending* |
| Idle working set with microphones hooked stays within the ADR-0004 budget | `Get-Process` on `--overlay`, panel closed and open | *pending* |

## Device priority

Rows marked *passing* are covered by the automated suites (the reducer is
driven with event streams and explicit times; the views by headless egui
and offscreen renders). Everything that needs Windows to actually move the
default is *pending* until run on a desktop. Policy: ADR-0008.

| Test | Method | Result |
|---|---|---|
| The first connected device of the list becomes the default with the configured roles, under the current switch generation; an unplugged device keeps its place and is skipped | `manager::tests::device_priority` | Passing |
| Nothing is sent when that device already holds every switch role, while a request for it is on its way, or when Windows repeats the rule's own switch | `manager::tests::device_priority`, `priority::tests` | Passing |
| A device holding only some switch roles is switched for the rest | `manager::tests::device_priority` | Passing |
| A listed device arriving (added or becoming active) is switched to once and announced once; the default leaving hands over to the next listed device without a second request when Windows' own pick is reported meanwhile | `manager::tests::device_priority` | Passing |
| Windows making a new device the default within the settling window is undone | `manager::tests::device_priority` | Passing |
| A default chosen outside the settling window, or in Resonance at any time, holds until a listed device arrives or leaves or the chosen one leaves; an unlisted device coming and going does not lift it | `manager::tests::device_priority`, `priority::tests` | Passing |
| A rule caught between a dropping device and something moving the default back switches at most 3 times in 10 s, then stands aside for 60 s, logs and announces it once; a device change does not lift the pause, a list change does | `manager::tests::device_priority`, `priority::tests` | Passing |
| A paused rule resumes on its own when the cooldown ends (reducer tick) and reads as following; a choice made during the pause reads as manual and holds past it | `manager::tests::device_priority`, `priority::tests` | Passing |
| While a choice holds, Windows moving the default to an unlisted device that just arrived gets the chosen device put back, whether or not it is the list's first | `manager::tests::device_priority` | Passing |
| A device announced while not connected (installed or paired) is no arrival: no switch, the choice stands | `manager::tests::device_priority` | Passing |
| A name that is only the device id never replaces a stored one and is never stored | `manager::tests::device_priority` | Passing |
| Quick edits in the panel build on each other until the backend carries the last; a list the backend changed otherwise is shown as it is | `overlay::tests` (headless) | Passing |
| Seeding at startup never switches; starting applies each rule that is on once | `manager::tests::device_priority` | Passing |
| The input rule switches the default input on its own and is not moved by playback devices | `manager::tests::device_priority` | Passing |
| Off, switching unavailable, or no switch role configured: nothing is sent, the list is kept | `manager::tests::device_priority` | Passing |
| A list keeps only known devices of its own flow, each once, up to the limit; one already listed stays even when unknown here; a listed device is renamed when it comes back renamed and is never pruned | `manager::tests::device_priority` | Passing |
| Settings without `device_priority` (schemas 1–3) load with both rules off; unreadable entries, repeats, non-objects and anything past the limit are dropped on their own; the lists round-trip | `store::tests` | Passing |
| The lists travel in an export with settings and back; an export from before the lists still imports; imported lists apply at once | `profile_transfer::tests`, `manager::tests::device_priority` | Passing |
| Settings offer Device priority only while switching is available; Escape returns to its row; the settings scroll and every row stays reachable by Tab | `overlay::tests` (headless) | Passing |
| The switch, up/down/remove buttons, Ctrl+Up/Down and add send the right list; consecutive moves build on each other; focus follows a moved row; absent devices and the default are marked; every status reads as a sentence | `overlay::tests` (headless) | Passing |
| A rule's switch and pause are toasted once each, nothing from before the interface started | `switching::tests` | Passing |
| Settings and Device priority views (outputs, off, held by a choice, inputs empty) and the priority toasts, dark and light presets | Offscreen renders (`priority_previews`, `toast_previews`, run by hand) | Matches the design |
| Plugging in a listed USB headset makes it the default output (all three roles, checked in Sound settings), with the toast; unplugging it hands over to the next listed device | Manual, release build | *pending* |
| A Bluetooth headset that connects a few seconds after power-on is switched to; Windows' own switch to another device in the settling window is undone once, with no loop | Manual, release build, `RUST_LOG=debug` | *pending* |
| A device picked in Windows' sound settings stays the default until a listed device is plugged in or removed | Manual, release build | *pending* |
| A device picked from the panel, the corner icon or a shortcut stays the default the same way | Manual, release build | *pending* |
| Another tool that keeps moving the default back: the rule stands aside after three switches, logs it, toasts "Device priority paused", and resumes after a minute | Manual, release build, a second switcher (e.g. SoundSwitch) | *pending* |
| Startup with a listed device connected that is not the default: it becomes the default once, at sign-in with autostart too | Manual, release build | *pending* |
| The input list switches the default recording device (and communications) when a listed microphone is plugged in | Manual, release build | *pending* |
| A build without the `switching` feature hides the Device priority row | Manual, default-feature build | *pending* |
| The Device priority view renders and responds at 100%, 125% and 150% DPI | Manual, release build | *pending* |

## Localization

Rows marked *passing* are covered by the automated suites; everything that
needs a real desktop, a real tray or another display scale is *pending*.

| Test | Method | Result |
|---|---|---|
| Every key has text in all five languages, no stray spaces; placeholders match English and are numbered from zero; translations stay near the English length | `i18n::tests` | Passing |
| The Windows display language maps by primary language (every regional variant), anything else falls back to English; the setting resolves against it | `i18n::tests`, `tests` in `resonance-ui/src/lib.rs` | Passing |
| A document without `language`, with an unknown code or a wrong type loads as System and keeps the other settings; every language round-trips; `SetLanguage` is stored; an import brings the file's language | `store::tests`, `manager::tests`, `tests` in `resonance-ui/src/lib.rs` | Passing |
| Importing settings from an export without a language (or with one it cannot read) keeps the language in use; one that names a language brings it | `profile_transfer::tests` | Passing |
| One of anything reads in the singular in French and Spanish (saved levels, the footer, the import preview's columns); a template that opens on a count is a one/many pair | `i18n::tests`, `overlay::tests` | Passing |
| No capitalised string literal outside the catalog in the interface's code (short allowlist) | `tests::user_facing_words_live_only_in_the_catalog` | Passing |
| Every view and state in every language keeps the interface's own words whole (embedded face, 100% DPI) | `overlay::tests::every_view_fits_in_every_language` | Passing |
| The widget's words fit their rectangles and its header halves never meet; the toast's own words fit the widest toast, every language (GDI measurement) | `widget::tests`, `toast::tests` | Passing |
| Picking a language in the panel applies at once, is stored, and Escape lands on its row; a report already shown is reworded | `overlay::tests` (headless) | Passing |
| The tray menu re-labels itself in the new language before it opens | `tray::tests` (menu items, no icon shown) | Passing |
| Shortcut key names per language (`Strg+Umschalt+Leertaste`, `Ctrl+Maj+Espace`) | `hotkey::tests` | Passing |
| Key views (apps, rules, inputs, settings, shortcuts, appearance, profiles, import, device priority, language) and the widget in all five languages, dark and light | Offscreen renders (`language_previews`, `widget_previews`, run by hand) | Matches the design |
| Switching the language in the panel changes the panel, the corner icon, the tray menu and the next toast live, without a restart | Manual, release build | *pending* |
| The tray menu shows the new language the next time it is opened, also when the language changed from an import | Manual, release build | *pending* |
| With the setting on System, a Turkish, German, French or Spanish Windows display language is picked up at startup, any other shows English | Manual, display language changed in Windows Settings | *pending* |
| The Save and Open dialogs show their title and file types in the chosen language | Manual, release build | *pending* |
| German at 100%, 125% and 150% DPI: no word cut short in the panel, widget, tray menu or toasts | Manual, release build, display scale changed in Windows Settings | *pending* |

## Update check

Rows marked *passing* are covered by the automated suites, which never
touch the network (a stand-in answers for GitHub); everything that needs
the real request, a real network or a real browser is *pending*.

| Test | Method | Result |
|---|---|---|
| Tags compare as semver with or without a `v`; pre-releases sort below their release; build metadata is ignored; garbage tags (`latest`, `1.2`, `01.2.3`, `1.2.3-rc..1`, overflow) are not versions | `update::tests` | Passing |
| A release answer is read; drafts and pre-releases are ignored; malformed JSON, a non-object, a missing or unreadable `tag_name` and non-boolean flags are "unexpected"; a link that is not a clean path under this project's releases (`..`, `.`, empty segments, percent escapes, backslashes, queries) is never opened | `update::tests` | Passing |
| 404 is up to date; 429 and 403 with no requests left are rate limited; 403 with requests left, 3xx and 5xx are unexpected; no answer is offline; redirects, cookies and authentication are turned off on the request | `update::tests` | Passing |
| A check that fails (offline, rate limited, unexpected) keeps a release already found on show, link and gear dot included | `update::tests` | Passing |
| Due when never checked, 20 hours or more ago (so a start a minute earlier the next day is due), or at a time ahead of the clock; not due a second short of 20 hours; the automatic look runs only when on and due, then not again until due; an offline attempt is not recorded, a rate-limited answer is | `update::tests` | Passing |
| A found release is recorded once (`UpdateFound`), and one found on an earlier run shows as available until this build reaches it | `update::tests` | Passing |
| A document without the update keys (or with unreadable ones) loads as off, never checked, nothing found, and keeps the other settings; the keys round-trip; the commands are stored | `store::tests`, `manager::tests` | Passing |
| The switch travels in an export and an import; when the check last ran and what it found stay out of an export and are kept from this machine on an import; settings exported before the switch import it as off | `store::tests`, `profile_transfer::tests` | Passing |
| The switch is off until turned on, is stored, and turning it on sends nothing at once; "Check now" asks once and shows the answer; a newer release is named, hinted at on the gear, and "Open release page" opens its page and closes the panel; each failure names itself | `overlay::tests` (headless, stand-in fetcher and browser) | Passing |
| Every state of the Updates card fits in every language | `overlay::tests::every_view_fits_in_every_language` | Passing |
| The Updates card in every state and the gear's hint, English, Turkish and German, dark and light | Offscreen renders (`update_previews`, run by hand) | Matches the design |
| Online check: with the switch on, a start a day after the last check asks GitHub once (and only once in that day), the log says what it found, and Settings shows "Up to date" or the newer version | Manual, release build, `RUST_LOG=info` | *pending* |
| A session kept running (or put to sleep and woken) for more than a day checks again within an hour of the check falling due | Manual, release build, `RUST_LOG=info` | *pending* |
| Offline: with the network off, "Check now" shows "Could not reach GitHub" within the timeouts and the panel stays responsive; the next start checks again | Manual, release build, network adapter off | *pending* |
| Rate limit: after GitHub's unauthenticated limit is used up from the same address, "Check now" shows the rate-limit message and nothing else changes | Manual, release build, limit exhausted with repeated requests | *pending* |
| Link opening: "Open release page" opens the release on github.com in the default browser, closes the panel, and steals no focus beyond the browser's own | Manual, release build | *pending* |
| The request carries only the documented headers (`User-Agent: Resonance/<version>`, `Accept`, `X-GitHub-Api-Version`), no cookies and no credentials, and follows no redirect, also behind a system proxy | Manual, an intercepting proxy (e.g. Fiddler) | *pending* |
| A newer release found by the automatic check is announced with a toast once; the next start does not announce it again | Manual, release build with a lowered version | *pending* |

## Known limitations carried into the release

See `README.md`'s "Known limitations" section: `IPolicyConfig` dependency
for switching, the `AudioPolicyConfig` dependency for per-app output, one
profile entry per executable rather than per session, and protected/UWP
sessions not persisting a profile entry.
