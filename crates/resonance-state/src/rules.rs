//! The rules' loop limits — the volume lock's and the device priority
//! rule's — and what the reducer has to report about the rules it enforces.
//!
//! The reducer itself applies the rules (see [`crate::StateManager`]); this
//! module holds the pieces that are about *how often* it may, so they can be
//! read and tested on their own.

use resonance_core::messages::{DataFlow, EndpointId, ProcessKey, SessionInstanceId};
use std::collections::VecDeque;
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

/// How often something may be put back before it stands aside, and for how
/// long it then does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    /// At most this many within any `window`.
    pub(crate) limit: u32,
    pub(crate) window: Duration,
    pub(crate) cooldown: Duration,
}

/// The volume lock's limits.
pub(crate) const LOCK_LIMITS: Limits = Limits {
    limit: LOCK_REAPPLY_LIMIT,
    window: LOCK_WINDOW,
    cooldown: LOCK_COOLDOWN,
};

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
    /// A priority rule asked for `endpoint` to become the default of its
    /// flow.
    PrioritySwitch {
        flow: DataFlow,
        endpoint: EndpointId,
    },
    /// The default of `flow` kept changing under a priority rule, which
    /// stands aside for `cooldown` (or until its list is changed) rather than
    /// fight whatever keeps changing it.
    PriorityPaused { flow: DataFlow, cooldown: Duration },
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

/// Counts the re-applies of one rule over a sliding window: at most
/// [`Limits::limit`] within any [`Limits::window`], however they fall against
/// a clock tick. The volume lock keeps one per session ([`LOCK_LIMITS`]); the
/// device priority rule one per flow.
#[derive(Debug, Clone, Default)]
pub(crate) struct LoopGuard {
    /// When each re-apply still inside the window happened, oldest first.
    recent: VecDeque<Instant>,
    paused_until: Option<Instant>,
}

impl LoopGuard {
    /// Decides whether a drift of a locked level seen at `now` may be put
    /// back.
    pub(crate) fn check(&mut self, now: Instant) -> Reapply {
        self.check_within(now, LOCK_LIMITS)
    }

    /// Decides whether the rule may act at `now`, within `limits`.
    pub(crate) fn check_within(&mut self, now: Instant, limits: Limits) -> Reapply {
        if let Some(until) = self.paused_until {
            if now < until {
                return Reapply::Paused;
            }
            // The cooldown is over: start counting afresh.
            self.paused_until = None;
            self.recent.clear();
        }
        while self
            .recent
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= limits.window)
        {
            self.recent.pop_front();
        }
        if self.recent.len() >= limits.limit as usize {
            self.recent.clear();
            self.paused_until = Some(now + limits.cooldown);
            return Reapply::GiveUp;
        }
        self.recent.push_back(now);
        Reapply::Allowed
    }

    /// When the cooldown running now ends, if one is.
    pub(crate) fn paused_until(&self) -> Option<Instant> {
        self.paused_until
    }

    /// Forgets every count and any cooldown: the rule starts afresh.
    pub(crate) fn reset(&mut self) {
        self.recent.clear();
        self.paused_until = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guard_allows_the_limit_per_window_then_stands_aside() {
        let start = Instant::now();
        let mut guard = LoopGuard::default();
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
        let mut guard = LoopGuard::default();
        for _ in 0..LOCK_REAPPLY_LIMIT {
            assert_eq!(guard.check(start), Reapply::Allowed);
        }
        // An application that drifts now and then never runs out.
        for second in 1..10 {
            let now = start + LOCK_WINDOW * second;
            assert_eq!(guard.check(now), Reapply::Allowed);
        }
    }

    /// The case the review found: a fixed window let one write at 0 ms,
    /// three at 990 ms and four at 1001 ms through, seven in 11 ms. A
    /// sliding window allows no more than the limit within any second.
    #[test]
    fn no_second_ever_holds_more_than_the_limit() {
        let start = Instant::now();
        let mut guard = LoopGuard::default();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut allowed = Vec::new();
        for ms in [0, 990, 990, 990, 1001, 1001, 1001, 1001] {
            if guard.check(at(ms)) == Reapply::Allowed {
                allowed.push(ms);
            }
        }
        assert_eq!(allowed, vec![0, 990, 990, 990, 1001]);
        for (i, first) in allowed.iter().enumerate() {
            let within = allowed[i..].iter().filter(|ms| **ms < first + 1000).count();
            assert!(within <= LOCK_REAPPLY_LIMIT as usize);
        }
    }
}
