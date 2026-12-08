//! The one place the overlay reports a fatal error to the user.
//!
//! `--overlay` runs with no console (see the `console` module), so an error
//! printed to stderr or logged is seen by nobody unless the process was
//! started with a redirect. A backend that fails to start, a UI that fails,
//! or a panic would otherwise end the application without a trace. Each of
//! those shows one plain message box instead. The text is English only: it
//! is reached before (or instead of) the UI and its language setting, and it
//! carries a raw error message that is English anyway.
//!
//! Nothing is written to disk for it: the README states what the
//! application stores, and a log file is not on that list.

use std::fmt::Display;

/// The message box text for `error`.
pub(crate) fn message(error: impl Display) -> String {
    format!("Resonance could not start: {error}")
}

/// Shows [`message`] for `error` in a message box with an error icon and
/// waits until it is dismissed. Never shows anything in a test build.
pub(crate) fn report(error: impl Display) {
    let text = message(error);
    #[cfg(not(test))]
    show(text);
    #[cfg(test)]
    drop(text);
}

/// Shows the box from a thread of its own. The box runs a modal message
/// loop on the thread that shows it; on the UI thread (or one that is
/// panicking) that loop could dispatch messages back into the very code that
/// failed. A fresh thread owns no windows, so nothing is re-entered.
#[cfg(not(test))]
fn show(text: String) {
    use windows::core::{w, PCWSTR};
    use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

    let shown = std::thread::Builder::new()
        .name("fatal-error-box".to_owned())
        .spawn(move || {
            let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            // SAFETY: `wide` is NUL-terminated and outlives the call; the
            // caption is a static wide string from `w!`; no owner window.
            unsafe {
                MessageBoxW(
                    None,
                    PCWSTR(wide.as_ptr()),
                    w!("Resonance"),
                    MB_OK | MB_ICONERROR,
                )
            };
        });
    if let Ok(handle) = shown {
        let _ = handle.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_message_names_the_error() {
        assert_eq!(
            message("backend failed to start: no audio device"),
            "Resonance could not start: backend failed to start: no audio device"
        );
    }

    #[test]
    fn reporting_in_a_test_build_shows_nothing_and_returns() {
        report("a test error");
    }
}
