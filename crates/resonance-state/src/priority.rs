//! Device priority: making the first connected device of a list the default,
//! one rule per flow (outputs and inputs).
//!
//! The reducer ([`crate::StateManager`]) owns a [`PriorityRule`] per flow and
//! feeds it what happens: a device of the flow arrives or leaves, Windows
//! reports a new default, the user switches by hand or changes the list. This
//! module decides what that means; the reducer turns a decision into the same
//! `SetDefaultEndpoint` command a switch from the panel sends.
//!
//! # Policy
//!
//! - **What triggers it.** A device of the flow arriving or leaving (added,
//!   becoming active, becoming inactive, removed), a new default reported by
//!   Windows while the devices are still settling after such a change, a
//!   change to the list or its switch, and the start of the application.
//! - **Nothing to do.** When the first connected device of the list already
//!   holds every role a switch changes, nothing is sent; neither is anything
//!   while a request for that device is still on its way.
//! - **A choice made by hand wins** until a listed device arrives or leaves,
//!   or the chosen device itself leaves. A choice made by hand is a switch
//!   asked for in Resonance (panel, corner icon, shortcut), or any new
//!   default that Windows reports while nothing is settling: the user in
//!   Windows' own settings, or another tool.
//! - **Settling.** Windows reacts to a device arriving or leaving by moving
//!   the default itself, usually to the newest device, a moment later. A new
//!   default reported within [`PRIORITY_SETTLE`] of a device change is taken
//!   for that reaction rather than for a choice, and the rule puts its own
//!   device back.
//! - **No flapping.** The rule switches at most [`PRIORITY_SWITCH_LIMIT`]
//!   times within any [`PRIORITY_WINDOW`] for one flow. Past that it stands
//!   aside for [`PRIORITY_COOLDOWN`] — a device whose connection keeps
//!   dropping, or a tool that keeps moving the default back, cannot make the
//!   two fight — unless the user changes the list, which starts it afresh.
//!   Outside a settling window it never fights at all: another tool's change
//!   is a choice, and wins.
//! - **At startup** the rule applies once, as if every connected device had
//!   just arrived (see ADR-0008).

use crate::rules::{Limits, LoopGuard, Reapply};
use resonance_core::messages::EndpointId;
use std::time::{Duration, Instant};

/// How long after a device arrives or leaves a new default is taken for
/// Windows' own reaction to it rather than for a choice.
pub const PRIORITY_SETTLE: Duration = Duration::from_secs(5);

/// How long a switch the rule asked for may take to be reported before the
/// rule may ask for it again.
pub const PRIORITY_PENDING: Duration = Duration::from_millis(2500);

/// At most this many switches by one rule within [`PRIORITY_WINDOW`].
pub const PRIORITY_SWITCH_LIMIT: u32 = 3;

/// The window [`PRIORITY_SWITCH_LIMIT`] counts within.
pub const PRIORITY_WINDOW: Duration = Duration::from_secs(10);

/// How long a rule that hit its limit stands aside.
pub const PRIORITY_COOLDOWN: Duration = Duration::from_secs(60);

const PRIORITY_LIMITS: Limits = Limits {
    limit: PRIORITY_SWITCH_LIMIT,
    window: PRIORITY_WINDOW,
    cooldown: PRIORITY_COOLDOWN,
};

/// Who moved the default, as far as the rule can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cause {
    /// The device the rule asked for.
    Rule,
    /// Windows, reacting to a device that just arrived or left.
    System,
    /// The user, or another tool: a choice the rule leaves alone.
    Choice,
}

/// What the rule does now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    Nothing,
    /// Ask for this device to become the default.
    Switch(EndpointId),
    /// The limit was just reached: stand aside, and say so once.
    StandAside,
}

/// One flow's rule as it runs. Not persisted: the list and its switch are
/// settings; this is what the rule has seen since the application started.
#[derive(Debug, Clone, Default)]
pub(crate) struct PriorityRule {
    /// The device the rule asked for, and when. Cleared once it holds every
    /// role a switch changes, or a choice replaces it.
    pub(crate) pending: Option<(EndpointId, Instant)>,
    /// A default chosen by hand, which the rule leaves alone.
    pub(crate) choice: Option<EndpointId>,
    /// Until when a new default is taken for Windows' reaction to a device
    /// change.
    settle_until: Option<Instant>,
    guard: LoopGuard,
    /// The rule hit its limit and has not switched since.
    pub(crate) stood_aside: bool,
}

