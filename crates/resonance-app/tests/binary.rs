//! Checks on the built `resonance-app` executable itself.
//!
//! Cargo builds the binary as it ships (not as a test harness) before these
//! run, so the subsystem read here is the one Explorer and the autostart
//! entry see. Only the help and argument-error paths are started: they print
//! and exit before any window, audio or backend work could begin. The call
//! with no arguments is never made, because it starts the overlay.

use std::process::Command;

const EXE: &str = env!("CARGO_BIN_EXE_resonance-app");

/// `IMAGE_SUBSYSTEM_WINDOWS_GUI`.
const SUBSYSTEM_WINDOWS_GUI: u16 = 2;

/// Reads the `Subsystem` field of a PE image's optional header. It sits at
/// the same offset in PE32 and PE32+ images.
fn pe_subsystem(image: &[u8]) -> u16 {
    let read_u16 = |at: usize| u16::from_le_bytes([image[at], image[at + 1]]);
    assert_eq!(&image[..2], b"MZ", "not a PE image");
    let pe = u32::from_le_bytes(image[0x3c..0x40].try_into().unwrap()) as usize;
    assert_eq!(&image[pe..pe + 4], b"PE\0\0", "no PE signature");
    // Signature (4 bytes) and COFF file header (20 bytes), then the optional
    // header, whose `Subsystem` field is at offset 68.
    read_u16(pe + 4 + 20 + 68)
}

#[test]
fn the_executable_is_a_gui_subsystem_program() {
    let image = std::fs::read(EXE).expect("read the built executable");
    assert_eq!(
        pe_subsystem(&image),
        SUBSYSTEM_WINDOWS_GUI,
        "a console-subsystem build opens a console window when started from \
         Explorer or the autostart entry, and closing it kills the app"
    );
}

#[test]
fn help_reaches_a_redirected_stdout() {
    let output = Command::new(EXE)
        .arg("--help")
        .output()
        .expect("run --help");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("USAGE:"), "{stdout}");
    assert!(stdout.contains("--overlay"), "{stdout}");
}

#[test]
fn an_unknown_argument_reaches_a_redirected_stderr() {
    let output = Command::new(EXE)
        .arg("--bogus")
        .output()
        .expect("run --bogus");
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown argument `--bogus`"), "{stderr}");
    assert!(stderr.contains("USAGE:"), "{stderr}");
}

#[test]
fn help_after_a_mode_prints_the_usage_and_starts_nothing() {
    // No arguments now start the overlay, so that call is never made here:
    // tests start no UI. `--help` after a mode wins over it instead.
    let output = Command::new(EXE)
        .args(["--overlay", "--help"])
        .output()
        .expect("run --overlay --help");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("With no arguments, Resonance starts the tray app"),
        "{stdout}"
    );
}
