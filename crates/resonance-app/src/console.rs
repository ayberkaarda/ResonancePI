//! Console output for the developer modes of a GUI-subsystem binary.
//!
//! `resonance-app.exe` is built for the Windows GUI subsystem (see the
//! `windows_subsystem` attribute in `main.rs`), so Windows never creates a
//! console for it: started from Explorer or by the autostart entry
//! (`--overlay`), it shows no console window, and there is no console window
//! whose closing would end the process.
//!
//! The developer modes (`--help`, `--dump-events`, `--run`, and the usage
//! text after an argument error) still write to a console. Before printing,
//! they call [`attach_to_parent`], which attaches the process to the console
//! of whatever started it (cmd, PowerShell, Windows Terminal).
//!
//! # How std's stdio behaves after a late `AttachConsole`
//!
//! Rust's `std` does not cache the standard handles on Windows: every write
//! to `io::stdout()`/`io::stderr()` and every read from `io::stdin()` asks
//! `GetStdHandle` again, and a write to a missing (null) handle is silently
//! treated as written. So `println!`, `eprintln!` and the `tracing` output
//! (pointed at `io::stderr()` in `main`) reach the console as soon as the
//! process's standard handles point at it, with no re-initialisation of
//! `std`.
//!
//! What `AttachConsole` does with the standard handles is not something to
//! rely on, though. A GUI process started from a plain prompt has none, and
//! whether attaching fills them in has varied. Worse, a redirect made by cmd
//! (`> out.txt`) reaches a GUI child as inherited handle values rather than
//! through `STARTF_USESTDHANDLES`, and attaching then replaces those with
//! console handles, so the output lands on the screen instead of in the
//! file. [`attach_to_parent`] therefore reads the standard handles before
//! attaching and puts back every one that was already set (a redirect, a
//! pipe, the pipes a test harness passes); only a handle that is still
//! missing is pointed at `CONOUT$`/`CONIN$`, which it opens itself.
//!
//! # No parent console
//!
//! Started without a console and without redirected output (for example by
//! double-clicking the executable, which gives it no arguments), there is
//! nowhere for the text to go. The process then exits quietly with a
//! failure code instead of showing a message box: the executable is not
//! meant to be started that way (the release is started with `--overlay`,
//! which the autostart entry and any shortcut use), and a message box would
//! be one more window, string table entry and focus-taking code path to
//! maintain for a case that only a developer reaches.
//!
//! A parent without a console may still redirect the output and leave the
//! input missing (a scheduler, an IDE runner, a script host). `--run` reads
//! its commands from standard input and would see the end of input at once,
//! shutting the backend down right after starting it; it reports that it
//! needs a console and exits instead. It does not call `AllocConsole`: that
//! would open a console window of its own, which is what this binary is
//! built to avoid. `--dump-events` keeps streaming events without input.
//!
//! # Terminal behaviour
//!
//! cmd and PowerShell do not wait for a GUI-subsystem program to exit, so the
//! prompt comes back at once and the program's output is printed after it.
//! For the interactive modes, start it with `start /wait resonance-app --run`
//! (cmd) or `Start-Process -NoNewWindow -Wait resonance-app -ArgumentList
//! --run` (PowerShell) so the shell waits and does not read the same input.
//! To capture the output, cmd's `> out.txt` works as usual; Windows
//! PowerShell 5.1 waits only when the output is piped into a command
//! (`| Out-File out.txt`), and its own `>` can close the pipe before the
//! program writes.

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Console::{
    AttachConsole, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE, STD_HANDLE,
    STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};

/// Attaches to the console of the parent process, if it has one, and points
/// any missing standard handle at it.
///
/// Returns which standard streams are usable now: each is either the
/// parent's console or a redirect the process was started with. Output
/// missing means anything printed would be lost; input missing means a read
/// sees end of input at once.
pub(crate) fn attach_to_parent() -> Streams {
    let streams = [
        (STD_INPUT_HANDLE, w!("CONIN$")),
        (STD_OUTPUT_HANDLE, w!("CONOUT$")),
        (STD_ERROR_HANDLE, w!("CONOUT$")),
    ];
    let given = streams.map(|(which, _)| current(which));

    // SAFETY: no pointers are passed. It fails harmlessly when the parent
    // has no console or this process already has one.
    let attached = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.is_ok();
    if attached {
        for ((which, device), given) in streams.into_iter().zip(given) {
            match given {
                // SAFETY: `handle` was this process's own standard handle a
                // moment ago and nothing has closed it.
                Some(handle) => {
                    let _ = unsafe { SetStdHandle(which, handle) };
                }
                None => fill_if_missing(which, device),
            }
        }
    }
    Streams {
        output: current(STD_OUTPUT_HANDLE).is_some(),
        input: current(STD_INPUT_HANDLE).is_some(),
    }
}

/// Which standard streams a process has after [`attach_to_parent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Streams {
    /// Standard output has somewhere to go.
    pub(crate) output: bool,
    /// Standard input has something to read from.
    pub(crate) input: bool,
}

/// The standard handle, if it refers to something (`GetStdHandle` reports
/// both a null and an invalid handle as an error).
fn current(which: STD_HANDLE) -> Option<HANDLE> {
    // SAFETY: no pointers are passed.
    unsafe { GetStdHandle(which) }.ok()
}

/// Opens the console device `name` and installs it as the standard handle
/// `which`, unless that handle is already set.
///
/// The opened handle is deliberately never closed: it is the process's
/// standard handle from here on, until the process exits.
fn fill_if_missing(which: STD_HANDLE, name: PCWSTR) {
    if current(which).is_some() {
        return;
    }
    // SAFETY: `name` is a static, NUL-terminated wide string from `w!`; no
    // security attributes or template handle are passed.
    let opened = unsafe {
        CreateFileW(
            name,
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    };
    if let Ok(handle) = opened {
        // SAFETY: `handle` is a valid handle just opened above. A failure
        // leaves the handle missing, which std treats as a silent sink.
        let _ = unsafe { SetStdHandle(which, handle) };
    }
}
