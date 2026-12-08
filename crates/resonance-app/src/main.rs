//! Resonance binary.
//!
//! Three modes exist today:
//!
//! - `--dump-events`: start the audio core only, print the active render
//!   endpoints, and then print every device and session event the core
//!   reports until the process is interrupted (Ctrl+C, or the `quit`
//!   console command).
//! - `--run`: start the full backend (audio core + state manager +
//!   persistence, see [`backend`]) and keep it running until `quit`, printing
//!   audio events and snapshot revisions to stdout instead of showing any UI.
//!   Useful for verifying the backend on its own.
//! - `--overlay`: start the full backend and hand its command sender and
//!   snapshot receiver to `resonance_ui::run`, which owns the tray icon,
//!   the global keyboard shortcut, and the overlay window itself. This is
//!   the real application, and what runs when no argument is given (a
//!   double-click, the WinGet alias, a Start menu shortcut); the other two
//!   modes exist for debugging.
//!
//! The binary is a GUI-subsystem program, so starting it from Explorer or
//! the autostart entry opens no console window. Every invocation except the
//! overlay (`--overlay` or no arguments) attaches to the console of the
//! terminal that started it before printing anything; see [`console`].

#![cfg_attr(not(test), windows_subsystem = "windows")]

mod autostart;
mod backend;
mod console;
mod fatal;
mod panic_hook;
mod single_instance;

use std::io::{self, BufRead, Write};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::thread;

use crossbeam_channel::{unbounded, Receiver, Sender};
use resonance_core::core::{self, CoreStartup};
use resonance_core::messages::{
    AudioEvent, CoreCommand, CoreError, EndpointView, ProcessKey, RoleSet, SessionInstanceId,
    Snapshot,
};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

const USAGE: &str = "\
resonance-app

USAGE:
    resonance-app
    resonance-app --overlay
    resonance-app --run
    resonance-app --dump-events

With no arguments, Resonance starts the tray app, exactly like --overlay.

OPTIONS:
    --dump-events    Start the audio core only, then stream audio device and
                     session events to stdout until interrupted (Ctrl+C) or
                     the `quit` console command.
    --run            Start the full backend (audio core, state manager,
                     persistence) and keep it running, printing audio events
                     and snapshot revisions, until `quit`. No overlay/tray UI:
                     this is for backend verification only.
    --overlay        Start the full backend and the overlay/tray UI. This is
                     the real application, and the default when no argument
                     is given.
    -h, --help       Show this message.

ENVIRONMENT:
    RESONANCE_LOG    Log filter (default: info). Example: RESONANCE_LOG=trace
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    DumpEvents,
    Run,
    Overlay,
}

impl Mode {
    /// Whether this mode starts the full backend, and therefore the
    /// persistence thread that owns the profile store on disk.
    ///
    /// This is what decides whether the single-instance guard applies. The
    /// point of the guard is to stop two copies of the application from
    /// fighting over two process-wide resources — the global keyboard
    /// shortcut and the profile store — and it is the backend that claims
    /// both. `--dump-events` claims neither: it starts the audio core alone,
    /// only listens, and writes nothing, so it is deliberately left
    /// unguarded and can be run alongside a live instance to observe it,
    /// which is the entire reason that mode exists.
    fn starts_backend(self) -> bool {
        match self {
            Mode::Run | Mode::Overlay => true,
            Mode::DumpEvents => false,
        }
    }

    /// Whether a fatal error (a backend or UI failure, or a panic) is shown
    /// in a message box. Only the overlay runs with no console, where an
    /// error printed to stderr would be seen by nobody; see `fatal`.
    fn reports_fatal_errors_in_a_message_box(self) -> bool {
        match self {
            Mode::Overlay => true,
            Mode::DumpEvents | Mode::Run => false,
        }
    }
}

/// What the command line asks for, decided before anything is started.
#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    /// `-h` or `--help`: print the usage text and exit successfully.
    Help,
    /// An argument that is not recognised: report it with the usage text and
    /// fail.
    UnknownArgument(String),
    /// Start the given mode.
    Start(Mode),
}

impl Invocation {
    /// Whether this invocation attaches to the console of the process that
    /// started it, so that what it prints is seen there.
    ///
    /// Everything but the overlay does: the help and error text, and the two
    /// developer modes, exist to be read in a terminal. The overlay never
    /// does. Attached, it would share the terminal's console, and closing
    /// that terminal window would end the application with it. Its log
    /// output (written to stderr) still reaches a redirect it is started
    /// with (`2> log.txt`), and a fatal error is shown in a message box.
    fn attaches_console(&self) -> bool {
        match self {
            Invocation::Start(Mode::Overlay) => false,
            Invocation::Start(Mode::DumpEvents | Mode::Run)
            | Invocation::Help
            | Invocation::UnknownArgument(_) => true,
        }
    }