impl PriorityRule {
    /// Whether a device change is still settling at `now`.
    pub(crate) fn settling(&self, now: Instant) -> bool {
        self.settle_until.is_some_and(|until| now < until)
    }

    /// A device of the flow arrived or left at `now`. `lifts_choice` when it
    /// is a listed device, or the device chosen by hand leaving: a choice
    /// made by hand holds until then.
    pub(crate) fn devices_changed(&mut self, now: Instant, lifts_choice: bool) {
        self.settle_until = Some(now + PRIORITY_SETTLE);
        if lifts_choice {
            self.choice = None;
        }
    }

    /// The user changed the list or its switch: whatever held the rule back
    /// is forgotten, the loop limit included.
    pub(crate) fn restart(&mut self) {
        self.pending = None;
        self.choice = None;
        self.guard.reset();
        self.stood_aside = false;
    }

    /// The user asked Resonance for `id`. It holds the rule back like any
    /// choice, from now rather than from when Windows reports it.
    pub(crate) fn choose(&mut self, id: EndpointId) {
        self.pending = None;
        self.choice = Some(id);
    }

    /// Who made `id` the default, reported at `now`.
    pub(crate) fn cause(&self, id: &EndpointId, now: Instant) -> Cause {
        if self.pending.as_ref().is_some_and(|(asked, _)| asked == id) {
            Cause::Rule
        } else if self.choice.as_ref() == Some(id) {
            Cause::Choice
        } else if self.settling(now) {
            Cause::System
        } else {
            Cause::Choice
        }
    }

    /// The cooldown is over at `now`: a rule that stood aside drops its
    /// pause. Returns whether it did, so the rule can apply again.
    pub(crate) fn resume(&mut self, now: Instant) -> bool {
        let over = self.stood_aside && self.guard.paused_until().is_none_or(|until| now >= until);
        if over {
            self.stood_aside = false;
        }
        over
    }

