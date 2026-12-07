//! Following a switch a shortcut asked for until Windows confirms it.
//!
//! A shortcut sends `SwitchEndpoint` and the default changes some time later,
//! when the audio core reports it back — or never, if Windows refuses. Until
//! then the switch is pending: a quick second press of "next device" goes on
//! from the device the first press asked for, and the toast waits. Only a
//! snapshot whose configured roles are all on the requested device confirms
//! it; any other snapshot (a volume change, say) leaves it pending. A switch
//! that is not confirmed in time has failed, and is reported without naming
//! the device it never reached.

use std::time::{Duration, Instant};

use resonance_core::messages::{EndpointId, Snapshot};

/// How long a switch may take to be confirmed before it counts as failed.
pub(crate) const CONFIRM_TIMEOUT: Duration = Duration::from_millis(2500);

/// A switch waiting for confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pending {
    target: EndpointId,
    name: String,
    requested: Instant,
}

/// How a pending switch ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Every configured role is on the device: it is the default now.
    Confirmed { name: String },
    /// Nothing confirmed the switch in time.
    Failed,
}

/// The switch a shortcut asked for last, while it waits for confirmation.
#[derive(Debug, Default)]
pub(crate) struct SwitchTracker {
    pending: Option<Pending>,
}

impl SwitchTracker {
    /// Starts following a switch to `target`, replacing any earlier one: the
    /// newest request is the one the user is waiting to see.
    pub(crate) fn request(&mut self, target: EndpointId, name: String, now: Instant) {
        self.pending = Some(Pending {
            target,
            name,
            requested: now,
        });
    }

    /// The device a pending switch is heading for, if one is still in time.
    pub(crate) fn in_flight(&self, now: Instant) -> Option<EndpointId> {
        self.pending
            .as_ref()
            .filter(|pending| now.saturating_duration_since(pending.requested) < CONFIRM_TIMEOUT)
            .map(|pending| pending.target.clone())
    }

    /// Checks a new snapshot against the pending switch. Confirms it when
    /// every configured role is on the target; reports it failed when it is
    /// past its time; otherwise leaves it pending.
    pub(crate) fn observe(&mut self, snapshot: &Snapshot, now: Instant) -> Option<Verdict> {
        let pending = self.pending.as_ref()?;
        if snapshot.roles_on(&pending.target) {
            let name = self.pending.take()?.name;
            return Some(Verdict::Confirmed { name });
        }
        self.expire(now)
    }

    /// Reports the pending switch failed if it is past its time.
    pub(crate) fn expire(&mut self, now: Instant) -> Option<Verdict> {
        let pending = self.pending.as_ref()?;
        if now.saturating_duration_since(pending.requested) < CONFIRM_TIMEOUT {
            return None;
        }
        self.pending = None;
        Some(Verdict::Failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::all_roles;
    use resonance_core::messages::{DataFlow, EndpointState, EndpointView, Role, RoleSet};
    use std::sync::Arc;

    fn snapshot(default: &str, revision: u64) -> Snapshot {
        let endpoints: Vec<EndpointView> = ["a", "b", "c"]
            .into_iter()
            .map(|id| EndpointView {
                id: Arc::from(id),
                friendly_name: Arc::from(id.to_uppercase()),
                state: EndpointState::Active,
                flow: Some(DataFlow::Render),
            })
            .collect();
        Snapshot {
            known_endpoints: endpoints.clone().into(),
            endpoints: endpoints.into(),
            default_endpoint: Some(Arc::from(default)),
            role_defaults: all_roles(Some(default)),
            switch_roles: RoleSet::all(),
            live_sessions: Arc::from(Vec::new()),
            saved: Arc::from(Vec::new()),
            switching_available: true,
            revision,
        }
    }

    #[test]
    fn only_a_snapshot_with_the_device_in_every_role_confirms() {
        let start = Instant::now();
        let mut tracker = SwitchTracker::default();
        tracker.request(Arc::from("b"), "B".to_owned(), start);

        // An unrelated change (a new revision, the old default) keeps it.
        assert_eq!(tracker.observe(&snapshot("a", 7), start), None);
        assert_eq!(tracker.in_flight(start).as_deref(), Some("b"));

        // Multimedia moved, communications did not: not yet.
        let mut partly = snapshot("b", 8);
        partly
            .role_defaults
            .set(Role::Communications, Some(Arc::from("a")));
        assert_eq!(tracker.observe(&partly, start), None);

        assert_eq!(
            tracker.observe(&snapshot("b", 9), start),
            Some(Verdict::Confirmed {
                name: "B".to_owned()
            })
        );
        assert_eq!(tracker.in_flight(start), None);
    }

    #[test]
    fn a_switch_nothing_confirms_fails_without_naming_the_device() {
        let start = Instant::now();
        let mut tracker = SwitchTracker::default();
        tracker.request(Arc::from("b"), "B".to_owned(), start);

        assert_eq!(tracker.expire(start + Duration::from_millis(100)), None);
        let late = start + CONFIRM_TIMEOUT;
        assert_eq!(tracker.in_flight(late), None, "no longer assumed");
        assert_eq!(
            tracker.observe(&snapshot("a", 2), late),
            Some(Verdict::Failed)
        );
        assert_eq!(tracker.expire(late), None, "reported once");
    }

    #[test]
    fn a_newer_request_replaces_the_pending_one() {
        let start = Instant::now();
        let mut tracker = SwitchTracker::default();
        tracker.request(Arc::from("b"), "B".to_owned(), start);
        tracker.request(Arc::from("c"), "C".to_owned(), start);

        assert_eq!(tracker.in_flight(start).as_deref(), Some("c"));
        assert_eq!(tracker.observe(&snapshot("b", 2), start), None);
        assert!(matches!(
            tracker.observe(&snapshot("c", 3), start),
            Some(Verdict::Confirmed { name }) if name == "C"
        ));
    }
}