    /// Whether this invocation reads commands from standard input and stops
    /// when it ends. `--run` does: with no input it would shut the backend
    /// down right after starting it. `--dump-events` keeps streaming events
    /// when its input ends, so it does not need one.
    fn needs_input(&self) -> bool {
        matches!(self, Invocation::Start(Mode::Run))
    }
}

/// What to do once the console has been looked for.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Carry on.
    Proceed,
    /// Nothing printed could be seen: exit without a word.
    ExitQuietly,
    /// There is output but no input to read `--run`'s commands from.
    NoInput,
}

/// Decides whether an invocation that attaches to the console can go ahead
/// with the streams it ended up with.
///
/// Without output (no parent console and no redirect, as with `--help` run
/// from a shortcut) there is nobody to tell anything, so it exits quietly; see
/// the `console` module for why this is not a message box. With output but
/// no input — a parent without a console that redirected only the output,
/// such as a scheduler or a script host — `--run` reports that it needs a
/// console and exits, rather than allocating a console window of its own.
///
/// An invocation that does not attach (the overlay) always goes ahead: it
/// needs no console, and reports a fatal error in a message box.
fn console_verdict(invocation: &Invocation, streams: console::Streams) -> Verdict {
    if !invocation.attaches_console() {
        Verdict::Proceed
    } else if !streams.output {
        Verdict::ExitQuietly
    } else if invocation.needs_input() && !streams.input {
        Verdict::NoInput
    } else {
        Verdict::Proceed
    }
}

/// Reads the arguments (without the program name). `--help` wins as soon as
/// it is seen and an unknown argument fails as soon as it is seen, whichever
/// comes first; of several modes the last one given is started. No arguments
/// at all (a double-click, the WinGet alias, a Start menu shortcut) start the
/// overlay, exactly like `--overlay`, which the autostart entry passes.
fn parse_args(args: impl IntoIterator<Item = String>) -> Invocation {
    let mut mode = None;
    for arg in args {
        match arg.as_str() {
            "--dump-events" => mode = Some(Mode::DumpEvents),
            "--run" => mode = Some(Mode::Run),
            "--overlay" => mode = Some(Mode::Overlay),
            "-h" | "--help" => return Invocation::Help,
            _ => return Invocation::UnknownArgument(arg),
        }
    }
    Invocation::Start(mode.unwrap_or(Mode::Overlay))
}

fn main() -> ExitCode {
    let invocation = parse_args(std::env::args().skip(1));

    if invocation.attaches_console() {
        match console_verdict(&invocation, console::attach_to_parent()) {
            Verdict::Proceed => {}
            Verdict::ExitQuietly => return ExitCode::FAILURE,
            Verdict::NoInput => {
                write_ignoring_errors(
                    io::stderr(),
                    "error: --run reads its commands from a console; start it from a \
                     terminal, or give it input (for example `echo quit | resonance-app --run`)\n",
                );
                return ExitCode::FAILURE;
            }
        }
    }

    let mode = match invocation {
        Invocation::Start(mode) => mode,
        Invocation::Help => {
            write_ignoring_errors(io::stdout(), USAGE);
            return ExitCode::SUCCESS;
        }
        Invocation::UnknownArgument(arg) => {
            write_ignoring_errors(
                io::stderr(),
                &format!("error: unknown argument `{arg}`\n\n{USAGE}"),
            );
            return ExitCode::FAILURE;
        }
    };

    init_logging();

    // Installed before anything that can panic is started, so a panic during
    // backend startup is still logged. It can only flush once the backend
    // exists to be flushed; see the module docs.
    panic_hook::install(mode.reports_fatal_errors_in_a_message_box());

    // Held for the rest of `main` so the mutex name stays claimed for as long
    // as this process runs. `--help` and the argument-error paths have already
    // returned above without reaching this point: asking for usage text while
    // the application is running is not a second instance of anything, and
    // refusing to print it would be a pointless obstruction.
    let _instance_guard = if mode.starts_backend() {
        match single_instance::acquire() {
            single_instance::Instance::Only(guard) => Some(guard),
            single_instance::Instance::AlreadyRunning => {
                println!("Resonance is already running; this instance will exit.");
                info!("another instance holds the single-instance mutex, exiting quietly");
                return ExitCode::SUCCESS;
            }
        }
    } else {
        None
    };

    match mode {
        Mode::DumpEvents => dump_events_mode(),
        Mode::Run => run_mode(),
        Mode::Overlay => overlay_mode(),
    }
}

