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
//! A switch is confirmed only by a snapshot that reports a role change made
//! after the request (its `role_sequence` moved) and has every configured
//! role on the device; a snapshot that merely still shows an old default
//! confirms nothing. One not confirmed in time has failed — or partly
//! succeeded, when at least one role moved to the device during the request
//! — and the toast says which, without naming a device the switch never
//! reached. A deadline that has passed is settled before the next press is
//! handled, so a press never moves on from a switch that has already failed.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use resonance_core::messages::{
    DataFlow, EndpointId, PriorityEvent, Role, RoleDefaults, ShortcutAction, Snapshot,
};

use crate::app::lock;
use crate::i18n::{self, Key, Lang};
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
    /// The snapshot's `role_sequence` when the request was made; only a
    /// later one can confirm it.
    sequence: u64,
    /// Where each role was when the request was made, to tell a role that
    /// moved from one that was already there.
    before: RoleDefaults,
}

/// The newest published snapshot and the switch being followed, as the
/// bridge thread owns them.
pub(crate) struct Switcher {
    /// Shared with the overlay and the widget, which only read it.
    latest: Arc<Mutex<Option<Snapshot>>>,
    pending: Option<Pending>,
    /// The language toasts are worded in.
    lang: Lang,
}

impl Switcher {
    pub(crate) fn new(latest: Arc<Mutex<Option<Snapshot>>>) -> Self {
        Self {
            latest,
            pending: None,
            lang: Lang::default(),
        }
    }