    /// What to do with `target` at `now` — the device the rule keeps the
    /// default on: the one chosen by hand while that choice holds, else the
    /// first connected device of the list — and `held` when it already holds
    /// every role a switch changes.
    pub(crate) fn decide(
        &mut self,
        target: Option<&EndpointId>,
        held: bool,
        now: Instant,
    ) -> Decision {
        let Some(target) = target else {
            return Decision::Nothing;
        };
        if held {
            self.pending = None;
            return Decision::Nothing;
        }
        let in_flight = self.pending.as_ref().is_some_and(|(asked, at)| {
            asked == target && now.saturating_duration_since(*at) < PRIORITY_PENDING
        });
        if in_flight {
            return Decision::Nothing;
        }
        match self.guard.check_within(now, PRIORITY_LIMITS) {
            Reapply::Allowed => {
                self.stood_aside = false;
                self.pending = Some((target.clone(), now));
                Decision::Switch(target.clone())
            }
            Reapply::GiveUp => {
                self.stood_aside = true;
                self.pending = None;
                Decision::StandAside
            }
            Reapply::Paused => Decision::Nothing,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(s: &str) -> EndpointId {
        EndpointId::from(s)
    }

    #[test]
    fn a_target_that_already_holds_the_roles_needs_no_switch() {
        let now = Instant::now();
        let mut rule = PriorityRule::default();
        assert_eq!(rule.decide(Some(&id("a")), true, now), Decision::Nothing);
        assert_eq!(rule.decide(None, false, now), Decision::Nothing);
    }

    #[test]
    fn a_request_on_its_way_is_not_sent_twice() {
        let now = Instant::now();
        let mut rule = PriorityRule::default();
        assert_eq!(
            rule.decide(Some(&id("a")), false, now),
            Decision::Switch(id("a"))
        );
        assert_eq!(rule.decide(Some(&id("a")), false, now), Decision::Nothing);
        // Another target is asked for at once; the same one once the first
        // request has had its time.
        assert_eq!(
            rule.decide(Some(&id("b")), false, now),
            Decision::Switch(id("b"))
        );
        assert_eq!(
            rule.decide(Some(&id("b")), false, now + PRIORITY_PENDING),
            Decision::Switch(id("b"))
        );
    }

    #[test]
    fn a_choice_holds_until_a_device_change_lifts_it() {
        let now = Instant::now();
        let mut rule = PriorityRule::default();
        rule.choose(id("b"));
        rule.devices_changed(now, false);
        assert_eq!(rule.choice, Some(id("b")));
        rule.devices_changed(now, true);
        assert_eq!(rule.choice, None);
    }

    #[test]
    fn a_pause_ends_with_its_cooldown_and_not_before() {
        let start = Instant::now();
        let mut rule = PriorityRule::default();
        assert!(!rule.resume(start), "nothing to resume");
        for i in 0..=PRIORITY_SWITCH_LIMIT {
            rule.decide(Some(&id("a")), false, start + PRIORITY_PENDING * i);
        }
        let paused = start + PRIORITY_PENDING * PRIORITY_SWITCH_LIMIT;
        assert!(rule.stood_aside);
        assert!(!rule.resume(paused + PRIORITY_COOLDOWN - Duration::from_millis(1)));
        assert!(rule.resume(paused + PRIORITY_COOLDOWN));
        assert!(!rule.stood_aside);
        assert!(!rule.resume(paused + PRIORITY_COOLDOWN), "once");
        assert_eq!(
            rule.decide(Some(&id("a")), false, paused + PRIORITY_COOLDOWN),
            Decision::Switch(id("a"))
        );
    }

    #[test]
    fn a_new_default_is_the_systems_only_while_devices_settle() {
        let now = Instant::now();
        let mut rule = PriorityRule::default();
        assert_eq!(rule.cause(&id("x"), now), Cause::Choice);

        rule.devices_changed(now, true);
        assert_eq!(rule.cause(&id("x"), now), Cause::System);
        assert_eq!(
            rule.cause(&id("x"), now + PRIORITY_SETTLE - Duration::from_millis(1)),
            Cause::System
        );
        assert_eq!(rule.cause(&id("x"), now + PRIORITY_SETTLE), Cause::Choice);

        // The device asked for is the rule's own, settling or not; the one
        // chosen in Resonance stays a choice.
        assert_eq!(
            rule.decide(Some(&id("a")), false, now),
            Decision::Switch(id("a"))
        );
        assert_eq!(rule.cause(&id("a"), now + PRIORITY_SETTLE), Cause::Rule);
        rule.choose(id("c"));
        assert_eq!(rule.cause(&id("c"), now), Cause::Choice);
    }

    #[test]
    fn the_rule_stands_aside_past_its_limit_until_the_cooldown_or_a_restart() {
        let start = Instant::now();
        let mut rule = PriorityRule::default();
        // Each request is answered by something moving the default away
        // again, so the rule asks anew every time.
        for i in 0..PRIORITY_SWITCH_LIMIT {
            let at = start + PRIORITY_PENDING * i;
            assert_eq!(
                rule.decide(Some(&id("a")), false, at),
                Decision::Switch(id("a"))
            );
        }
        let at = start + PRIORITY_PENDING * PRIORITY_SWITCH_LIMIT;
        assert_eq!(rule.decide(Some(&id("a")), false, at), Decision::StandAside);
        assert!(rule.stood_aside);
        assert_eq!(
            rule.decide(Some(&id("a")), false, at + PRIORITY_PENDING),
            Decision::Nothing
        );

        // The cooldown ends.
        assert_eq!(
            rule.decide(Some(&id("a")), false, at + PRIORITY_COOLDOWN),
            Decision::Switch(id("a"))
        );
        assert!(!rule.stood_aside);

        // Or the user changes the list, which starts it afresh at once.
        let mut rule = PriorityRule::default();
        for i in 0..=PRIORITY_SWITCH_LIMIT {
            rule.decide(Some(&id("a")), false, start + PRIORITY_PENDING * i);
        }
        assert!(rule.stood_aside);
        rule.restart();
        assert!(!rule.stood_aside);
        assert_eq!(
            rule.decide(Some(&id("a")), false, at),
            Decision::Switch(id("a"))
        );
    }

    #[test]
    fn a_device_change_does_not_lift_the_cooldown() {
        let start = Instant::now();
        let mut rule = PriorityRule::default();
        for i in 0..=PRIORITY_SWITCH_LIMIT {
            rule.decide(Some(&id("a")), false, start + PRIORITY_PENDING * i);
        }
        assert!(rule.stood_aside);
        // A device that keeps dropping out cannot start the fight again.
        rule.devices_changed(start + PRIORITY_WINDOW, true);
        assert_eq!(
            rule.decide(Some(&id("a")), false, start + PRIORITY_WINDOW),
            Decision::Nothing
        );
    }
}