/// Writes `text` and ignores a failure, where `print!` would panic.
///
/// A GUI-subsystem program is not waited for by every shell: PowerShell 5.1
/// can close the pipe of `> file` before the program has written to it.
/// The usage text is not worth a panic over that.
fn write_ignoring_errors(mut out: impl Write, text: &str) {
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

fn init_logging() {
    let filter =
        EnvFilter::try_from_env("RESONANCE_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    // Logs go to stderr: stdout carries what the developer modes print for
    // the reader, and `--overlay 2> log.txt` captures the log on its own.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(io::stderr)
        .init();
}

#[derive(Debug, Clone)]
struct SessionSnapshot {
    instance: SessionInstanceId,
    process: ProcessKey,
    volume: f32,
    muted: bool,
}

fn dump_events_mode() -> ExitCode {
    let (cmd_tx, cmd_rx) = unbounded::<CoreCommand>();
    let (ev_tx, ev_rx) = unbounded::<AudioEvent>();

    let core = match core::spawn(cmd_rx, ev_tx) {
        Ok(core) => core,
        Err(err) => {
            eprintln!(
                "error: audio core failed to start: {}",
                describe_error(&err)
            );
            return ExitCode::FAILURE;
        }
    };

    print_startup(core.startup());

    println!();
    println!("listening for device and session events (Ctrl+C to exit)");
    println!("try: plug/unplug a device, change the default output in Windows sound settings,");
    println!("     or move an application's slider in the Windows volume mixer");
    println!();
    println!("commands (type at the prompt below, then Enter):");
    println!("  list                                             list known sessions");
    println!("  vol <instance-prefix> <0.0-1.0> mute|unmute       send ApplySessionVolume");
    println!("  endpoints                                         list known render endpoints");
    println!(
        "  switch <index-or-id-prefix>                       send SetDefaultEndpoint (all roles)"
    );
    println!("  help                                              show this again");
    println!();

    let sessions: Arc<Mutex<Vec<SessionSnapshot>>> = Arc::new(Mutex::new(Vec::new()));
    let endpoints: Arc<[EndpointView]> = startup_endpoints_snapshot(core.startup());

    let stdin_sessions = Arc::clone(&sessions);
    let stdin_endpoints = Arc::clone(&endpoints);
    let stdin_cmd_tx = cmd_tx.clone();
    thread::spawn(move || read_commands(stdin_cmd_tx, stdin_sessions, stdin_endpoints));

    for event in ev_rx.iter() {
        println!("{}", describe_event(&event));
        update_sessions(&sessions, &event);
    }

    // Reached only if the core thread dropped its event sender.
    core.join();
    ExitCode::SUCCESS
}

/// `--run`: start the full backend and keep it alive until `quit`.
///
/// This does not yet drive an overlay/tray UI — `resonance-ui` is separate,
/// unfinished work. What this mode proves is that the backend itself works
/// end to end: the audio core reports events, the reducer restores/records
/// profile entries and republishes a `Snapshot` after every step, and the
/// persistence thread writes `%APPDATA%\Resonance\profiles.json`.
fn run_mode() -> ExitCode {
    let handles = match backend::spawn_backend() {
        Ok(handles) => handles,
        Err(err) => {
            eprintln!("error: backend failed to start: {err}");
            return ExitCode::FAILURE;
        }
    };

    panic_hook::set_emergency_flush(handles.emergency_flush());

    print_startup(&handles.startup);

    println!();
    println!(
        "backend running: audio core + state manager + persistence (Ctrl+C or 'quit' to stop)"
    );
    println!("no overlay/tray UI yet -- this mode only makes the backend observable");
    println!("try: plug/unplug a device, change the default output in Windows sound settings,");
    println!("     or move an application's slider in the Windows volume mixer");
    println!();
    println!("commands (type at the prompt below, then Enter):");
    println!("  quit    flush any pending profile write, stop the backend and exit");
    println!("  help    show this again");
    println!();

    let snapshot_printer = spawn_snapshot_printer(handles.snapshot_rx.clone());

    read_run_commands();

    handles.shutdown();
    // The printer thread's loop ends on its own once the reducer thread (the
    // only sender for `snapshot_tx`) has returned and dropped its sender.
    let _ = snapshot_printer.join();

    ExitCode::SUCCESS
}

/// `--overlay`: start the full backend and hand it to the overlay/tray UI.
///
/// `resonance_ui::run` owns the event loop from here on and blocks until the
/// user quits (from the tray menu or the overlay itself); this function's job
/// is only to start the backend first and shut it down afterwards.
fn overlay_mode() -> ExitCode {
    let handles = match backend::spawn_backend() {
        Ok(handles) => handles,
        Err(err) => {
            eprintln!("error: backend failed to start: {err}");
            fatal::report(format_args!("backend failed to start: {err}"));
            return ExitCode::FAILURE;
        }
    };

    panic_hook::set_emergency_flush(handles.emergency_flush());

    // Reconcile the registry with the stored setting once per launch. Windows
    // gives the user ways to remove the entry that this application never sees
    // (Task Manager's Startup tab, or another tool editing the key), which
    // would otherwise leave the overlay's toggle showing "on" forever while
    // nothing actually started with Windows. Re-asserting it here is also what
    // makes a failed `SetAutostart` write self-heal on the next launch. It is
    // only ever a convenience, so a failure is logged and nothing more.
    if let Err(err) = autostart::apply(handles.initial_autostart) {
        warn!(
            error = %err,
            enabled = handles.initial_autostart,
            "could not reconcile the autostart entry at startup"
        );
    }

    let result = resonance_ui::run(
        handles.ui_cmd_tx.clone(),
        handles.snapshot_rx.clone(),
        resonance_ui::InitialSettings {
            hotkey: handles.initial_hotkey,
            cycle_hotkey: handles.initial_cycle_hotkey,
            device_hotkeys: handles.initial_device_hotkeys.clone(),
            autostart: handles.initial_autostart,
            widget_visible: handles.initial_widget_visible,
            widget_position: handles.initial_widget_position,
            theme_mode: handles.initial_theme_mode,
            theme_id: handles.initial_theme_id,
            accent_override: handles.initial_accent_override,
            language: handles.initial_language,
            check_for_updates: handles.initial_check_for_updates,
            last_update_check: handles.initial_last_update_check,
            known_update: handles.initial_known_update.clone(),
            protected_files: handles.store_files.clone(),
        },
    );
    handles.shutdown();

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: overlay UI failed: {err}");
            fatal::report(format_args!("overlay UI failed: {err}"));
            ExitCode::FAILURE
        }
    }
}