    /// Words the toasts raised from now on in `lang`.
    pub(crate) fn set_lang(&mut self, lang: Lang) {
        self.lang = lang;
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
        if snapshot.role_sequence > pending.sequence && snapshot.roles_on(&pending.target) {
            let name = pending.name.clone();
            self.pending = None;
            return vec![Effect::Toast(switched(self.lang, &name))];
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
    ///
    /// A pending switch already past its time is settled first, so the press
    /// never moves on from a device that was never reached.
    pub(crate) fn press(&mut self, action: &ShortcutAction, now: Instant) -> Vec<Effect> {
        if matches!(action, ShortcutAction::OpenPanel) {
            return Vec::new();
        }
        let mut effects = self.tick(now);
        effects.extend(self.press_now(action, now));
        effects
    }

    fn press_now(&mut self, action: &ShortcutAction, now: Instant) -> Vec<Effect> {
        let target = match action {
            ShortcutAction::OpenPanel => return Vec::new(),
            ShortcutAction::CycleDevice => None,
            ShortcutAction::SwitchTo(id) => Some(id),
        };
        let Some(snapshot) = self.latest() else {
            // Nothing is known yet, right after startup.
            return vec![Effect::Toast(match target {
                Some(_) => unavailable(self.lang, i18n::tr(self.lang, Key::ToastOutputDevice)),
                None => no_device(self.lang),
            })];
        };
        if !snapshot.switching_available {
            return vec![Effect::Toast(switching_off(self.lang))];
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
                    None => return vec![Effect::Toast(no_device(self.lang))],
                }
            }
        };

        let name = snapshot.endpoint_name(&id).map_or_else(
            || i18n::tr(self.lang, Key::ToastOutputDevice).to_owned(),
            |name| name.to_string(),
        );
        if !snapshot.is_present(&id) {
            return vec![Effect::Toast(unavailable(self.lang, &name))];
        }
        // With nothing pending, a device that already has every role needs
        // no switch. With a switch pending the snapshot may be about to
        // change, so the choice is sent whatever it shows.
        if self.pending.is_none() && snapshot.roles_on(&id) {
            return vec![Effect::Toast(switched(self.lang, &name))];
        }

        // Followed before the command leaves, replacing any earlier switch.
        self.pending = Some(Pending {
            target: id.clone(),
            name,
            requested: now,
            sequence: snapshot.role_sequence,
            before: snapshot.role_defaults.clone(),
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
            Some(snapshot) if snapshot.roles_on(&pending.target) => {
                switched(self.lang, &pending.name)
            }
            Some(snapshot) if some_role_moved(snapshot, &pending) => {
                partly_switched(self.lang, &pending.name)
            }
            _ => failed(self.lang),
        };
        vec![Effect::Toast(content)]
    }
}

/// Whether at least one configured role moved to the target during the
/// request: it is there now and was not when the request was made.
fn some_role_moved(snapshot: &Snapshot, pending: &Pending) -> bool {
    let roles = snapshot.switch_roles;
    let target = Some(&pending.target);
    [
        (roles.console, Role::Console),
        (roles.multimedia, Role::Multimedia),
        (roles.communications, Role::Communications),
    ]
    .into_iter()
    .any(|(selected, role)| {
        selected && snapshot.role_defaults.get(role) == target && pending.before.get(role) != target
    })
}

// ---------------------------------------------------------------- toasts

fn toast(caption: &str, title: &str, tone: Tone) -> ToastContent {
    ToastContent {
        caption: caption.to_owned(),
        title: title.to_owned(),
        tone,
    }
}

fn switched(lang: Lang, name: &str) -> ToastContent {
    toast(i18n::tr(lang, Key::ToastOutputDevice), name, Tone::Switched)
}

/// Some roles moved and others did not: the device plays some things now.
fn partly_switched(lang: Lang, name: &str) -> ToastContent {
    toast(i18n::tr(lang, Key::ToastPartlySwitched), name, Tone::Note)
}

/// Nothing moved. The device is not named: the switch never reached it.
fn failed(lang: Lang) -> ToastContent {
    toast(
        i18n::tr(lang, Key::ToastCouldNotSwitch),
        i18n::tr(lang, Key::ToastOutputUnchanged),
        Tone::Unavailable,
    )
}

fn unavailable(lang: Lang, name: &str) -> ToastContent {
    toast(
        i18n::tr(lang, Key::DeviceNotConnected),
        name,
        Tone::Unavailable,
    )
}

pub(crate) fn switching_off(lang: Lang) -> ToastContent {
    toast(
        i18n::tr(lang, Key::ProfileOnlyMode),
        i18n::tr(lang, Key::SwitchingUnavailable),
        Tone::Note,
    )
}

fn no_device(lang: Lang) -> ToastContent {
    toast(
        i18n::tr(lang, Key::ToastOutputDevice),
        i18n::tr(lang, Key::ToastNoDeviceConnected),
        Tone::Note,
    )
}

/// Says what a device priority rule did: which device it made the default,
/// or that it stood aside because the default kept changing.
pub(crate) fn priority_toast(lang: Lang, event: &PriorityEvent) -> ToastContent {
    match event {
        PriorityEvent::Switched { flow, name, .. } => {
            let caption = match flow {
                DataFlow::Render => Key::ToastOutputByPriority,
                DataFlow::Capture => Key::ToastInputByPriority,
            };
            toast(i18n::tr(lang, caption), name, Tone::Switched)
        }
        PriorityEvent::Paused { .. } => toast(
            i18n::tr(lang, Key::ToastPriorityPaused),
            i18n::tr(lang, Key::ToastDefaultKeptChanging),
            Tone::Note,
        ),
    }
}

/// Shows what a priority rule did once per event, as the snapshots
/// announce it. The first snapshot sets where counting starts, so nothing
/// done before the interface was there is shown late.
#[derive(Debug, Default)]
pub(crate) struct PriorityTracker {
    seen: Option<u64>,
}

impl PriorityTracker {
    /// The toast `snapshot` calls for, if it brings a new event, worded in
    /// `lang`.
    pub(crate) fn snapshot(&mut self, snapshot: &Snapshot, lang: Lang) -> Option<ToastContent> {
        let sequence = snapshot.priority.sequence;
        let seen = self.seen.replace(sequence)?;
        if sequence <= seen {
            return None;
        }
        snapshot
            .priority
            .last_event
            .as_ref()
            .map(|event| priority_toast(lang, event))
    }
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
    /// unplugged Z. `sequence` counts the role changes Windows has reported
    /// so far.
    fn snapshot(default: &str, sequence: u64) -> Snapshot {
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
            capture_endpoints: Arc::from(Vec::new()),
            capture_default: None,
            capture_role_defaults: Default::default(),
            role_sequence: sequence,
            switch_roles: RoleSet::all(),
            live_sessions: Arc::from(Vec::new()),
            saved: Arc::from(Vec::new()),
            switching_available: true,
            routes: Arc::from(Vec::new()),
            routing_available: false,
            prune_after_days: 90,
            stored_entries: Arc::from(Vec::new()),
            stored_devices: 0,
            imported_settings: None,
            settings_sequence: 0,
            priority: Default::default(),
            revision: sequence * 10,
        }
    }

