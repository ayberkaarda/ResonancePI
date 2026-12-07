//! Signalling and stopping the interface's message-pump threads.
//!
//! The hotkey, toast and widget threads each sleep in `GetMessageW` and are
//! told what to do with `PostThreadMessageW`. A post can fail — the target's
//! queue is full, or the thread has no queue — and a failed post must never
//! be mistaken for a delivered one: a thread that was never told to quit will
//! not quit, and joining it would hang whoever is shutting down.

use std::thread::JoinHandle;
use std::time::Duration;

use crossbeam_channel::Receiver;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

/// How many times a post is tried before it counts as failed. A full queue
/// usually drains within milliseconds.
const POST_ATTEMPTS: u32 = 3;
const POST_RETRY_DELAY: Duration = Duration::from_millis(10);

/// How long stopping a thread waits for it to finish before leaving it
/// behind.
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Posts a parameterless `message` to `thread_id`, retrying briefly. Returns
/// whether it was delivered to the queue.
pub(crate) fn post(thread_id: u32, message: u32) -> bool {
    for attempt in 0..POST_ATTEMPTS {
        // SAFETY: Posting a parameterless message to a thread's queue; no
        // pointer crosses the call. Callers own the thread the id names and
        // keep it alive while they post to it, so the id is not recycled.
        let posted = unsafe { PostThreadMessageW(thread_id, message, WPARAM(0), LPARAM(0)) };
        if posted.is_ok() {
            return true;
        }
        if attempt + 1 < POST_ATTEMPTS {
            std::thread::sleep(POST_RETRY_DELAY);
        }
    }
    false
}

/// A running message-pump thread. Dropping it asks the thread to quit and
/// waits a bounded time for it; a thread that could not be told, or that
/// does not finish in time, is left to run out on its own and logged, never
/// joined blind.
pub(crate) struct PumpThread {
    thread_id: u32,
    handle: Option<JoinHandle<()>>,
    /// Disconnects when the thread's closure ends: the thread holds the
    /// sending half and nothing is ever sent on it.
    exited: Receiver<()>,
    name: &'static str,
}

impl PumpThread {
    /// `exited` must be the receiving half of a channel whose sender the
    /// thread holds for its whole life.
    pub(crate) fn new(
        thread_id: u32,
        handle: JoinHandle<()>,
        exited: Receiver<()>,
        name: &'static str,
    ) -> Self {
        Self {
            thread_id,
            handle: Some(handle),
            exited,
            name,
        }
    }

    /// Posts `message` to the thread. Returns whether it was delivered.
    pub(crate) fn post(&self, message: u32) -> bool {
        let posted = post(self.thread_id, message);
        if !posted {
            tracing::warn!(thread = self.name, message, "could not signal a thread");
        }
        posted
    }
}

impl Drop for PumpThread {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        if !post(self.thread_id, WM_QUIT) {
            tracing::warn!(
                thread = self.name,
                "could not tell a thread to stop; leaving it behind"
            );
            return;
        }
        match self.exited.recv_timeout(STOP_TIMEOUT) {
            Ok(()) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                tracing::warn!(
                    thread = self.name,
                    "a thread did not stop in time; leaving it behind"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{GetMessageW, PeekMessageW, MSG, PM_NOREMOVE};

    #[test]
    fn a_post_to_no_thread_is_reported_as_failed() {
        assert!(!post(0, WM_QUIT));
    }

    /// A thread with no message queue cannot be told to quit; stopping it
    /// must give up rather than join a thread that will never end.
    #[test]
    fn a_thread_that_cannot_be_told_to_stop_is_not_joined() {
        let (exit_tx, exit_rx) = crossbeam_channel::bounded::<()>(0);
        let (id_tx, id_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(0);
        let handle = std::thread::spawn(move || {
            let _exit = exit_tx;
            // SAFETY: Reads the calling thread's own id.
            let _ = id_tx.send(unsafe { GetCurrentThreadId() });
            // Never touches a message function, so it never gets a queue.
            let _ = release_rx.recv();
        });
        let thread_id = id_rx.recv().expect("thread id");

        let started = Instant::now();
        drop(PumpThread::new(thread_id, handle, exit_rx, "test"));
        assert!(
            started.elapsed() < STOP_TIMEOUT,
            "gave up at once instead of joining"
        );
        drop(release_tx);
    }

    #[test]
    fn a_pumping_thread_is_stopped_and_joined() {
        let (exit_tx, exit_rx) = crossbeam_channel::bounded::<()>(0);
        let (id_tx, id_rx) = crossbeam_channel::bounded(1);
        let handle = std::thread::spawn(move || {
            let _exit = exit_tx;
            let mut msg = MSG::default();
            // SAFETY: `msg` is a live MSG; peeking creates this thread's
            // queue before its id is handed out, then the loop pumps it.
            unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                let _ = id_tx.send(GetCurrentThreadId());
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {}
            }
        });
        let thread_id = id_rx.recv().expect("thread id");

        let pump = PumpThread::new(thread_id, handle, exit_rx.clone(), "test");
        drop(pump);
        assert!(matches!(
            exit_rx.try_recv(),
            Err(crossbeam_channel::TryRecvError::Disconnected)
        ));
    }
}