/// Prints every published `Snapshot`'s revision and headline counts.
///
/// This deliberately prints *every* value it receives rather than draining to
/// the latest one: it exists to observe the backend during manual
/// verification, not to demonstrate the "take only the latest" consumption
/// policy a real UI would use (documented on `BackendHandles::snapshot_rx`).
fn spawn_snapshot_printer(snapshot_rx: Receiver<Snapshot>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        for snapshot in snapshot_rx.iter() {
            println!(
                "snapshot                revision={} endpoints={} live_sessions={} default={}",
                snapshot.revision,
                snapshot.endpoints.len(),
                snapshot.live_sessions.len(),
                snapshot.default_endpoint.as_deref().unwrap_or("<none>")
            );
        }
    })
}

/// Blocks reading console commands for `--run` until `quit` (or EOF/Ctrl+C,
/// which closes stdin and ends the loop the same way `--dump-events` does).
fn read_run_commands() {
    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => break,
        };
        match line.trim() {
            "quit" => break,
            "help" => {
                println!("commands:");
                println!("  quit    flush any pending profile write, stop the backend and exit");
                println!("  help    show this message");
            }
            "" => continue,
            _ => println!("unknown command, type 'help' for the command list"),
        }
    }
}

fn update_sessions(sessions: &Arc<Mutex<Vec<SessionSnapshot>>>, event: &AudioEvent) {
    let mut sessions = sessions.lock().unwrap();
    match event {
        AudioEvent::SessionCreated { session, .. } => {
            sessions.retain(|s| s.instance != session.instance);
            sessions.push(SessionSnapshot {
                instance: session.instance.clone(),
                process: session.process.clone(),
                volume: session.volume,
                muted: session.muted,
            });
        }
        AudioEvent::SessionVolumeChanged {
            instance,
            volume,
            muted,
            ..
        }
        | AudioEvent::SessionVolumeRead {
            instance,
            volume,
            muted,
        } => {
            if let Some(snapshot) = sessions.iter_mut().find(|s| &s.instance == instance) {
                snapshot.volume = *volume;
                snapshot.muted = *muted;
            }
        }
        AudioEvent::SessionDisconnected { instance, .. } => {
            sessions.retain(|s| &s.instance != instance);
        }
        _ => {}
    }
}

fn startup_endpoints_snapshot(startup: &CoreStartup) -> Arc<[EndpointView]> {
    startup.endpoints.clone().into()
}

