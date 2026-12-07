//! Per-application rules: the volume lock's loop limit, and what the reducer
//! has to report about the rules it enforces.
//!
//! The reducer itself applies the rules (see [`crate::StateManager`]); this
//! module holds the pieces that are about *how often* it may, so they can be
//! read and tested on their own.

use resonance_core::messages::{EndpointId, ProcessKey, SessionInstanceId};
use std::time::{Duration, Instant};

/// How far a locked level may drift before it is put back: half a percent,
/// so the rounding an application does when it echoes a level back is not
/// mistaken for a change.
pub const LOCK_TOLERANCE: f32 = 0.005;

/// At most this many re-applies per session within [`LOCK_WINDOW`].
pub const LOCK_REAPPLY_LIMIT: u32 = 4;

/// The window [`LOCK_REAPPLY_LIMIT`] counts within.
pub const LOCK_WINDOW: Duration = Duration::from_secs(1);

/// How long the lock stands aside for a session that kept moving its level
/// faster than [`LOCK_REAPPLY_LIMIT`] allows.
pub const LOCK_COOLDOWN: Duration = Duration::from_secs(30);

/// Something about the rules the wiring layer should log. The state crate
/// has no logging dependency, so it hands these out instead.
#[derive(Debug, Clone, PartialEq)]
pub enum RuleNotice {
    /// An application kept moving a locked level. Resonance stops putting it
    /// back for `cooldown`, so the two cannot fight in a tight loop.
    LockPaused {
        endpoint: EndpointId,
        process: ProcessKey,
        instance: SessionInstanceId,
        cooldown: Duration,
    },
}

/// What the guard allows for one drift of a locked level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reapply {
    /// Put the saved level back.
    Allowed,
    /// The limit was just reached: stand aside for [`LOCK_COOLDOWN`] and say
    /// so once.
    GiveUp,
    /// Standing aside; a cooldown is running.
    Paused,
}

/// Counts the re-applies of one session's locked level.
#[derive(Debug, Clone)]
pub(crate) struct LockGuard {
    window_start: Instant,
    count: u32,
    paused_until: Option<Instant>,
}

impl LockGuard {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            window_start: now,
            count: 0,
            paused_until: None,
        }
    }

    /// Decides whether a drift seen at `now` may be put back.
    pub(crate) fn check(&mut self, now: Instant) -> Reapply {
        if let Some(until) = self.paused_until {
            if now < until {
                return Reapply::Paused;
            }
            // The cooldown is over: start counting afresh.
            self.paused_until = None;
            self.window_start = now;
            self.count = 0;
        }
        if now.saturating_duration_since(self.window_start) >= LOCK_WINDOW {
            self.window_start = now;
            self.count = 0;
        }
        if self.count >= LOCK_REAPPLY_LIMIT {
            self.paused_until = Some(now + LOCK_COOLDOWN);
            return Reapply::GiveUp;
        }
        self.count += 1;
        Reapply::Allowed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guard_allows_the_limit_per_window_then_stands_aside() {
        let start = Instant::now();
        let mut guard = LockGuard::new(start);
        for _ in 0..LOCK_REAPPLY_LIMIT {
            assert_eq!(guard.check(start), Reapply::Allowed);
        }
        assert_eq!(guard.check(start), Reapply::GiveUp);
        assert_eq!(guard.check(start + LOCK_WINDOW), Reapply::Paused);
        assert_eq!(
            guard.check(start + LOCK_COOLDOWN - Duration::from_millis(1)),
            Reapply::Paused
        );
        assert_eq!(guard.check(start + LOCK_COOLDOWN), Reapply::Allowed);
    }

    #[test]
    fn a_new_window_starts_a_new_count() {
        let start = Instant::now();
        let mut guard = LockGuard::new(start);
        for _ in 0..LOCK_REAPPLY_LIMIT {
            assert_eq!(guard.check(start), Reapply::Allowed);
        }
        // An application that drifts now and then never runs out.
        for second in 1..10 {
            let now = start + LOCK_WINDOW * second;
            assert_eq!(guard.check(now), Reapply::Allowed);
        }
    }
}
