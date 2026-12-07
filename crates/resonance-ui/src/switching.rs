//! What a device or cycle shortcut does, and following the switch it asks
//! for until Windows confirms it.
//!
//! All of it runs on one thread — the snapshot bridge, which is also the
//! thread that publishes each new snapshot — so a press, a snapshot and a
//! deadline are handled strictly one after another and can never interleave:
//!
//! - a press records the switch it asks for *before* the command leaves, so
//!   a confirmation can never arrive for a switch not yet being followed;
//! - a snapshot is published *before* it is checked against the pending
//!   switch, so a press handled next always sees it;
//! - a newer press always replaces the pending switch — the latest choice
//!   wins — and the cycle moves on from the pending device when there is
//!   one, and otherwise from the device holding the configured roles.
//!
//! A switch is confirmed only by a snapshot with every configured role on the
//! device. One not confirmed in time has failed — or partly succeeded, when
//! some of the roles moved — and the toast says which, without naming a
//! device the switch never reached.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use resonance_core::messages::{EndpointId, Role, ShortcutAction, Snapshot};

use crate::app::lock;
use crate::toast::{ToastContent, Tone};

/// How long a switch may take to be confirmed before it counts as failed.
pub(crate) const CONFIRM_TIMEOUT: Duration = Duration::from_millis(2500);

/// Something the bridge thread does as a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Effect {
    /// Ask the backend to make this device the default.
    Switch(EndpointId),
    /// Show this toast.
    Toast(ToastContent),
}

/// A switch waiting for confirmation.
#[derive(Debug, Clone)]
struct Pending {
    target: EndpointId,
    name: String,
    requested: Instant,
}

/// The newest published snapshot and the switch being followed, as the
/// bridge thread owns them.
pub(crate) struct Switcher {
    /// Shared with the overlay and the widget, which only read it.
    latest: Arc<Mutex<Option<Snapshot>>>,
    pending: Option<Pending>,
}

impl Switcher {
    pub(crate) fn new(latest: Arc<Mutex<Option<Snapshot>>>) -> Self {
        Self {
            latest,
            pending: None,
        }
    }

    /// When the pending switch runs out of time, if there is one.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.pending
            .as_ref()
            .map(|pending| pending.requested + CONFIRM_TIMEOUT)
    }

    fn latest(&self) -> Option<Snapshot> {
        lock(&self.latest).clone()
    }

    /// Publishes `snapshot`, then checks it against the pending switch.
    pub(crate) fn snapshot(&mut self, snapshot: Snapshot, now: Instant) -> Vec<Effect> {
        *lock(&self.latest) = Some(snapshot.clone());
        let Some(pending) = &self.pending else {
            return Vec::new();
        };
        if snapshot.roles_on(&pending.target) {
            let name = pending.name.clone();
            self.pending = None;
            return vec![Effect::Toast(switched(&name))];
        }
        self.expire(Some(&snapshot), now)
    }

    /// Time has passed with no new snapshot: settles a switch past its time.
    pub(crate) fn tick(&mut self, now: Instant) -> Vec<Effect> {
        let latest = self.latest();
        self.expire(latest.as_ref(), now)
    }

    /// A device or cycle shortcut was pressed. The panel's shortcut does
    /// nothing here.
    pub(crate) fn press(&mut self, action: &ShortcutAction, now: Instant) -> Vec<Effect> {
        let target = match action {
            ShortcutAction::OpenPanel => return Vec::new(),
            ShortcutAction::CycleDevice => None,
            ShortcutAction::SwitchTo(id) => Some(id),
        };
        let Some(snapshot) = self.latest() else {
            // Nothing is known yet, right after startup.
            return vec![Effect::Toast(match target {
                Some(_) => unavailable("Output device"),
                None => no_device(),
            })];
        };
        if !snapshot.switching_available {
            return vec![Effect::Toast(switching_off())];
        }

        let id = match target {
            Some(id) => id.clone(),
            None => {
                // On from the user's latest choice: the switch still pending,
                // else the device holding the roles a switch changes.
                let current = self
                    .pending
                    .as_ref()
                    .map(|pending| pending.target.clone())
                    .or_else(|| snapshot.switch_holder().cloned());
                match snapshot.cycle_target_from(current.as_ref()) {
                    Some(endpoint) => endpoint.id.clone(),
                    None => return vec![Effect::Toast(no_device())],
                }
            }
        };

        let name = snapshot
            .endpoint_name(&id)
            .map_or_else(|| "Output device".to_owned(), |name| name.to_string());
        if !snapshot.is_present(&id) {
            return vec![Effect::Toast(unavailable(&name))];
        }
        // With nothing pending, a device that already has every role needs
        // no switch. With a switch pending the snapshot may be about to
        // change, so the choice is sent whatever it shows.
        if self.pending.is_none() && snapshot.roles_on(&id) {
            return vec![Effect::Toast(switched(&name))];
        }

        // Followed before the command leaves, replacing any earlier switch.
        self.pending = Some(Pending {
            target: id.clone(),
            name,
            requested: now,
        });
        vec![Effect::Switch(id)]
    }

    /// Settles the pending switch if it is past its time: done after all if
    /// the snapshot shows every role on the device, partly done if it shows
    /// some, failed otherwise.
    fn expire(&mut self, snapshot: Option<&Snapshot>, now: Instant) -> Vec<Effect> {
        let Some(deadline) = self.deadline() else {
            return Vec::new();
        };
        if now < deadline {
            return Vec::new();
        }
        let Some(pending) = self.pending.take() else {
            return Vec::new();
        };
        let content = match snapshot {
            Some(snapshot) if snapshot.roles_on(&pending.target) => switched(&pending.name),
            Some(snapshot) if some_role_on(snapshot, &pending.target) => {
                partly_switched(&pending.name)
            }
            _ => failed(),
        };
        vec![Effect::Toast(content)]
    }
}