fn read_commands(
    cmd_tx: Sender<CoreCommand>,
    sessions: Arc<Mutex<Vec<SessionSnapshot>>>,
    endpoints: Arc<[EndpointView]>,
) {
    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => break,
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let mut parts = line.split_whitespace();
        match parts.next() {
            Some("help") => print_command_help(),
            Some("list") => print_session_list(&sessions),
            Some("endpoints") => print_endpoint_list(&endpoints),
            Some("quit") => {
                let _ = cmd_tx.send(CoreCommand::Shutdown);
                break;
            }
            Some("vol") => {
                let rest: Vec<&str> = parts.collect();
                handle_vol_command(&cmd_tx, &sessions, &rest);
            }
            Some("switch") => {
                let rest: Vec<&str> = parts.collect();
                handle_switch_command(&cmd_tx, &endpoints, &rest);
            }
            _ => println!("unknown command, type 'help' for the command list"),
        }
    }
}

fn handle_vol_command(
    cmd_tx: &Sender<CoreCommand>,
    sessions: &Arc<Mutex<Vec<SessionSnapshot>>>,
    args: &[&str],
) {
    let [prefix, volume, mute_state] = args else {
        println!("usage: vol <instance-prefix> <0.0-1.0> mute|unmute");
        return;
    };

    let volume: f32 = match volume.parse() {
        Ok(volume) if (0.0..=1.0).contains(&volume) => volume,
        _ => {
            println!("error: volume must be a number between 0.0 and 1.0");
            return;
        }
    };

    let muted = match *mute_state {
        "mute" => true,
        "unmute" => false,
        _ => {
            println!("error: last argument must be 'mute' or 'unmute'");
            return;
        }
    };

    let instance = match resolve_instance(sessions, prefix) {
        Ok(instance) => instance,
        Err(message) => {
            println!("{message}");
            return;
        }
    };

    let _ = cmd_tx.send(CoreCommand::ApplySessionVolume {
        instance,
        volume,
        muted,
    });
    println!("sent ApplySessionVolume instance={prefix} volume={volume:.3} muted={muted}");
}

fn resolve_instance(
    sessions: &Arc<Mutex<Vec<SessionSnapshot>>>,
    prefix: &str,
) -> Result<SessionInstanceId, String> {
    let sessions = sessions.lock().unwrap();

    if let Some(exact) = sessions.iter().find(|s| s.instance.as_ref() == prefix) {
        return Ok(exact.instance.clone());
    }

    let matches: Vec<&SessionSnapshot> = sessions
        .iter()
        .filter(|s| s.instance.starts_with(prefix))
        .collect();

    match matches.as_slice() {
        [] => Err("error: unknown instance, try 'list'".to_string()),
        [only] => Ok(only.instance.clone()),
        _ => Err("error: ambiguous instance prefix, be more specific".to_string()),
    }
}

fn handle_switch_command(cmd_tx: &Sender<CoreCommand>, endpoints: &[EndpointView], args: &[&str]) {
    let [target] = args else {
        println!("usage: switch <index-or-id-prefix>");
        return;
    };

    let endpoint = match resolve_endpoint(endpoints, target) {
        Ok(endpoint) => endpoint,
        Err(message) => {
            println!("{message}");
            return;
        }
    };

    let _ = cmd_tx.send(CoreCommand::SetDefaultEndpoint {
        id: endpoint.id.clone(),
        roles: RoleSet::all(),
    });
    println!(
        "sent SetDefaultEndpoint id={} ({})",
        endpoint.id, endpoint.friendly_name
    );
}

fn resolve_endpoint<'a>(
    endpoints: &'a [EndpointView],
    target: &str,
) -> Result<&'a EndpointView, String> {
    if let Ok(index) = target.parse::<usize>() {
        if let Some(endpoint) = endpoints.get(index) {
            return Ok(endpoint);
        }
    }

    if let Some(exact) = endpoints.iter().find(|e| e.id.as_ref() == target) {
        return Ok(exact);
    }

    let matches: Vec<&EndpointView> = endpoints
        .iter()
        .filter(|e| e.id.starts_with(target))
        .collect();

    match matches.as_slice() {
        [] => Err("error: unknown endpoint index or id prefix, try 'endpoints'".to_string()),
        [only] => Ok(only),
        _ => Err("error: ambiguous endpoint id prefix, be more specific".to_string()),
    }
}