    /// The same state after a change that is not about roles — a volume
    /// moving, say.
    fn unrelated(previous: &Snapshot) -> Snapshot {
        let mut next = previous.clone();
        next.revision += 1;
        next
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

    #[test]
    fn a_priority_switch_is_toasted_once_and_nothing_from_before_the_interface() {
        use resonance_core::messages::PrioritySnapshot;
        let with = |sequence, event| {
            let mut snapshot = crate::test_support::empty_snapshot();
            snapshot.priority = Arc::new(PrioritySnapshot {
                last_event: event,
                sequence,
                ..PrioritySnapshot::default()
            });
            snapshot
        };
        let switched = |flow| PriorityEvent::Switched {
            flow,
            endpoint: Arc::from("b"),
            name: Arc::from("Headphones (WH-1000XM4)"),
        };
        let mut tracker = PriorityTracker::default();
        assert_eq!(
            tracker.snapshot(&with(2, Some(switched(DataFlow::Render))), Lang::En),
            None
        );
        assert_eq!(
            tracker.snapshot(&with(2, Some(switched(DataFlow::Render))), Lang::En),
            None
        );

        let toast = tracker
            .snapshot(&with(3, Some(switched(DataFlow::Capture))), Lang::En)
            .expect("a new switch");
        assert_eq!(toast.caption, "Input device, by priority");
        assert_eq!(toast.title, "Headphones (WH-1000XM4)");
        assert_eq!(toast.tone, Tone::Switched);
        assert_eq!(
            tracker.snapshot(&with(3, Some(switched(DataFlow::Capture))), Lang::En),
            None
        );

        let paused = tracker
            .snapshot(
                &with(
                    4,
                    Some(PriorityEvent::Paused {
                        flow: DataFlow::Render,
                    }),
                ),
                Lang::En,
            )
            .expect("a pause");
        assert_eq!(paused.tone, Tone::Note);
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

    /// A → B → A: the second press asks for A while the snapshot still
    /// shows A from before. A volume change showing that old A must not
    /// announce success; only a role change reported after the request can.
    #[test]
    fn an_old_default_still_showing_confirms_nothing() {
        let start = Instant::now();
        let first = snapshot("a", 1);
        let mut s = switcher(first.clone());
        assert_eq!(s.press(&ShortcutAction::CycleDevice, start), switch("b"));
        assert_eq!(s.press(&ShortcutAction::CycleDevice, start), switch("c"));
        assert_eq!(s.press(&to("a"), start), switch("a"));

        assert!(s.snapshot(unrelated(&first), start).is_empty());
        assert!(s.deadline().is_some(), "still pending");

        let confirmed = s.snapshot(snapshot("a", 2), start);
        assert_eq!(toast_title(&confirmed), Some("A"));
    }

    /// B already had calls before the request; Windows refused to move
    /// anything else. Nothing moved, so the switch failed.
    #[test]
    fn a_role_that_was_already_there_is_not_a_partial_success() {
        let start = Instant::now();
        let mut before = snapshot("a", 1);
        before
            .role_defaults
            .set(Role::Communications, Some(Arc::from("b")));
        let mut s = switcher(before.clone());
        assert_eq!(s.press(&to("b"), start), switch("b"));

        let effects = s.tick(start + CONFIRM_TIMEOUT);
        assert_eq!(effects, vec![Effect::Toast(failed(Lang::En))]);
    }

    /// The switch to B was refused and its deadline passed; a cycle press
    /// handled at that moment settles B first and moves on from A, not B.
    #[test]
    fn an_expired_switch_is_settled_before_the_next_press() {
        let start = Instant::now();
        let mut s = switcher(snapshot("a", 1));
        assert_eq!(s.press(&ShortcutAction::CycleDevice, start), switch("b"));

        let effects = s.press(&ShortcutAction::CycleDevice, start + CONFIRM_TIMEOUT);
        assert_eq!(
            effects,
            vec![
                Effect::Toast(failed(Lang::En)),
                Effect::Switch(Arc::from("b"))
            ]
        );
    }

    #[test]
    fn a_switch_nothing_confirms_fails_without_naming_the_device() {
        let start = Instant::now();
        let mut s = switcher(snapshot("a", 1));
        s.press(&to("b"), start);

        assert!(s.tick(start + Duration::from_millis(100)).is_empty());
        let late = start + CONFIRM_TIMEOUT;
        let effects = s.tick(late);
        assert_eq!(effects, vec![Effect::Toast(failed(Lang::En))]);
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
        assert_eq!(effects, vec![Effect::Toast(partly_switched(Lang::En, "B"))]);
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
        assert_eq!(effects, vec![Effect::Toast(unavailable(Lang::En, "Z"))]);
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
                vec![Effect::Toast(switching_off(Lang::En))]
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
            vec![Effect::Toast(no_device(Lang::En))]
        );

        let mut s = Switcher::new(Arc::new(Mutex::new(None)));
        assert_eq!(
            s.press(&ShortcutAction::CycleDevice, Instant::now()),
            vec![Effect::Toast(no_device(Lang::En))]
        );
    }
}