/// Whether at least one configured role is on `id`.
fn some_role_on(snapshot: &Snapshot, id: &EndpointId) -> bool {
    let roles = snapshot.switch_roles;
    [
        (roles.console, Role::Console),
        (roles.multimedia, Role::Multimedia),
        (roles.communications, Role::Communications),
    ]
    .into_iter()
    .any(|(selected, role)| selected && snapshot.role_defaults.get(role) == Some(id))
}

// ---------------------------------------------------------------- toasts

fn toast(caption: &str, title: &str, tone: Tone) -> ToastContent {
    ToastContent {
        caption: caption.to_owned(),
        title: title.to_owned(),
        tone,
    }
}

fn switched(name: &str) -> ToastContent {
    toast("Output device", name, Tone::Switched)
}

/// Some roles moved and others did not: the device plays some things now.
fn partly_switched(name: &str) -> ToastContent {
    toast("Only partly switched to", name, Tone::Note)
}

/// Nothing moved. The device is not named: the switch never reached it.
fn failed() -> ToastContent {
    toast(
        "Could not switch",
        "Output device unchanged",
        Tone::Unavailable,
    )
}

fn unavailable(name: &str) -> ToastContent {
    toast("Not connected", name, Tone::Unavailable)
}

pub(crate) fn switching_off() -> ToastContent {
    toast("Profile-only mode", "Switching is unavailable", Tone::Note)
}