fn print_command_help() {
    println!("commands:");
    println!("  list                                             list known sessions");
    println!("  vol <instance-prefix> <0.0-1.0> mute|unmute       send ApplySessionVolume");
    println!("  endpoints                                         list known render endpoints");
    println!(
        "  switch <index-or-id-prefix>                       send SetDefaultEndpoint (all roles)"
    );
    println!(
        "  quit                                              send Shutdown and stop reading input"
    );
    println!("  help                                              show this message");
}

fn print_endpoint_list(endpoints: &[EndpointView]) {
    if endpoints.is_empty() {
        println!("no known endpoints");
        return;
    }
    println!("known render endpoints ({}):", endpoints.len());
    for (index, endpoint) in endpoints.iter().enumerate() {
        println!(
            "  [{index}] {} id={} state={:?}",
            endpoint.friendly_name, endpoint.id, endpoint.state
        );
    }
}

fn print_session_list(sessions: &Arc<Mutex<Vec<SessionSnapshot>>>) {
    let sessions = sessions.lock().unwrap();
    if sessions.is_empty() {
        println!("no known sessions yet");
        return;
    }
    println!("known sessions ({}):", sessions.len());
    for session in sessions.iter() {
        println!(
            "  instance={} process={} volume={:.3} muted={}",
            session.instance, session.process, session.volume, session.muted
        );
    }
}

fn print_startup(startup: &CoreStartup) {
    print!("{}", startup_report(startup));
}

/// What the diagnostic modes print about the bootstrap. Only playback
/// devices carry the index `switch` takes; recording devices are listed
/// with a dash, so an index printed beside a microphone can never switch
/// the speakers.
fn startup_report(startup: &CoreStartup) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "active render endpoints ({}), by the index `switch` takes:",
        startup.endpoints.len()
    );
    for (index, endpoint) in startup.endpoints.iter().enumerate() {
        let _ = writeln!(out, "  [{index}] {}", endpoint.friendly_name);
        let _ = writeln!(out, "       id    = {}", endpoint.id);
        let _ = writeln!(out, "       state = {:?}", endpoint.state);
    }
    let _ = writeln!(
        out,
        "default render endpoint (console role): {}",
        startup.default_render.as_deref().unwrap_or("<none>")
    );
    let _ = writeln!(
        out,
        "active capture endpoints ({}), not switchable from here:",
        startup.capture_endpoints.len()
    );
    for endpoint in &startup.capture_endpoints {
        let _ = writeln!(out, "  -   {}", endpoint.friendly_name);
        let _ = writeln!(out, "       id    = {}", endpoint.id);
        let _ = writeln!(out, "       state = {:?}", endpoint.state);
    }
    let _ = writeln!(
        out,
        "default capture endpoint (console role): {}",
        startup
            .capture_defaults
            .console
            .as_deref()
            .unwrap_or("<none>")
    );
    let _ = writeln!(
        out,
        "default endpoint switching available: {}",
        startup.switching_available
    );
    let _ = writeln!(
        out,
        "per-app output routing available: {}",
        startup.routing_available
    );
    out
}

fn describe_event(event: &AudioEvent) -> String {
    match event {
        AudioEvent::DefaultEndpointChanged { flow, role, id } => {
            let id = id.as_deref().unwrap_or("<none>");
            format!("DefaultEndpointChanged flow={flow:?} role={role:?} id={id}")
        }
        AudioEvent::EndpointStateChanged { id, state, flow } => {
            format!("EndpointStateChanged   state={state:?} flow={flow:?} id={id}")
        }
        AudioEvent::EndpointAdded {
            id,
            friendly_name,
            flow,
            state,
        } => {
            format!(
                "EndpointAdded          id={id} name={friendly_name} flow={flow:?} state={state:?}"
            )
        }
        AudioEvent::EndpointRemoved(id) => format!("EndpointRemoved        id={id}"),
        AudioEvent::SessionCreated { endpoint, session } => format!(
            "SessionCreated         endpoint={endpoint} process={} instance={}",
            session.process, session.instance
        ),
        AudioEvent::SessionVolumeChanged {
            instance,
            volume,
            muted,
            own_change,
        } => format!(
            "SessionVolumeChanged   instance={instance} volume={volume:.3} muted={muted} own_change={own_change}"
        ),
        AudioEvent::SessionVolumeRead {
            instance,
            volume,
            muted,
        } => format!("SessionVolumeRead      instance={instance} volume={volume:.3} muted={muted}"),
        AudioEvent::ProcessRouteResult {
            pid,
            process,
            endpoint,
            request,
            applied,
        } => {
            let endpoint = endpoint.as_deref().unwrap_or("<default>");
            format!("ProcessRouteResult     pid={pid} process={process} endpoint={endpoint} request={request} applied={applied}")
        }
        AudioEvent::SessionStateChanged { instance, state } => {
            format!("SessionStateChanged    instance={instance} state={state:?}")
        }
        AudioEvent::SessionDisconnected { instance, reason } => {
            format!("SessionDisconnected    instance={instance} reason={reason:?}")
        }
        AudioEvent::CoreError(err) => format!("CoreError              {}", describe_error(err)),
    }
}

fn describe_error(err: &CoreError) -> String {
    match err {
        CoreError::ComInitFailed(message) => format!("COM init failed: {message}"),
        CoreError::DeviceEnumerationFailed(message) => {
            format!("device enumeration failed: {message}")
        }
        CoreError::Other(message) => message.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use resonance_core::messages::{DataFlow, EndpointState, RoleDefaults};

    fn view(id: &str, name: &str, flow: DataFlow) -> EndpointView {
        EndpointView {
            id: Arc::from(id),
            friendly_name: Arc::from(name),
            state: EndpointState::Active,
            flow: Some(flow),
        }
    }

    fn parse(args: &[&str]) -> Invocation {
        parse_args(args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn each_mode_flag_starts_its_mode() {
        assert_eq!(parse(&["--overlay"]), Invocation::Start(Mode::Overlay));
        assert_eq!(parse(&["--run"]), Invocation::Start(Mode::Run));
        assert_eq!(
            parse(&["--dump-events"]),
            Invocation::Start(Mode::DumpEvents)
        );
    }

    #[test]
    fn no_arguments_starts_the_overlay_like_the_overlay_flag() {
        // A double-click, the WinGet alias or a Start menu shortcut passes
        // no arguments; autostart passes `--overlay`. Both start the app.
        let no_arguments = parse(&[]);
        assert_eq!(no_arguments, Invocation::Start(Mode::Overlay));
        assert_eq!(no_arguments, parse(&["--overlay"]));
        assert!(!no_arguments.attaches_console());
        assert!(!no_arguments.needs_input());
    }

    #[test]
    fn help_is_recognised_in_both_spellings_and_wins_over_a_mode() {
        assert_eq!(parse(&["-h"]), Invocation::Help);
        assert_eq!(parse(&["--help"]), Invocation::Help);
        assert_eq!(parse(&["--overlay", "--help"]), Invocation::Help);
        assert_eq!(parse(&["--help", "--bogus"]), Invocation::Help);
    }

    #[test]
    fn an_unknown_argument_is_reported_by_name() {
        assert_eq!(
            parse(&["--bogus"]),
            Invocation::UnknownArgument("--bogus".to_string())
        );
        assert_eq!(
            parse(&["--overlay", "overlay"]),
            Invocation::UnknownArgument("overlay".to_string())
        );
        assert_eq!(
            parse(&["--bogus", "--help"]),
            Invocation::UnknownArgument("--bogus".to_string())
        );
    }

    #[test]
    fn the_last_mode_given_is_started() {
        assert_eq!(
            parse(&["--run", "--overlay"]),
            Invocation::Start(Mode::Overlay)
        );
        assert_eq!(
            parse(&["--overlay", "--dump-events"]),
            Invocation::Start(Mode::DumpEvents)
        );
    }

    #[test]
    fn only_the_overlay_reports_fatal_errors_in_a_message_box() {
        assert!(Mode::Overlay.reports_fatal_errors_in_a_message_box());
        assert!(!Mode::Run.reports_fatal_errors_in_a_message_box());
        assert!(!Mode::DumpEvents.reports_fatal_errors_in_a_message_box());
    }

    #[test]
    fn only_run_reads_its_commands_from_standard_input() {
        assert!(Invocation::Start(Mode::Run).needs_input());
        assert!(!Invocation::Start(Mode::DumpEvents).needs_input());
        assert!(!Invocation::Start(Mode::Overlay).needs_input());
        assert!(!Invocation::Help.needs_input());
    }

    #[test]
    fn the_console_verdict_follows_the_streams_available() {
        let streams = |output, input| console::Streams { output, input };

        // The overlay, started with no arguments or with `--overlay`, never
        // needs a console: it goes ahead with no streams at all.
        for overlay in [parse(&[]), parse(&["--overlay"])] {
            assert_eq!(
                console_verdict(&overlay, streams(false, false)),
                Verdict::Proceed
            );
            assert_eq!(
                console_verdict(&overlay, streams(true, false)),
                Verdict::Proceed
            );
        }
        let run = Invocation::Start(Mode::Run);
        let dump = Invocation::Start(Mode::DumpEvents);

        assert_eq!(console_verdict(&run, streams(true, true)), Verdict::Proceed);
        assert_eq!(
            console_verdict(&run, streams(true, false)),
            Verdict::NoInput
        );
        assert_eq!(
            console_verdict(&run, streams(false, true)),
            Verdict::ExitQuietly
        );
        assert_eq!(
            console_verdict(&run, streams(false, false)),
            Verdict::ExitQuietly
        );

        // `--dump-events` runs without commands: a missing input only ends
        // its command reader.
        assert_eq!(
            console_verdict(&dump, streams(true, false)),
            Verdict::Proceed
        );
        assert_eq!(
            console_verdict(&dump, streams(false, false)),
            Verdict::ExitQuietly
        );

        assert_eq!(
            console_verdict(&Invocation::Help, streams(true, false)),
            Verdict::Proceed
        );
        assert_eq!(
            console_verdict(&Invocation::Help, streams(false, false)),
            Verdict::ExitQuietly
        );
    }

    #[test]
    fn every_invocation_but_the_overlay_attaches_to_the_parent_console() {
        assert!(!Invocation::Start(Mode::Overlay).attaches_console());
        assert!(Invocation::Start(Mode::Run).attaches_console());
        assert!(Invocation::Start(Mode::DumpEvents).attaches_console());
        assert!(Invocation::Help.attaches_console());
        assert!(Invocation::UnknownArgument("--bogus".to_string()).attaches_console());
    }

    /// The attribute that makes the binary a GUI-subsystem program, so that
    /// starting it from Explorer or the autostart entry opens no console.
    const SUBSYSTEM_ATTRIBUTE: &str = r#"#![cfg_attr(not(test), windows_subsystem = "windows")]"#;

    /// Whether `source` declares the subsystem among its leading inner
    /// attributes, read the same whether its lines end in LF or CRLF (a
    /// checkout with `core.autocrlf` gives the latter).
    fn declares_windows_subsystem(source: &str) -> bool {
        source
            .split('\n')
            .map(|line| line.trim_end_matches('\r'))
            .take_while(|line| !line.starts_with("mod ") && !line.starts_with("use "))
            .any(|line| line == SUBSYSTEM_ATTRIBUTE)
    }

    #[test]
    fn the_binary_declares_the_windows_subsystem() {
        assert!(declares_windows_subsystem(include_str!("main.rs")));
    }

    #[test]
    fn the_subsystem_check_reads_lf_and_crlf_sources_alike() {
        let lf = format!("//! Docs.\n\n{SUBSYSTEM_ATTRIBUTE}\n\nmod backend;\n");
        let crlf = lf.replace('\n', "\r\n");
        assert!(declares_windows_subsystem(&lf));
        assert!(declares_windows_subsystem(&crlf));

        let commented = lf.replace(SUBSYSTEM_ATTRIBUTE, &format!("// {SUBSYSTEM_ATTRIBUTE}"));
        assert!(!declares_windows_subsystem(&commented));
        let after_items = format!("mod backend;\n{SUBSYSTEM_ATTRIBUTE}\n");
        assert!(!declares_windows_subsystem(&after_items));
        assert!(!declares_windows_subsystem("mod backend;\r\n"));
    }

    #[test]
    fn only_the_backend_modes_are_single_instance() {
        assert!(Mode::Run.starts_backend());
        assert!(Mode::Overlay.starts_backend());
        assert!(!Mode::DumpEvents.starts_backend());
    }

    /// The indices printed are the ones `switch` takes, which are the
    /// playback devices' alone: no microphone is printed with one.
    #[test]
    fn only_playback_devices_are_printed_with_a_switch_index() {
        let startup = CoreStartup {
            endpoints: vec![
                view("a", "Speakers", DataFlow::Render),
                view("b", "Headphones", DataFlow::Render),
            ],
            capture_endpoints: vec![view("m", "Microphone", DataFlow::Capture)],
            default_render: Some(Arc::from("a")),
            role_defaults: RoleDefaults::default(),
            capture_defaults: RoleDefaults::default(),
            switching_available: true,
            routing_available: false,
        };
        let report = startup_report(&startup);
        assert!(report.contains("  [0] Speakers"));
        assert!(report.contains("  [1] Headphones"));
        assert!(report.contains("  -   Microphone"));
        assert!(!report.contains("] Microphone"), "{report}");
        let indexed = report
            .lines()
            .filter(|line| line.starts_with("  ["))
            .count();
        assert_eq!(indexed, startup_endpoints_snapshot(&startup).len());
    }
}