fn no_device() -> ToastContent {
    toast("Output device", "No device connected", Tone::Note)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::all_roles;
    use resonance_core::messages::{DataFlow, EndpointState, EndpointView, RoleSet};

    fn endpoint(id: &str, state: EndpointState) -> EndpointView {
        EndpointView {
            id: Arc::from(id),
            friendly_name: Arc::from(id.to_uppercase()),
            state,
            flow: Some(DataFlow::Render),
        }
    }

    /// A, B and C connected, every role on `default`, and a remembered,
    /// unplugged Z.
    fn snapshot(default: &str, revision: u64) -> Snapshot {
        let endpoints: Vec<EndpointView> = ["a", "b", "c"]
            .into_iter()
            .map(|id| endpoint(id, EndpointState::Active))
            .collect();
        let mut known = endpoints.clone();
        known.push(endpoint("z", EndpointState::NotPresent));
        Snapshot {
            known_endpoints: known.into(),
            endpoints: endpoints.into(),
            default_endpoint: Some(Arc::from(default)),
            role_defaults: all_roles(Some(default)),
            role_sequence: 0,
            switch_roles: RoleSet::all(),
            live_sessions: Arc::from(Vec::new()),
            saved: Arc::from(Vec::new()),
            switching_available: true,
            revision,
        }
    }

    fn switcher(snapshot: Snapshot) -> Switcher {
        Switcher::new(Arc::new(Mutex::new(Some(snapshot))))
    }

    fn to(id: &str) -> ShortcutAction {
        ShortcutAction::SwitchTo(Arc::from(id))
    }

    fn switch(id: &str) -> Vec<Effect> {
        vec![Effect::Switch(Arc::from(id))]
    }

    fn toast_title(effects: &[Effect]) -> Option<&str> {
        effects.iter().find_map(|effect| match effect {
            Effect::Toast(content) => Some(content.title.as_str()),
            Effect::Switch(_) => None,
        })
    }

    #[test]
    fn a_device_shortcut_switches_and_is_announced_once_confirmed() {
        let start = Instant::now();
        let mut s = switcher(snapshot("a", 1));

        assert_eq!(s.press(&to("b"), start), switch("b"));
        // Followed before the command leaves: a confirmation handled next
        // is recognised.
        assert!(s.deadline().is_some());
        assert!(s.snapshot(snapshot("a", 2), start).is_empty(), "unrelated");
        let confirmed = s.snapshot(snapshot("b", 3), start);
        assert_eq!(toast_title(&confirmed), Some("B"));
        assert_eq!(s.deadline(), None);
    }

    #[test]
    fn a_device_that_already_has_every_role_is_only_confirmed() {
        let mut s = switcher(snapshot("a", 1));
        let effects = s.press(&to("a"), Instant::now());
        assert_eq!(toast_title(&effects), Some("A"));
        assert!(!effects.contains(&Effect::Switch(Arc::from("a"))));
    }

    /// Speakers have the multimedia role, a headset still has calls: with
    /// every role configured, the speakers shortcut still has work to do.
    #[test]
    fn a_device_missing_one_configured_role_is_switched() {
        let mut snap = snapshot("a", 1);
        snap.role_defaults
            .set(Role::Communications, Some(Arc::from("b")));
        let mut s = switcher(snap);
        assert_eq!(s.press(&to("a"), Instant::now()), switch("a"));
    }

    /// Two quick presses of the cycle: the second moves on from the first
    /// press's device, and is sent even though the stale snapshot already
    /// shows that device — the latest choice wins.
    #[test]
    fn the_latest_cycle_press_wins_over_a_pending_one() {
        let start = Instant::now();
        let mut s = switcher(snapshot("a", 1));

        assert_eq!(s.press(&ShortcutAction::CycleDevice, start), switch("b"));
        assert_eq!(s.press(&ShortcutAction::CycleDevice, start), switch("c"));
        assert_eq!(s.press(&ShortcutAction::CycleDevice, start), switch("a"));

        // B landing first confirms nothing; A is what was asked for last.
        assert!(s.snapshot(snapshot("b", 2), start).is_empty());
        let confirmed = s.snapshot(snapshot("a", 3), start);
        assert_eq!(toast_title(&confirmed), Some("A"));
    }

    /// The snapshot that confirms B is published before B stops being
    /// pending, so the press handled next moves on to C.
    #[test]
    fn a_press_after_a_confirmation_moves_on_from_the_confirmed_device() {
        let start = Instant::now();
        let mut s = switcher(snapshot("a", 1));
        s.press(&ShortcutAction::CycleDevice, start);
        s.snapshot(snapshot("b", 2), start);

        assert_eq!(s.press(&ShortcutAction::CycleDevice, start), switch("c"));
    }

    /// With only calls configured, the cycle follows where calls are.
    #[test]
    fn cycling_with_only_communications_keeps_advancing() {
        let start = Instant::now();
        let calls_only = RoleSet {
            console: false,
            multimedia: false,
            communications: true,
        };
        let with_calls_on = |id: &str, revision| {
            let mut snap = snapshot("a", revision);
            snap.switch_roles = calls_only;
            snap.role_defaults
                .set(Role::Communications, Some(Arc::from(id)));
            snap
        };
        let mut s = switcher(with_calls_on("a", 1));

        assert_eq!(s.press(&ShortcutAction::CycleDevice, start), switch("b"));
        s.snapshot(with_calls_on("b", 2), start);
        assert_eq!(s.press(&ShortcutAction::CycleDevice, start), switch("c"));
    }

    #[test]
    fn a_switch_nothing_confirms_fails_without_naming_the_device() {
        let start = Instant::now();
        let mut s = switcher(snapshot("a", 1));
        s.press(&to("b"), start);

        assert!(s.tick(start + Duration::from_millis(100)).is_empty());
        let late = start + CONFIRM_TIMEOUT;
        let effects = s.tick(late);
        assert_eq!(effects, vec![Effect::Toast(failed())]);
        assert!(!toast_title(&effects).unwrap_or("").contains('B'));
        assert!(s.tick(late).is_empty(), "reported once");

        // And it can be tried again.
        assert_eq!(s.press(&to("b"), late), switch("b"));
    }

    #[test]
    fn a_switch_some_roles_reached_is_reported_as_partial() {
        let start = Instant::now();
        let mut s = switcher(snapshot("a", 1));
        s.press(&to("b"), start);

        let mut partly = snapshot("b", 2);
        partly
            .role_defaults
            .set(Role::Communications, Some(Arc::from("a")));
        assert!(s.snapshot(partly, start).is_empty(), "still in time");

        let effects = s.tick(start + CONFIRM_TIMEOUT);
        assert_eq!(effects, vec![Effect::Toast(partly_switched("B"))]);
    }

    /// A switch to the device that was already the default produces no new
    /// snapshot; the deadline finds it done.
    #[test]
    fn a_switch_whose_result_was_already_showing_is_confirmed_at_the_deadline() {
        let start = Instant::now();
        let mut s = switcher(snapshot("a", 1));
        s.press(&ShortcutAction::CycleDevice, start);
        s.press(&to("a"), start);

        let effects = s.tick(start + CONFIRM_TIMEOUT);
        assert_eq!(toast_title(&effects), Some("A"));
    }

    #[test]
    fn a_device_that_is_not_present_is_named_and_left_alone() {
        let mut s = switcher(snapshot("a", 1));
        let effects = s.press(&to("z"), Instant::now());
        assert_eq!(effects, vec![Effect::Toast(unavailable("Z"))]);
        assert_eq!(s.deadline(), None);
    }

    #[test]
    fn profile_only_mode_explains_instead_of_switching() {
        let mut snap = snapshot("a", 1);
        snap.switching_available = false;
        let mut s = switcher(snap);
        for action in [ShortcutAction::CycleDevice, to("b"), to("z")] {
            assert_eq!(
                s.press(&action, Instant::now()),
                vec![Effect::Toast(switching_off())]
            );
        }
        assert!(s
            .press(&ShortcutAction::OpenPanel, Instant::now())
            .is_empty());
    }

    #[test]
    fn nothing_to_cycle_to_says_so() {
        let mut snap = snapshot("a", 1);
        snap.endpoints = Arc::from(Vec::new());
        let mut s = switcher(snap);
        assert_eq!(
            s.press(&ShortcutAction::CycleDevice, Instant::now()),
            vec![Effect::Toast(no_device())]
        );

        let mut s = Switcher::new(Arc::new(Mutex::new(None)));
        assert_eq!(
            s.press(&ShortcutAction::CycleDevice, Instant::now()),
            vec![Effect::Toast(no_device())]
        );
    }
}
