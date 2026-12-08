//! On-disk state model persisted to `%APPDATA%\Resonance\profiles.json`.
//!
//! `ProfileStore` is the authoritative shape persisted to
//! `%APPDATA%\Resonance\profiles.json`. This module only defines the data
//! and its (de)serialization; the reducer that mutates a live `ProfileStore`
//! from `AudioEvent`/`UiCommand` traffic is a separate piece of work.
//!
//! Two fields in the spec shape use types that `serde` cannot derive for
//! automatically, so this module supplies small `serde(with = "...")` shim
//! modules rather than deviating from the field types themselves:
//!
//! - `SystemTime` (`last_seen`, `updated_at`): `serde` has no built-in
//!   `Serialize`/`Deserialize` for `std::time::SystemTime` (its in-memory
//!   representation is platform-specific), so [`unix_time`] encodes it as
//!   whole seconds + nanoseconds since the Unix epoch.
//! - `RoleSet` (`Settings::switch_roles`): defined in `resonance-core` and
//!   does not derive `Serialize`/`Deserialize` there (this crate must not
//!   modify `resonance-core`), so [`role_set`] encodes it as its three
//!   public `bool` fields.
//! - `HotkeyConfig` (`Settings::hotkey`): also defined in `resonance-core`
//!   without deriving `Serialize`/`Deserialize`, so [`hotkey_config`] encodes
//!   it as its five public fields, the same way [`role_set`] does for
//!   `RoleSet`.
//! - `ThemeMode` (`Settings::theme_mode`): likewise defined in
//!   `resonance-core`, so [`theme_mode`] encodes it as a lower-case string.
//! - `ThemeId` (`Settings::theme_id`) and `AccentId`
//!   (`Settings::accent_override`): the same again, encoded as lower-case
//!   names by [`theme_id`] and [`accent_override`].
//! - `Language` (`Settings::language`): encoded as `"system"` or a language
//!   code (`"en"`, `"tr"`, ...) by [`language`].
//! - `DataFlow` (`EndpointProfile::flow`): encoded as `"render"` or
//!   `"capture"` by [`data_flow`].
//! - `DeviceHotkey` (`Settings::device_hotkeys`) and the optional
//!   `Settings::cycle_hotkey`: built from `HotkeyConfig`, so [`device_hotkeys`]
//!   and [`cycle_hotkey`] reuse the [`hotkey_config`] shape.
//! - `DevicePriority` (`Settings::device_priority`) is this crate's own type
//!   and derives its shape; [`lenient`] reads it one device at a time.
//!
//! The per-application rules follow the same rule as `Settings`: a rule that
//! cannot be read is dropped on its own and never rejects the document.

use resonance_core::messages::{
    AccentId, DataFlow, DeviceHotkey, EndpointId, HotkeyConfig, Language, ProcessKey, RoleSet,
    ShortcutSet, ThemeId, ThemeMode,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::SystemTime;

/// The schema version this build writes.
///
/// 2: a saved entry's `updated_at` is when its application was last seen
/// playing on the device or its level last set. A store of version 1 only
/// knew the latter; it is brought forward when it is loaded (see
/// `StateManager::from_store`).
///
/// 3: recording devices are remembered too. Each device carries its flow
/// (`EndpointProfile::flow`), and recording devices are written under a key
/// of their own, `capture_endpoints`, which an older release does not know
/// and drops rather than reading a microphone as an output. A store of
/// version 2 or older only ever held playback devices, and its devices read
/// as such.
///
/// The device priority lists (`Settings::device_priority`) did not need a new
/// version: they are one more settings key, read leniently, which a document
/// without it reads as both lists off and empty, and which an older release
/// simply does not read. The same holds for the update check
/// (`Settings::check_for_updates` and the two keys that record what it did).
pub const SCHEMA_VERSION: u32 = 3;

/// The first schema version whose entry times mean "last seen".
pub const SEEN_SCHEMA_VERSION: u32 = 2;

/// Authoritative on-disk state, persisted as a whole on every write.
///
/// In memory every device is in `endpoints`, tagged with its flow. On disk
/// the playback devices stay under `endpoints`, where every release has
/// read them, and the recording devices go under `capture_endpoints` (see
/// [`StoreFile`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "StoreFile", into = "StoreFile")]
pub struct ProfileStore {
    /// Schema version; migrations are keyed off this. Current:
    /// [`SCHEMA_VERSION`].
    pub schema_version: u32,
    pub endpoints: HashMap<EndpointId, EndpointProfile>,
    /// A settings object that is missing or not an object at all falls back
    /// to the defaults instead of rejecting the profiles stored beside it.
    #[serde(default, deserialize_with = "lenient::settings")]
    pub settings: Settings,
    /// Rules that belong to an application rather than to one device: where
    /// it plays. Keyed like the session entries; a `pid:` key is never kept.
    #[serde(default, deserialize_with = "lenient::apps")]
    pub apps: HashMap<ProcessKey, AppRules>,
}

/// The shape a [`ProfileStore`] is written in.
#[derive(Serialize, Deserialize)]
struct StoreFile {
    schema_version: u32,
    /// Playback devices. One stored here keeps the flow it says it has (a
    /// document without flows holds playback devices only).
    endpoints: HashMap<EndpointId, EndpointProfile>,
    /// Recording devices, each read as one whatever it says. Absent from
    /// documents written before recording devices, and when there are none;
    /// anything but an object of devices reads as none.
    #[serde(
        default,
        skip_serializing_if = "HashMap::is_empty",
        deserialize_with = "lenient::devices"
    )]
    capture_endpoints: HashMap<EndpointId, EndpointProfile>,
    #[serde(default, deserialize_with = "lenient::settings")]
    settings: Settings,
    #[serde(default, deserialize_with = "lenient::apps")]
    apps: HashMap<ProcessKey, AppRules>,
}

impl From<StoreFile> for ProfileStore {
    fn from(file: StoreFile) -> Self {
        let mut endpoints = file.endpoints;
        for (id, mut profile) in file.capture_endpoints {
            // A device listed under both keys (only a hand-merged document
            // can do that) keeps its playback record and the levels in it;
            // the recording one holds nothing worth more.
            if endpoints.contains_key(&id) {
                continue;
            }
            profile.flow = DataFlow::Capture;
            profile.sessions.clear();
            endpoints.insert(id, profile);
        }
        Self {
            schema_version: file.schema_version,
            endpoints,
            settings: file.settings,
            apps: file.apps,
        }
    }
}

impl From<ProfileStore> for StoreFile {
    fn from(store: ProfileStore) -> Self {
        let (capture_endpoints, endpoints) = store
            .endpoints
            .into_iter()
            .partition(|(_, profile)| profile.flow == DataFlow::Capture);
        Self {
            schema_version: store.schema_version,
            endpoints,
            capture_endpoints,
            settings: store.settings,
            apps: store.apps,
        }
    }
}

impl Default for ProfileStore {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            endpoints: HashMap::new(),
            settings: Settings::default(),
            apps: HashMap::new(),
        }
    }
}

/// An application's device-independent rules.
///
/// The preferred output lives here rather than in a [`SessionEntry`]: an
/// entry is kept per device, and an application can only play on one output,
/// so a copy per device could only ever disagree with itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppRules {
    /// The output the application plays on, or `None` to follow the default.
    #[serde(default, deserialize_with = "lenient::preferred_endpoint")]
    pub preferred_endpoint: Option<EndpointId>,
    /// The preference was cleared while the application was not playing, so
    /// Windows still holds the old output for it. Cleared the next time one
    /// of its sessions appears.
    #[serde(default, deserialize_with = "lenient::flag")]
    pub clear_pending: bool,
}

impl AppRules {
    /// Whether the rules say anything at all; an empty entry is not kept.
    pub fn is_empty(&self) -> bool {
        self.preferred_endpoint.is_none() && !self.clear_pending
    }
}

/// What is remembered of one device: its name, when it was last seen, and
/// the level of each application on it.
///
/// The map key is the endpoint id; Windows gives a playback device and a
/// recording device different ids even when they are one physical headset.
/// `flow` records which of the two the device is, so a device that is not
/// present can still be told apart. A recording device never holds a level:
/// Windows ties a capture session's level to the device's own (ADR-0007).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndpointProfile {
    /// Display only; the endpoint id is the map key.
    pub friendly_name: String,
    /// Playback or recording. Absent from documents written before recording
    /// devices were supported, which only ever held playback devices; read
    /// leniently, so anything but `"capture"` is playback.
    #[serde(
        default,
        serialize_with = "data_flow::serialize",
        deserialize_with = "lenient::flow"
    )]
    pub flow: DataFlow,
    #[serde(with = "unix_time")]
    pub last_seen: SystemTime,
    pub sessions: HashMap<ProcessKey, SessionEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SessionEntry {
    /// 0.0..=1.0
    pub volume: f32,
    pub muted: bool,
    #[serde(with = "unix_time")]
    pub updated_at: SystemTime,
    /// Hold this level: a change made outside Resonance is put back. Absent
    /// in documents written before the lock existed, and read leniently.
    #[serde(default, deserialize_with = "lenient::flag")]
    pub locked: bool,
}

/// Every field of [`Settings`] carries a serde default so that a stored
/// document written by an older build — one that predates a field being added
/// — still deserializes instead of failing the *whole* document with a
/// "missing field" error. That failure mode is not local to the settings
/// object: `Settings` is nested inside [`ProfileStore`], so one unknown-to-the-
/// old-file field would reject the user's entire saved profile set and hand the
/// caller an empty store, which a subsequent save would then write over the
/// real data. Missing keys must therefore degrade to the same values
/// `Settings::default()` produces — not to the field type's zero value, which
/// for `overlay_opacity` would be a nearly invisible overlay, for
/// `prune_after_days` would prune everything immediately, and for
/// `switch_roles` would silently switch no roles at all.
///
/// The same holds for a key that is present but unusable — `null`, a value
/// of the wrong type, or one this build does not recognise: every field is
/// read through [`lenient`], which takes any JSON value and falls back to the
/// field's product default instead of failing the document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(
        default = "default_switch_roles",
        serialize_with = "role_set::serialize",
        deserialize_with = "lenient::switch_roles"
    )]
    pub switch_roles: RoleSet,
    #[serde(default, deserialize_with = "lenient::position")]
    pub overlay_position: Option<(f32, f32)>,
    #[serde(
        default = "default_overlay_opacity",
        deserialize_with = "lenient::overlay_opacity"
    )]
    pub overlay_opacity: f32,
    #[serde(default, deserialize_with = "lenient::autostart")]
    pub autostart: bool,
    /// Drop entries not seen for N days (default 90), kept within
    /// `PRUNE_DAYS_MIN..=PRUNE_DAYS_MAX`; zero turns the cleanup off.
    #[serde(
        default = "default_prune_after_days",
        deserialize_with = "lenient::prune_after_days"
    )]
    pub prune_after_days: u32,
    #[serde(
        default,
        serialize_with = "hotkey_config::serialize",
        deserialize_with = "lenient::hotkey"
    )]
    pub hotkey: HotkeyConfig,
    /// The "next device" shortcut, or `None` (default) for none.
    #[serde(
        default,
        serialize_with = "cycle_hotkey::serialize",
        deserialize_with = "lenient::cycle_hotkey"
    )]
    pub cycle_hotkey: Option<HotkeyConfig>,
    /// One shortcut per output device that has one (default: none). Read one
    /// entry at a time: an entry that cannot be read is dropped and the rest
    /// are kept.
    #[serde(
        default,
        serialize_with = "device_hotkeys::serialize",
        deserialize_with = "lenient::device_hotkeys"
    )]
    pub device_hotkeys: Vec<DeviceHotkey>,
    /// Whether the corner widget is on screen (default `true`).
    #[serde(
        default = "default_widget_visible",
        deserialize_with = "lenient::widget_visible"
    )]
    pub widget_visible: bool,
    /// Where the user dragged the corner widget, or `None` to let it dock to
    /// its default corner. Same shape and same absent-key handling as
    /// `overlay_position`: `Option` already deserializes a missing key as
    /// `None`, which is the product default here.
    #[serde(default, deserialize_with = "lenient::position")]
    pub widget_position: Option<(f32, f32)>,
    /// Light, dark, or following Windows (default). `ThemeMode::default()` is
    /// already the product default, so a bare `#[serde(default)]` is correct
    /// here: a document written before this key existed follows the system.
    #[serde(
        default,
        serialize_with = "theme_mode::serialize",
        deserialize_with = "lenient::theme_mode"
    )]
    pub theme_mode: ThemeMode,
    /// The colour preset (default Violet). `ThemeId::default()` is the
    /// product default, so a document without this key keeps the look it
    /// had before presets existed.
    #[serde(
        default,
        serialize_with = "theme_id::serialize",
        deserialize_with = "lenient::theme_id"
    )]
    pub theme_id: ThemeId,
    /// An accent that replaces the preset's own, or `None` (default) to keep
    /// it.
    #[serde(
        default,
        serialize_with = "accent_override::serialize",
        deserialize_with = "lenient::accent_override"
    )]
    pub accent_override: Option<AccentId>,
    /// The language the interface is shown in (default: the Windows display
    /// language). A document written before this key existed, or one naming
    /// a language this build does not know, follows the system.
    #[serde(
        default,
        serialize_with = "language::serialize",
        deserialize_with = "lenient::language"
    )]
    pub language: Language,
    /// Set on settings read from an import whose settings name no language
    /// it can read, as every export from before the setting: importing them
    /// keeps the language in use rather than falling back to the system's.
    /// Never stored, and no part of what the settings are: two settings
    /// that differ only here are equal.
    #[serde(skip)]
    pub language_missing: ReadingNote,
    /// The device priority rules, one per flow (default: both off and
    /// empty). Read one device at a time, like the device shortcuts.
    #[serde(default, deserialize_with = "lenient::device_priority")]
    pub device_priority: DevicePriority,
    /// Whether Resonance asks GitHub, at most once a day at startup, whether
    /// a newer release exists (default off). Opt-in: a document written
    /// before this key existed, or one holding anything but a boolean,
    /// reads as off.
    #[serde(default, deserialize_with = "lenient::flag")]
    pub check_for_updates: bool,
    /// When an update check last got an answer from GitHub, in whole seconds
    /// since the Unix epoch, or `None` (default) if none has. Belongs to this
    /// machine: an export leaves it out and an import never brings it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient::unix_seconds"
    )]
    pub last_update_check: Option<u64>,
    /// The newest release an update check has found, or `None` (default):
    /// a release is announced once, and still shown as available after a
    /// restart. Belongs to this machine, like `last_update_check`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient::version_text"
    )]
    pub known_update: Option<String>,
}

/// Something noted about how a value was read, not part of the value: it
/// compares equal to every other note.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadingNote(pub bool);

impl PartialEq for ReadingNote {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// A device in a priority list: its id, and the name it last had, so a
/// device that is not connected — or was only ever seen on another machine,
/// for a list that came with an import — can still be named.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriorityEntry {
    pub id: EndpointId,
    #[serde(default)]
    pub name: String,
}

/// One flow's priority rule: whether it is on, and the devices it prefers,
/// most wanted first. At most
/// [`MAX_PRIORITY_DEVICES`](resonance_core::messages::MAX_PRIORITY_DEVICES),
/// each once.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriorityList {
    #[serde(default, deserialize_with = "lenient::flag")]
    pub enabled: bool,
    #[serde(default, deserialize_with = "lenient::priority_entries")]
    pub devices: Vec<PriorityEntry>,
}

impl PriorityList {
    /// Whether `id` is in the list.
    pub fn contains(&self, id: &EndpointId) -> bool {
        self.devices.iter().any(|entry| &entry.id == id)
    }
}

/// The two priority rules: the default output's and the default input's.
/// Each is off until the user turns it on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePriority {
    #[serde(default, deserialize_with = "lenient::priority_list")]
    pub outputs: PriorityList,
    #[serde(default, deserialize_with = "lenient::priority_list")]
    pub inputs: PriorityList,
}

impl DevicePriority {
    pub fn list(&self, flow: DataFlow) -> &PriorityList {
        match flow {
            DataFlow::Render => &self.outputs,
            DataFlow::Capture => &self.inputs,
        }
    }

    pub fn list_mut(&mut self, flow: DataFlow) -> &mut PriorityList {
        match flow {
            DataFlow::Render => &mut self.outputs,
            DataFlow::Capture => &mut self.inputs,
        }
    }

    /// Whether `id` is in either list.
    pub fn contains(&self, id: &EndpointId) -> bool {
        self.outputs.contains(id) || self.inputs.contains(id)
    }
}

/// Matches `Settings::default()`. `RoleSet` derives `Default`, but that
/// derive yields all-`false` (switch no roles), whereas the product default is
/// `RoleSet::all()` — so a bare `#[serde(default)]` on that field would be
/// silently wrong rather than a compile error.
fn default_switch_roles() -> RoleSet {
    RoleSet::all()
}

/// Matches `Settings::default()`; `f32::default()` is `0.0`, a fully
/// transparent overlay.
fn default_overlay_opacity() -> f32 {
    0.9
}

/// Matches `Settings::default()`; `u32::default()` is `0`, which would treat
/// every stored entry as immediately prunable.
fn default_prune_after_days() -> u32 {
    90
}

/// Matches `Settings::default()`; `bool::default()` is `false`, which would
/// turn the widget off for every document written before this key existed —
/// the opposite of the product default, and invisible rather than noisy.
fn default_widget_visible() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            switch_roles: RoleSet::all(),
            overlay_position: None,
            overlay_opacity: 0.9,
            autostart: false,
            prune_after_days: 90,
            hotkey: HotkeyConfig::default(),
            cycle_hotkey: None,
            device_hotkeys: Vec::new(),
            widget_visible: true,
            widget_position: None,
            theme_mode: ThemeMode::System,
            theme_id: ThemeId::Violet,
            accent_override: None,
            language: Language::System,
            language_missing: ReadingNote(false),
            device_priority: DevicePriority::default(),
            check_for_updates: false,
            last_update_check: None,
            known_update: None,
        }
    }
}

impl Settings {
    /// Every global shortcut, as one value the conflict rules apply to.
    pub fn shortcuts(&self) -> ShortcutSet {
        ShortcutSet {
            open_panel: self.hotkey,
            cycle: self.cycle_hotkey,
            devices: self.device_hotkeys.clone(),
        }
    }

    /// Stores every global shortcut from `shortcuts`.
    pub fn set_shortcuts(&mut self, shortcuts: ShortcutSet) {
        self.hotkey = shortcuts.open_panel;
        self.cycle_hotkey = shortcuts.cycle;
        self.device_hotkeys = shortcuts.devices;
    }

    /// The settings as an export carries them: without what belongs to
    /// this machine alone (when the update check last ran, and the release
    /// it last found).
    pub fn portable(&self) -> Settings {
        Settings {
            last_update_check: None,
            known_update: None,
            ..self.clone()
        }
    }

    /// `self`, with what belongs to this machine alone taken from `local`
    /// instead: what an import puts into effect.
    pub fn keeping_local(self, local: &Settings) -> Settings {
        Settings {
            last_update_check: local.last_update_check,
            known_update: local.known_update.clone(),
            ..self
        }
    }
}

/// The longest version text kept for `Settings::known_update`; a
/// release's version is far shorter.
pub const MAX_VERSION_TEXT: usize = 64;

/// `SystemTime` <-> Unix epoch (seconds + nanoseconds) for serde.
///
/// A `SystemTime` earlier than `UNIX_EPOCH` (not expected in practice for
/// `last_seen`/`updated_at`) clamps to the epoch on serialize rather than
/// erroring, so a corrupt/adversarial clock never turns into a save failure.
mod unix_time {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[derive(Serialize, Deserialize)]
    struct UnixTime {
        secs: u64,
        nanos: u32,
    }

    pub fn serialize<S>(time: &SystemTime, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let duration = time.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
        UnixTime {
            secs: duration.as_secs(),
            nanos: duration.subsec_nanos(),
        }
        .serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<SystemTime, D::Error>
    where
        D: Deserializer<'de>,
    {
        let UnixTime { secs, nanos } = UnixTime::deserialize(deserializer)?;
        Ok(UNIX_EPOCH + Duration::new(secs, nanos))
    }
}

/// `RoleSet` <-> its three public `bool` fields for serde.
///
/// `resonance_core::messages::RoleSet` does not derive `Serialize`/
/// `Deserialize` (and this crate must not add that to `resonance-core`), so
/// this shim reads/writes its fields directly instead.
mod role_set {
    use resonance_core::messages::RoleSet;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct RoleSetShadow {
        console: bool,
        multimedia: bool,
        communications: bool,
    }

    pub fn serialize<S>(roles: &RoleSet, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        RoleSetShadow {
            console: roles.console,
            multimedia: roles.multimedia,
            communications: roles.communications,
        }
        .serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<RoleSet, D::Error>
    where
        D: Deserializer<'de>,
    {
        let shadow = RoleSetShadow::deserialize(deserializer)?;
        Ok(RoleSet {
            console: shadow.console,
            multimedia: shadow.multimedia,
            communications: shadow.communications,
        })
    }
}

/// `DataFlow` <-> `"render"` or `"capture"` for serde.
mod data_flow {
    use resonance_core::messages::DataFlow;
    use serde::Serializer;

    pub(super) fn name(flow: DataFlow) -> &'static str {
        match flow {
            DataFlow::Render => "render",
            DataFlow::Capture => "capture",
        }
    }

    pub fn serialize<S>(flow: &DataFlow, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(name(*flow))
    }
}

/// `HotkeyConfig` <-> its five public fields for serde.
///
/// `resonance_core::messages::HotkeyConfig` does not derive `Serialize`/
/// `Deserialize` (and this crate must not add that to `resonance-core`), so
/// this shim reads/writes its fields directly instead.
mod hotkey_config {
    use resonance_core::messages::HotkeyConfig;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    pub(super) struct HotkeyConfigShadow {
        ctrl: bool,
        alt: bool,
        shift: bool,
        win: bool,
        key: u32,
    }

    impl From<HotkeyConfig> for HotkeyConfigShadow {
        fn from(hotkey: HotkeyConfig) -> Self {
            Self {
                ctrl: hotkey.ctrl,
                alt: hotkey.alt,
                shift: hotkey.shift,
                win: hotkey.win,
                key: hotkey.key,
            }
        }
    }

    impl From<HotkeyConfigShadow> for HotkeyConfig {
        fn from(shadow: HotkeyConfigShadow) -> Self {
            Self {
                ctrl: shadow.ctrl,
                alt: shadow.alt,
                shift: shadow.shift,
                win: shadow.win,
                key: shadow.key,
            }
        }
    }

    pub fn serialize<S>(hotkey: &HotkeyConfig, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        HotkeyConfigShadow::from(*hotkey).serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<HotkeyConfig, D::Error>
    where
        D: Deserializer<'de>,
    {
        HotkeyConfigShadow::deserialize(deserializer).map(HotkeyConfig::from)
    }
}

/// `Option<HotkeyConfig>` <-> `null` or the [`hotkey_config`] shape.
mod cycle_hotkey {
    use super::hotkey_config::HotkeyConfigShadow;
    use resonance_core::messages::HotkeyConfig;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S>(hotkey: &Option<HotkeyConfig>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        hotkey.map(HotkeyConfigShadow::from).serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<HotkeyConfig>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Option::<HotkeyConfigShadow>::deserialize(deserializer).map(|shadow| shadow.map(Into::into))
    }
}

/// `Vec<DeviceHotkey>` <-> a list of `{ "endpoint_id", "hotkey" }` objects.
mod device_hotkeys {
    use super::hotkey_config::HotkeyConfigShadow;
    use resonance_core::messages::{DeviceHotkey, EndpointId};
    use serde::{Deserialize, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    pub(super) struct DeviceHotkeyShadow {
        endpoint_id: EndpointId,
        hotkey: HotkeyConfigShadow,
    }

    impl From<DeviceHotkeyShadow> for DeviceHotkey {
        fn from(shadow: DeviceHotkeyShadow) -> Self {
            Self {
                endpoint_id: shadow.endpoint_id,
                hotkey: shadow.hotkey.into(),
            }
        }
    }

    pub fn serialize<S>(devices: &[DeviceHotkey], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        devices
            .iter()
            .map(|device| DeviceHotkeyShadow {
                endpoint_id: device.endpoint_id.clone(),
                hotkey: device.hotkey.into(),
            })
            .collect::<Vec<_>>()
            .serialize(serializer)
    }
}

/// `ThemeMode` <-> a lower-case string for serde.
///
/// An unrecognised value — one written by a later build that added a mode
/// this one does not know — falls back to following the system rather than
/// failing the document: a colour preference is never worth rejecting the
/// saved profiles it is stored next to.
mod theme_mode {
    use resonance_core::messages::ThemeMode;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(mode: &ThemeMode, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(match mode {
            ThemeMode::System => "system",
            ThemeMode::Light => "light",
            ThemeMode::Dark => "dark",
        })
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<ThemeMode, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(match value.as_str() {
            "light" => ThemeMode::Light,
            "dark" => ThemeMode::Dark,
            _ => ThemeMode::System,
        })
    }
}

/// `ThemeId` <-> its lower-case name for serde.
///
/// A preset this build does not know — written by a later one — falls back
/// to the default preset, for the same reason as [`theme_mode`].
mod theme_id {
    use resonance_core::messages::ThemeId;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn name(theme: ThemeId) -> &'static str {
        match theme {
            ThemeId::Violet => "violet",
            ThemeId::Midnight => "midnight",
            ThemeId::Graphite => "graphite",
            ThemeId::Sakura => "sakura",
            ThemeId::Ember => "ember",
            ThemeId::Forest => "forest",
        }
    }

    pub fn serialize<S>(theme: &ThemeId, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(name(*theme))
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<ThemeId, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(ThemeId::ALL
            .into_iter()
            .find(|theme| name(*theme) == value)
            .unwrap_or_default())
    }
}

/// `Option<AccentId>` <-> a lower-case name, or `null` for the theme's own
/// accent.
///
/// A name this build does not recognise — an accent added by a later build —
/// falls back to the theme's own accent; a value of the wrong type is caught
/// by [`lenient`].
mod accent_override {
    use resonance_core::messages::AccentId;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn name(accent: AccentId) -> &'static str {
        match accent {
            AccentId::Violet => "violet",
            AccentId::Cyan => "cyan",
            AccentId::Mint => "mint",
            AccentId::Orange => "orange",
            AccentId::Rose => "rose",
            AccentId::Gold => "gold",
            AccentId::Sky => "sky",
        }
    }

    pub fn serialize<S>(accent: &Option<AccentId>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match accent {
            Some(accent) => serializer.serialize_some(name(*accent)),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<AccentId>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Option::<String>::deserialize(deserializer)?;
        Ok(value.and_then(|value| {
            AccentId::ALL
                .into_iter()
                .find(|accent| name(*accent) == value)
        }))
    }
}

/// `Language` <-> `"system"` or a lower-case language code.
///
/// A code this build does not recognise — a language added by a later build —
/// falls back to following the system; a value of the wrong type is caught by
/// [`lenient`].
pub(crate) mod language {
    use resonance_core::messages::Language;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn code(language: Language) -> &'static str {
        match language {
            Language::System => "system",
            Language::English => "en",
            Language::Turkish => "tr",
            Language::German => "de",
            Language::French => "fr",
            Language::Spanish => "es",
        }
    }

    pub fn serialize<S>(language: &Language, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(code(*language))
    }

    /// The language a stored code names, if this build knows it.
    pub(crate) fn from_code(value: &str) -> Option<Language> {
        Language::ALL
            .into_iter()
            .find(|language| code(*language) == value)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Language, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(Language::ALL
            .into_iter()
            .find(|language| code(*language) == value)
            .unwrap_or_default())
    }
}

/// Settings readers that never fail on a value that is present.
///
/// Each one reads whatever JSON value the key holds, then tries to make the
/// field from it; anything unusable — `null` where a value is expected, a
/// value of the wrong type, a number out of range — yields the field's
/// product default instead of an error. A malformed preference must never
/// cost the user the saved profiles stored beside it.
mod lenient {
    use resonance_core::messages::{
        clamp_prune_days, has_stable_identity, AccentId, DataFlow, DeviceHotkey, EndpointId,
        HotkeyConfig, Language, ProcessKey, RoleSet, ThemeId, ThemeMode, MAX_PRIORITY_DEVICES,
    };
    use serde::{Deserialize, Deserializer};
    use serde_json::Value;
    use std::collections::{HashMap, HashSet};

    /// Reads one value with `read`, or returns `fallback()` if it fails.
    fn read<'de, D, T>(
        deserializer: D,
        read: impl FnOnce(Value) -> Result<T, serde_json::Error>,
        fallback: impl FnOnce() -> T,
    ) -> Result<T, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        Ok(read(value).unwrap_or_else(|_| fallback()))
    }

    pub fn settings<'de, D: Deserializer<'de>>(d: D) -> Result<super::Settings, D::Error> {
        read(d, super::Settings::deserialize, super::Settings::default)
    }

    pub fn switch_roles<'de, D: Deserializer<'de>>(d: D) -> Result<RoleSet, D::Error> {
        read(d, super::role_set::deserialize, super::default_switch_roles)
    }

    pub fn position<'de, D: Deserializer<'de>>(d: D) -> Result<Option<(f32, f32)>, D::Error> {
        read(d, Option::<(f32, f32)>::deserialize, || None)
    }

    pub fn overlay_opacity<'de, D: Deserializer<'de>>(d: D) -> Result<f32, D::Error> {
        read(d, f32::deserialize, super::default_overlay_opacity)
    }

    pub fn autostart<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
        read(d, bool::deserialize, || false)
    }

    /// A whole number of days, brought into bounds (zero, which turns the
    /// cleanup off, is kept); anything else reads as the default.
    pub fn prune_after_days<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
        let read_days = |value: Value| -> Result<u32, serde_json::Error> {
            let days = u64::deserialize(value)?;
            Ok(clamp_prune_days(u32::try_from(days).unwrap_or(u32::MAX)))
        };
        read(d, read_days, super::default_prune_after_days)
    }

    pub fn hotkey<'de, D: Deserializer<'de>>(d: D) -> Result<HotkeyConfig, D::Error> {
        read(d, super::hotkey_config::deserialize, HotkeyConfig::default)
    }

    pub fn cycle_hotkey<'de, D: Deserializer<'de>>(d: D) -> Result<Option<HotkeyConfig>, D::Error> {
        read(d, super::cycle_hotkey::deserialize, || None)
    }

    /// Anything but a list reads as no device shortcuts; inside a list, an
    /// entry that cannot be read is dropped on its own. An empty device id
    /// names nothing and is dropped too.
    pub fn device_hotkeys<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<DeviceHotkey>, D::Error> {
        let read_list = |value: Value| -> Result<Vec<DeviceHotkey>, serde_json::Error> {
            let entries = Vec::<Value>::deserialize(value)?;
            Ok(entries
                .into_iter()
                .filter_map(|entry| {
                    super::device_hotkeys::DeviceHotkeyShadow::deserialize(entry).ok()
                })
                .map(DeviceHotkey::from)
                .filter(|device| !device.endpoint_id.is_empty())
                .collect())
        };
        read(d, read_list, Vec::new)
    }

    pub fn widget_visible<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
        read(d, bool::deserialize, super::default_widget_visible)
    }

    pub fn theme_mode<'de, D: Deserializer<'de>>(d: D) -> Result<ThemeMode, D::Error> {
        read(d, super::theme_mode::deserialize, ThemeMode::default)
    }

    pub fn theme_id<'de, D: Deserializer<'de>>(d: D) -> Result<ThemeId, D::Error> {
        read(d, super::theme_id::deserialize, ThemeId::default)
    }

    pub fn accent_override<'de, D: Deserializer<'de>>(d: D) -> Result<Option<AccentId>, D::Error> {
        read(d, super::accent_override::deserialize, || None)
    }

    pub fn language<'de, D: Deserializer<'de>>(d: D) -> Result<Language, D::Error> {
        read(d, super::language::deserialize, Language::default)
    }

    /// Both priority rules. Anything but an object reads as both off and
    /// empty; serde would read a list positionally.
    pub fn device_priority<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<super::DevicePriority, D::Error> {
        let read_rules = |value: Value| -> Result<super::DevicePriority, serde_json::Error> {
            if !value.is_object() {
                return Ok(super::DevicePriority::default());
            }
            super::DevicePriority::deserialize(value)
        };
        read(d, read_rules, super::DevicePriority::default)
    }

    /// One flow's rule; anything but an object reads as off and empty.
    pub fn priority_list<'de, D: Deserializer<'de>>(d: D) -> Result<super::PriorityList, D::Error> {
        let read_list = |value: Value| -> Result<super::PriorityList, serde_json::Error> {
            if !value.is_object() {
                return Ok(super::PriorityList::default());
            }
            super::PriorityList::deserialize(value)
        };
        read(d, read_list, super::PriorityList::default)
    }

    /// A priority list's devices, in order. Anything but a list reads as
    /// none. Each entry is an object with an `id` and a `name`, or a bare
    /// id; one that names no device is dropped on its own, as is a repeat
    /// (the first place counts) and anything past
    /// [`MAX_PRIORITY_DEVICES`].
    pub fn priority_entries<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Vec<super::PriorityEntry>, D::Error> {
        let read_entry = |value: Value| -> Option<super::PriorityEntry> {
            let (id, name) = match value {
                Value::String(id) => (id, String::new()),
                Value::Object(mut entry) => {
                    let Some(Value::String(id)) = entry.remove("id") else {
                        return None;
                    };
                    let name = match entry.remove("name") {
                        Some(Value::String(name)) => name,
                        _ => String::new(),
                    };
                    (id, name)
                }
                _ => return None,
            };
            (!id.trim().is_empty()).then(|| super::PriorityEntry {
                id: EndpointId::from(id),
                name,
            })
        };
        let read_list = |value: Value| -> Result<Vec<super::PriorityEntry>, serde_json::Error> {
            let entries = Vec::<Value>::deserialize(value)?;
            let mut seen = HashSet::new();
            Ok(entries
                .into_iter()
                .filter_map(read_entry)
                .filter(|entry| seen.insert(entry.id.clone()))
                .take(MAX_PRIORITY_DEVICES)
                .collect())
        };
        read(d, read_list, Vec::new)
    }

    /// A map of devices; anything but an object reads as none, and a device
    /// that cannot be read is dropped on its own.
    pub fn devices<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<HashMap<EndpointId, super::EndpointProfile>, D::Error> {
        let read_map = |value: Value| -> Result<_, serde_json::Error> {
            let entries = HashMap::<EndpointId, Value>::deserialize(value)?;
            Ok(entries
                .into_iter()
                .filter_map(|(id, device)| {
                    super::EndpointProfile::deserialize(device)
                        .ok()
                        .map(|device| (id, device))
                })
                .collect())
        };
        read(d, read_map, HashMap::new)
    }

    /// A device's flow: `"capture"` is a recording device; anything else,
    /// a value of the wrong type included, reads as playback, which is what
    /// every device stored before the flow existed was.
    pub fn flow<'de, D: Deserializer<'de>>(d: D) -> Result<DataFlow, D::Error> {
        let read_flow = |value: Value| -> Result<DataFlow, serde_json::Error> {
            let name = String::deserialize(value)?;
            Ok(if name == super::data_flow::name(DataFlow::Capture) {
                DataFlow::Capture
            } else {
                DataFlow::Render
            })
        };
        read(d, read_flow, DataFlow::default)
    }

    /// A rule's on/off flag: anything but a boolean reads as off.
    pub fn flag<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
        read(d, bool::deserialize, || false)
    }

    /// Whole seconds since the Unix epoch; anything else, a negative or
    /// fractional number included, reads as `None`.
    pub fn unix_seconds<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
        read(d, Option::<u64>::deserialize, || None)
    }

    /// A short, non-empty version text; anything else reads as `None`.
    pub fn version_text<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
        let read_text =
            |value: Value| -> Result<Option<String>, serde_json::Error> {
                let text = Option::<String>::deserialize(value)?;
                Ok(text.filter(|text| {
                    !text.trim().is_empty() && text.len() <= super::MAX_VERSION_TEXT
                }))
            };
        read(d, read_text, || None)
    }

    /// A device id, or `None` for anything else, an empty string included.
    pub fn preferred_endpoint<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<EndpointId>, D::Error> {
        let read_id = |value: Value| -> Result<Option<EndpointId>, serde_json::Error> {
            let id = Option::<EndpointId>::deserialize(value)?;
            Ok(id.filter(|id| !id.is_empty()))
        };
        read(d, read_id, || None)
    }

    /// Anything but an object reads as no rules; inside it, an entry that is
    /// not an object itself (serde would read a list positionally), one that
    /// cannot be read, one under a `pid:` key and one that says nothing are
    /// dropped on their own.
    pub fn apps<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<HashMap<ProcessKey, super::AppRules>, D::Error> {
        let read_map = |value: Value| -> Result<_, serde_json::Error> {
            let entries = HashMap::<ProcessKey, Value>::deserialize(value)?;
            Ok(entries
                .into_iter()
                .filter(|(process, rules)| has_stable_identity(process) && rules.is_object())
                .filter_map(|(process, rules)| {
                    super::AppRules::deserialize(rules)
                        .ok()
                        .filter(|rules| !rules.is_empty())
                        .map(|rules| (process, rules))
                })
                .collect())
        };
        read(d, read_map, HashMap::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_store_default_has_the_current_schema_version() {
        let store = ProfileStore::default();
        assert_eq!(store.schema_version, SCHEMA_VERSION);
        assert_eq!(SCHEMA_VERSION, 3);
        assert!(store.endpoints.is_empty());
        assert_eq!(store.settings, Settings::default());
    }

    /// A device's flow is written by name and read back; a document from
    /// before the flow existed, or one holding something unusable there,
    /// reads as a playback device and keeps its entries.
    #[test]
    fn a_device_flow_round_trips_and_defaults_to_playback() {
        let profile = |flow| EndpointProfile {
            friendly_name: "Microphone".to_string(),
            flow,
            last_seen: SystemTime::UNIX_EPOCH,
            sessions: HashMap::new(),
        };
        for flow in [DataFlow::Render, DataFlow::Capture] {
            let json = serde_json::to_value(profile(flow)).expect("serialize");
            assert_eq!(
                json["flow"],
                match flow {
                    DataFlow::Render => "render",
                    DataFlow::Capture => "capture",
                }
            );
            let decoded: EndpointProfile = serde_json::from_value(json).expect("deserialize");
            assert_eq!(decoded.flow, flow);
        }

        for (stored, read) in [
            (None, DataFlow::Render),
            (Some(r#""capture""#), DataFlow::Capture),
            (Some(r#""render""#), DataFlow::Render),
            (Some(r#""Capture""#), DataFlow::Render),
            (Some(r#""loopback""#), DataFlow::Render),
            (Some("null"), DataFlow::Render),
            (Some("1"), DataFlow::Render),
            (Some("{}"), DataFlow::Render),
        ] {
            let flow = stored.map_or(String::new(), |value| format!(r#""flow": {value},"#));
            let json = format!(
                r#"{{
                    "friendly_name": "Microphone",
                    {flow}
                    "last_seen": {{ "secs": 1726000000, "nanos": 0 }},
                    "sessions": {{
                        "obs64.exe": {{
                            "volume": 0.6,
                            "muted": false,
                            "updated_at": {{ "secs": 1726000000, "nanos": 0 }}
                        }}
                    }}
                }}"#
            );
            let decoded: EndpointProfile = serde_json::from_str(&json)
                .unwrap_or_else(|err| panic!("flow {stored:?} rejected the device: {err}"));
            assert_eq!(decoded.flow, read, "flow {stored:?}");
            assert_eq!(decoded.sessions.len(), 1, "flow {stored:?}: entry kept");
        }
    }

    /// Recording devices are written under a key of their own, so a release
    /// that does not know them never reads a microphone as an output: it
    /// sees only `endpoints`, which holds playback devices alone. Read back,
    /// each device has its flow again, whatever the capture map says.
    #[test]
    fn recording_devices_are_written_where_an_older_release_cannot_misread_them() {
        let device = |name: &str, flow| EndpointProfile {
            friendly_name: name.to_string(),
            flow,
            last_seen: SystemTime::UNIX_EPOCH,
            sessions: HashMap::new(),
        };
        let mut store = ProfileStore::default();
        store.endpoints.insert(
            EndpointId::from("speakers"),
            device("Speakers", DataFlow::Render),
        );
        store.endpoints.insert(
            EndpointId::from("mic"),
            device("Microphone", DataFlow::Capture),
        );

        let written = serde_json::to_value(&store).expect("serialize");
        let outputs = written["endpoints"].as_object().unwrap();
        assert_eq!(outputs.keys().collect::<Vec<_>>(), ["speakers"]);
        assert_eq!(written["capture_endpoints"]["mic"]["flow"], "capture");

        // What the release before recording devices reads of it.
        #[derive(Deserialize)]
        struct OlderRelease {
            endpoints: HashMap<EndpointId, serde_json::Value>,
        }
        let older: OlderRelease = serde_json::from_value(written.clone()).unwrap();
        assert!(!older.endpoints.contains_key("mic"));

        let reread: ProfileStore = serde_json::from_value(written).expect("reread");
        assert_eq!(reread, store);

        // A capture map that says otherwise of its devices, or is not a map.
        let tagged: ProfileStore = serde_json::from_str(
            r#"{ "schema_version": 3, "endpoints": {},
                 "capture_endpoints": { "mic": { "friendly_name": "Mic", "flow": "render",
                    "last_seen": { "secs": 1, "nanos": 0 }, "sessions": {} },
                    "broken": 4 } }"#,
        )
        .expect("deserialize");
        assert_eq!(
            tagged.endpoints[&EndpointId::from("mic")].flow,
            DataFlow::Capture
        );
        assert_eq!(tagged.endpoints.len(), 1, "an unreadable device is dropped");
        for bad in ["null", "3", "[]", r#""x""#] {
            let json = format!(
                r#"{{ "schema_version": 3, "endpoints": {{}}, "capture_endpoints": {bad} }}"#
            );
            let store: ProfileStore = serde_json::from_str(&json)
                .unwrap_or_else(|err| panic!("capture_endpoints = {bad}: {err}"));
            assert!(store.endpoints.is_empty());
        }

        // A device under both keys keeps its playback record and levels.
        let both: ProfileStore = serde_json::from_str(
            r#"{ "schema_version": 3,
                 "endpoints": { "speakers": { "friendly_name": "Speakers",
                    "last_seen": { "secs": 1, "nanos": 0 },
                    "sessions": { "spotify.exe": { "volume": 0.4, "muted": false,
                        "updated_at": { "secs": 1, "nanos": 0 } } } } },
                 "capture_endpoints": { "speakers": { "friendly_name": "Mic",
                    "last_seen": { "secs": 1, "nanos": 0 }, "sessions": {} } } }"#,
        )
        .expect("deserialize");
        let speakers = &both.endpoints[&EndpointId::from("speakers")];
        assert_eq!(speakers.flow, DataFlow::Render);
        assert_eq!(speakers.friendly_name, "Speakers");
        assert_eq!(speakers.sessions.len(), 1);

        // Without recording devices the key is not written at all.
        let plain = serde_json::to_value(ProfileStore::default()).unwrap();
        assert!(plain.get("capture_endpoints").is_none());
    }

    #[test]
    fn settings_default_matches_spec() {
        let settings = Settings::default();
        assert_eq!(settings.switch_roles, RoleSet::all());
        assert_eq!(settings.overlay_position, None);
        assert_eq!(settings.overlay_opacity, 0.9);
        assert!(!settings.autostart);
        assert_eq!(settings.prune_after_days, 90);
        assert_eq!(
            settings.hotkey,
            resonance_core::messages::HotkeyConfig::default()
        );
    }

    /// Both priority rules are off and empty until the user sets them up.
    #[test]
    fn device_priority_is_off_and_empty_by_default() {
        let priority = Settings::default().device_priority;
        for flow in [DataFlow::Render, DataFlow::Capture] {
            assert!(!priority.list(flow).enabled);
            assert!(priority.list(flow).devices.is_empty());
        }
    }

    fn entry(id: &str, name: &str) -> PriorityEntry {
        PriorityEntry {
            id: EndpointId::from(id),
            name: name.to_owned(),
        }
    }

    #[test]
    fn device_priority_round_trips_through_json() {
        let mut settings = Settings::default();
        settings.device_priority.outputs = PriorityList {
            enabled: true,
            devices: vec![entry("{h}", "Headphones"), entry("{s}", "Speakers")],
        };
        settings.device_priority.inputs = PriorityList {
            enabled: false,
            devices: vec![entry("{m}", "Microphone")],
        };

        let json = serde_json::to_value(&settings).expect("serialize");
        assert_eq!(json["device_priority"]["outputs"]["enabled"], true);
        assert_eq!(
            json["device_priority"]["outputs"]["devices"][1],
            serde_json::json!({ "id": "{s}", "name": "Speakers" })
        );
        let decoded: Settings = serde_json::from_value(json).expect("deserialize");
        assert_eq!(decoded, settings);
    }

    /// A document written before the priority lists existed — at the
    /// current schema, and at the oldest — loads with both rules off and
    /// empty and everything else as it was; nothing about the lists needs
    /// a newer schema version.
    #[test]
    fn a_document_without_device_priority_loads_with_both_rules_off() {
        for schema in [1, 2, 3] {
            let json = format!(
                r#"{{
                    "schema_version": {schema},
                    "endpoints": {{}},
                    "settings": {{ "autostart": true, "theme_id": "forest" }}
                }}"#
            );
            let store: ProfileStore = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(store.settings.device_priority, DevicePriority::default());
            assert!(store.settings.autostart);
            assert_eq!(store.settings.theme_id, ThemeId::Forest);
        }
        assert_eq!(SCHEMA_VERSION, 3, "the lists did not bump the schema");
    }

    /// Each device of a list is read on its own: a bare id is a device
    /// without a name, and one that names no device, a repeat or anything
    /// past the limit is dropped without costing the others. A rule whose
    /// switch cannot be read is off.
    #[test]
    fn an_unreadable_priority_entry_is_dropped_on_its_own() {
        let settings: Settings = serde_json::from_str(
            r#"{
                "device_priority": {
                    "outputs": {
                        "enabled": "yes",
                        "devices": [
                            { "id": "a", "name": "Headphones" },
                            "b",
                            { "id": "c" },
                            { "id": "c", "name": "Again" },
                            { "id": "", "name": "Blank" },
                            { "id": "   " },
                            { "id": 7, "name": "Number" },
                            { "name": "No id" },
                            { "id": "d", "name": 5 },
                            null,
                            [ "e" ]
                        ]
                    },
                    "inputs": { "enabled": true, "devices": "m" }
                },
                "prune_after_days": 30
            }"#,
        )
        .expect("deserialize");

        let outputs = &settings.device_priority.outputs;
        assert!(!outputs.enabled);
        assert_eq!(
            outputs.devices,
            vec![
                entry("a", "Headphones"),
                entry("b", ""),
                entry("c", ""),
                entry("d", ""),
            ]
        );
        let inputs = &settings.device_priority.inputs;
        assert!(inputs.enabled);
        assert!(inputs.devices.is_empty());
        assert_eq!(settings.prune_after_days, 30);
    }

    #[test]
    fn a_priority_list_holds_at_most_the_limit() {
        use resonance_core::messages::MAX_PRIORITY_DEVICES;
        let devices: Vec<String> = (0..MAX_PRIORITY_DEVICES + 8)
            .map(|i| format!(r#""device-{i}""#))
            .collect();
        let json = format!(
            r#"{{ "device_priority": {{ "outputs": {{ "devices": [{}] }} }} }}"#,
            devices.join(",")
        );
        let settings: Settings = serde_json::from_str(&json).expect("deserialize");
        let kept = &settings.device_priority.outputs.devices;
        assert_eq!(kept.len(), MAX_PRIORITY_DEVICES);
        assert_eq!(&*kept[0].id, "device-0", "the first places count");
    }

    /// Either rule, or both, holding something that is not an object reads
    /// as off and empty; serde would otherwise read a list by position.
    #[test]
    fn a_priority_rule_that_is_not_an_object_reads_as_off() {
        for bad in ["[true, [\"a\"]]", "true", "\"a\"", "null"] {
            let json = format!(
                r#"{{ "device_priority": {{ "outputs": {bad}, "inputs": {{ "enabled": true }} }} }}"#
            );
            let settings: Settings = serde_json::from_str(&json)
                .unwrap_or_else(|err| panic!("{bad} rejected the settings: {err}"));
            assert_eq!(settings.device_priority.outputs, PriorityList::default());
            assert!(settings.device_priority.inputs.enabled, "{bad}");

            let json = format!(r#"{{ "device_priority": {bad}, "autostart": true }}"#);
            let settings: Settings = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(settings.device_priority, DevicePriority::default());
            assert!(settings.autostart);
        }
    }

    #[test]
    fn session_entry_system_time_round_trips_through_json() {
        let entry = SessionEntry {
            volume: 0.42,
            muted: true,
            updated_at: SystemTime::UNIX_EPOCH
                + std::time::Duration::new(1_726_000_000, 123_000_000),
            locked: true,
        };
        let json = serde_json::to_string(&entry).expect("serialize");
        let decoded: SessionEntry = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(entry, decoded);
    }

    #[test]
    fn settings_role_set_round_trips_through_json() {
        let settings = Settings {
            switch_roles: RoleSet {
                console: true,
                multimedia: false,
                communications: true,
            },
            ..Settings::default()
        };
        let json = serde_json::to_string(&settings).expect("serialize");
        let decoded: Settings = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(settings, decoded);
    }

    #[test]
    fn settings_hotkey_round_trips_through_json() {
        let settings = Settings {
            hotkey: resonance_core::messages::HotkeyConfig {
                ctrl: false,
                alt: true,
                shift: true,
                win: true,
                key: 0x20,
            },
            ..Settings::default()
        };
        let json = serde_json::to_string(&settings).expect("serialize");
        let decoded: Settings = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(settings, decoded);
    }

    /// A document written before `hotkey` existed as a field must still load.
    /// Before every `Settings` field carried a serde default, the missing key
    /// failed deserialization of the *whole* `ProfileStore`, so the repository
    /// treated a perfectly good file as corrupt and fell back to an empty
    /// store — discarding every saved per-application volume.
    #[test]
    fn profile_store_from_document_without_hotkey_key_loads() {
        let json = r#"{
            "schema_version": 1,
            "endpoints": {
                "{endpoint-guid}": {
                    "friendly_name": "Speakers",
                    "last_seen": { "secs": 1726000000, "nanos": 0 },
                    "sessions": {
                        "spotify.exe": {
                            "volume": 0.1,
                            "muted": false,
                            "updated_at": { "secs": 1726000000, "nanos": 0 }
                        }
                    }
                }
            },
            "settings": {
                "switch_roles": {
                    "console": true,
                    "multimedia": false,
                    "communications": true
                },
                "overlay_position": [120.0, 240.0],
                "overlay_opacity": 0.75,
                "autostart": true,
                "prune_after_days": 30
            }
        }"#;

        let store: ProfileStore = serde_json::from_str(json).expect("deserialize");

        // The one absent field falls back to the product default.
        assert_eq!(store.settings.hotkey, HotkeyConfig::default());

        // Everything present is taken from the document, not from
        // `Settings::default()` — the fallback must be per field, not wholesale.
        assert_eq!(
            store.settings.switch_roles,
            RoleSet {
                console: true,
                multimedia: false,
                communications: true,
            }
        );
        assert_eq!(store.settings.overlay_position, Some((120.0, 240.0)));
        assert_eq!(store.settings.overlay_opacity, 0.75);
        assert!(store.settings.autostart);
        assert_eq!(store.settings.prune_after_days, 30);

        // And the real payload survives.
        let endpoint = store
            .endpoints
            .get(&EndpointId::from("{endpoint-guid}"))
            .expect("endpoint preserved");
        assert_eq!(endpoint.friendly_name, "Speakers");
        assert_eq!(
            endpoint
                .sessions
                .get(&ProcessKey::from("spotify.exe"))
                .expect("session preserved")
                .volume,
            0.1
        );
    }

    /// Each omitted key must fall back to the value `Settings::default()` uses,
    /// which for these fields is *not* the field type's zero value. Pinning the
    /// exact values here because a wrong fallback compiles cleanly and would
    /// only show up as an invisible overlay or as profile entries pruned on
    /// sight.
    #[test]
    fn settings_missing_keys_fall_back_to_product_defaults() {
        let settings: Settings = serde_json::from_str("{}").expect("deserialize empty settings");

        assert_eq!(settings.switch_roles, RoleSet::all());
        assert_ne!(settings.switch_roles, RoleSet::default());
        assert_eq!(settings.overlay_opacity, 0.9);
        assert_eq!(settings.prune_after_days, 90);
        assert_eq!(settings.overlay_position, None);
        assert!(!settings.autostart);
        assert_eq!(settings.hotkey, HotkeyConfig::default());
        assert_eq!(settings.cycle_hotkey, None);
        assert!(settings.device_hotkeys.is_empty());
        assert!(settings.widget_visible);
        assert_eq!(settings.widget_position, None);
        assert_eq!(settings.theme_mode, ThemeMode::System);
        assert_eq!(settings.theme_id, ThemeId::Violet);
        assert_eq!(settings.accent_override, None);
        assert_eq!(settings.language, Language::System);
        assert!(!settings.check_for_updates);
        assert_eq!(settings.last_update_check, None);
        assert_eq!(settings.known_update, None);
        assert_eq!(settings, Settings::default());
    }

    /// A document written before `theme_mode` existed — every other key of the
    /// previous release present — must load with the theme following the
    /// system and everything else taken from the document.
    #[test]
    fn profile_store_from_document_without_theme_mode_loads() {
        let json = r#"{
            "schema_version": 1,
            "endpoints": {
                "{endpoint-guid}": {
                    "friendly_name": "Speakers",
                    "last_seen": { "secs": 1726000000, "nanos": 0 },
                    "sessions": {
                        "spotify.exe": {
                            "volume": 0.4,
                            "muted": true,
                            "updated_at": { "secs": 1726000000, "nanos": 0 }
                        }
                    }
                }
            },
            "settings": {
                "switch_roles": { "console": true, "multimedia": true, "communications": true },
                "overlay_position": null,
                "overlay_opacity": 0.8,
                "autostart": true,
                "prune_after_days": 45,
                "hotkey": { "ctrl": true, "alt": false, "shift": true, "win": false, "key": 77 },
                "widget_visible": false,
                "widget_position": [10.0, 20.0]
            }
        }"#;

        let store: ProfileStore = serde_json::from_str(json).expect("deserialize");

        assert_eq!(store.settings.theme_mode, ThemeMode::System);
        assert_eq!(store.settings.theme_id, ThemeId::Violet);
        assert_eq!(store.settings.accent_override, None);
        assert!(!store.settings.widget_visible);
        assert_eq!(store.settings.widget_position, Some((10.0, 20.0)));
        assert_eq!(store.settings.prune_after_days, 45);
        assert_eq!(store.settings.hotkey.key, 77);
        let entry = store
            .endpoints
            .get(&EndpointId::from("{endpoint-guid}"))
            .and_then(|profile| profile.sessions.get(&ProcessKey::from("spotify.exe")))
            .expect("session preserved");
        assert!(entry.muted);
    }

    /// A document written before device shortcuts existed — every key of the
    /// release that added presets present — loads unchanged, with no cycle
    /// shortcut and no device shortcuts.
    #[test]
    fn profile_store_from_document_without_device_shortcuts_loads() {
        let json = r#"{
            "schema_version": 1,
            "endpoints": {
                "{endpoint-guid}": {
                    "friendly_name": "Speakers",
                    "last_seen": { "secs": 1726000000, "nanos": 0 },
                    "sessions": {
                        "spotify.exe": {
                            "volume": 0.3,
                            "muted": false,
                            "updated_at": { "secs": 1726000000, "nanos": 0 }
                        }
                    }
                }
            },
            "settings": {
                "switch_roles": { "console": true, "multimedia": true, "communications": false },
                "overlay_position": null,
                "overlay_opacity": 0.8,
                "autostart": true,
                "prune_after_days": 45,
                "hotkey": { "ctrl": true, "alt": false, "shift": true, "win": false, "key": 77 },
                "widget_visible": false,
                "widget_position": [10.0, 20.0],
                "theme_mode": "dark",
                "theme_id": "ember",
                "accent_override": "gold"
            }
        }"#;

        let store: ProfileStore = serde_json::from_str(json).expect("deserialize");

        assert_eq!(store.settings.cycle_hotkey, None);
        assert!(store.settings.device_hotkeys.is_empty());
        // The panel's shortcut is the one the document holds, untouched.
        assert_eq!(
            store.settings.hotkey,
            HotkeyConfig {
                ctrl: true,
                alt: false,
                shift: true,
                win: false,
                key: 77,
            }
        );
        assert_eq!(store.settings.theme_id, ThemeId::Ember);
        assert_eq!(store.settings.accent_override, Some(AccentId::Gold));
        assert!(!store.settings.switch_roles.communications);
        assert_eq!(store.endpoints.len(), 1);
        assert_eq!(store.settings.device_priority, DevicePriority::default());

        // And it round-trips with the two new keys written out.
        let written = serde_json::to_value(&store).expect("serialize");
        assert!(written["settings"]["cycle_hotkey"].is_null());
        assert_eq!(written["settings"]["device_hotkeys"], serde_json::json!([]));
        let reread: ProfileStore = serde_json::from_value(written).expect("reread");
        assert_eq!(reread, store);
    }

    #[test]
    fn device_and_cycle_shortcuts_round_trip_through_json() {
        let combo = |key| HotkeyConfig {
            ctrl: true,
            alt: true,
            shift: false,
            win: false,
            key,
        };
        let settings = Settings {
            cycle_hotkey: Some(combo(0x4E)),
            device_hotkeys: vec![
                DeviceHotkey {
                    endpoint_id: EndpointId::from("{0.0.0.00000000}.{a}"),
                    hotkey: combo(0x31),
                },
                DeviceHotkey {
                    endpoint_id: EndpointId::from("{0.0.0.00000000}.{b}"),
                    hotkey: combo(0x32),
                },
            ],
            ..Settings::default()
        };

        let json = serde_json::to_value(&settings).expect("serialize");
        assert_eq!(json["cycle_hotkey"]["key"], 0x4E);
        assert_eq!(
            json["device_hotkeys"][1]["endpoint_id"],
            "{0.0.0.00000000}.{b}"
        );
        assert_eq!(json["device_hotkeys"][1]["hotkey"]["key"], 0x32);
        let decoded: Settings = serde_json::from_value(json).expect("deserialize");
        assert_eq!(decoded, settings);
        assert_eq!(decoded.shortcuts().bindings().len(), 4);
    }

    /// One unreadable entry costs only itself: the other device shortcuts,
    /// and everything else in the settings, are kept.
    #[test]
    fn an_unreadable_device_shortcut_is_dropped_on_its_own() {
        let settings: Settings = serde_json::from_str(
            r#"{
                "device_hotkeys": [
                    { "endpoint_id": "a", "hotkey": { "ctrl": true, "alt": false, "shift": false, "win": false, "key": 49 } },
                    { "endpoint_id": "b", "hotkey": null },
                    { "endpoint_id": 7, "hotkey": { "ctrl": true, "alt": false, "shift": false, "win": false, "key": 50 } },
                    { "endpoint_id": "", "hotkey": { "ctrl": true, "alt": false, "shift": false, "win": false, "key": 51 } },
                    "c",
                    { "endpoint_id": "d", "hotkey": { "ctrl": false, "alt": true, "shift": false, "win": false, "key": 52 } }
                ],
                "cycle_hotkey": { "ctrl": true },
                "prune_after_days": 12
            }"#,
        )
        .expect("deserialize");

        let kept: Vec<&str> = settings
            .device_hotkeys
            .iter()
            .map(|device| &*device.endpoint_id)
            .collect();
        assert_eq!(kept, ["a", "d"]);
        assert_eq!(settings.cycle_hotkey, None);
        assert_eq!(settings.prune_after_days, 12);
    }

    #[test]
    fn theme_mode_round_trips_through_json() {
        for mode in [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark] {
            let settings = Settings {
                theme_mode: mode,
                ..Settings::default()
            };
            let json = serde_json::to_string(&settings).expect("serialize");
            let decoded: Settings = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(decoded.theme_mode, mode);
        }

        let dark: Settings = serde_json::from_str(r#"{ "theme_mode": "dark" }"#).expect("dark");
        assert_eq!(dark.theme_mode, ThemeMode::Dark);
    }

    /// A mode written by a later build degrades to following the system
    /// instead of rejecting the document.
    #[test]
    fn an_unknown_theme_mode_falls_back_to_system() {
        let settings: Settings =
            serde_json::from_str(r#"{ "theme_mode": "sepia", "autostart": true }"#)
                .expect("deserialize");
        assert_eq!(settings.theme_mode, ThemeMode::System);
        assert!(settings.autostart);
    }

    /// A document written before the language setting existed follows the
    /// system language and keeps everything else it holds.
    #[test]
    fn settings_without_a_language_follow_the_system() {
        let settings: Settings = serde_json::from_str(
            r#"{ "theme_mode": "dark", "accent_override": "gold", "autostart": true }"#,
        )
        .expect("deserialize");
        assert_eq!(settings.language, Language::System);
        assert_eq!(settings.theme_mode, ThemeMode::Dark);
        assert_eq!(settings.accent_override, Some(AccentId::Gold));
        assert!(settings.autostart);
    }

    /// The update check is opt-in: a document written before it existed —
    /// every other key of the previous release present — reads it as off,
    /// never checked and nothing found, and keeps everything else.
    #[test]
    fn settings_without_the_update_check_read_it_as_off() {
        let settings: Settings = serde_json::from_str(
            r#"{ "language": "tr", "autostart": true, "theme_mode": "dark",
                 "device_priority": { "outputs": { "enabled": true, "devices": ["a"] } } }"#,
        )
        .expect("deserialize");
        assert!(!settings.check_for_updates);
        assert_eq!(settings.last_update_check, None);
        assert_eq!(settings.known_update, None);
        assert_eq!(settings.language, Language::Turkish);
        assert!(settings.autostart);
        assert!(settings.device_priority.outputs.enabled);
    }

    /// Each update key that cannot be read falls back on its own, and never
    /// costs the rest of the settings.
    #[test]
    fn unreadable_update_keys_fall_back_on_their_own() {
        for (key, value) in [
            ("check_for_updates", r#""yes""#),
            ("check_for_updates", "1"),
            ("check_for_updates", "null"),
            ("last_update_check", "-5"),
            ("last_update_check", "1.5"),
            ("last_update_check", r#""yesterday""#),
            ("known_update", r#""""#),
            ("known_update", "7"),
            ("known_update", r#"["0.2.0"]"#),
        ] {
            let json = format!(r#"{{ "{key}": {value}, "autostart": true }}"#);
            let settings: Settings = serde_json::from_str(&json).expect(&json);
            assert!(!settings.check_for_updates, "{json}");
            assert_eq!(settings.last_update_check, None, "{json}");
            assert_eq!(settings.known_update, None, "{json}");
            assert!(settings.autostart, "{json}");
        }
        let long = format!(r#"{{ "known_update": "{}" }}"#, "9".repeat(65));
        let settings: Settings = serde_json::from_str(&long).expect("deserialize");
        assert_eq!(settings.known_update, None);
    }

    /// The update keys round-trip, and the two that are never set yet are
    /// left out of the document rather than written as `null`.
    #[test]
    fn update_keys_round_trip() {
        let settings = Settings {
            check_for_updates: true,
            last_update_check: Some(1_765_000_000),
            known_update: Some("0.2.0".to_owned()),
            ..Settings::default()
        };
        let json = serde_json::to_string(&settings).expect("serialize");
        let decoded: Settings = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, settings);

        let fresh = serde_json::to_value(Settings::default()).expect("serialize");
        assert_eq!(fresh["check_for_updates"], false);
        assert!(fresh.get("last_update_check").is_none());
        assert!(fresh.get("known_update").is_none());
    }

    /// What belongs to this machine alone stays out of an export and is
    /// kept from this machine on an import; the switch itself travels.
    #[test]
    fn the_update_switch_travels_and_its_record_stays() {
        let here = Settings {
            check_for_updates: false,
            last_update_check: Some(10),
            known_update: Some("0.2.0".to_owned()),
            ..Settings::default()
        };
        let there = Settings {
            check_for_updates: true,
            last_update_check: Some(99),
            known_update: Some("0.9.0".to_owned()),
            autostart: true,
            ..Settings::default()
        };
        let portable = there.portable();
        assert!(portable.check_for_updates);
        assert_eq!(portable.last_update_check, None);
        assert_eq!(portable.known_update, None);

        let applied = there.clone().keeping_local(&here);
        assert!(applied.check_for_updates);
        assert!(applied.autostart);
        assert_eq!(applied.last_update_check, Some(10));
        assert_eq!(applied.known_update.as_deref(), Some("0.2.0"));
    }

    /// Every language round-trips by its code; a code a later build added,
    /// or a value of the wrong type, falls back to the system language and
    /// never costs the rest of the settings.
    #[test]
    fn languages_round_trip_and_unknown_ones_follow_the_system() {
        for language in Language::ALL {
            let settings = Settings {
                language,
                ..Settings::default()
            };
            let json = serde_json::to_string(&settings).expect("serialize");
            let decoded: Settings = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(decoded.language, language);
        }
        let turkish: Settings =
            serde_json::from_str(r#"{ "language": "tr" }"#).expect("deserialize");
        assert_eq!(turkish.language, Language::Turkish);
        for value in [r#""pt""#, "null", "7", r#"["de"]"#, r#""DE""#] {
            let json = format!(r#"{{ "language": {value}, "autostart": true }}"#);
            let settings: Settings = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(settings.language, Language::System, "{value}");
            assert!(settings.autostart, "{value}");
        }
    }

    /// A document written by the release that added `theme_mode` but before
    /// presets existed keeps its mode and gets the default preset and accent.
    #[test]
    fn settings_without_theme_id_or_accent_keep_their_mode() {
        let settings: Settings =
            serde_json::from_str(r#"{ "theme_mode": "light", "widget_visible": false }"#)
                .expect("deserialize");
        assert_eq!(settings.theme_mode, ThemeMode::Light);
        assert_eq!(settings.theme_id, ThemeId::Violet);
        assert_eq!(settings.accent_override, None);
        assert!(!settings.widget_visible);
    }

    #[test]
    fn every_theme_and_accent_round_trips_through_json() {
        for theme in ThemeId::ALL {
            for accent in std::iter::once(None).chain(AccentId::ALL.map(Some)) {
                let settings = Settings {
                    theme_id: theme,
                    accent_override: accent,
                    ..Settings::default()
                };
                let json = serde_json::to_string(&settings).expect("serialize");
                let decoded: Settings = serde_json::from_str(&json).expect("deserialize");
                assert_eq!(decoded.theme_id, theme);
                assert_eq!(decoded.accent_override, accent);
            }
        }

        let json = serde_json::to_value(Settings {
            theme_id: ThemeId::Sakura,
            accent_override: Some(AccentId::Gold),
            ..Settings::default()
        })
        .expect("serialize");
        assert_eq!(json["theme_id"], "sakura");
        assert_eq!(json["accent_override"], "gold");
        let json = serde_json::to_value(Settings::default()).expect("serialize");
        assert!(json["accent_override"].is_null());
    }

    /// A preset or accent written by a later build, or a value of the wrong
    /// shape, degrades to the defaults instead of rejecting the document.
    #[test]
    fn unknown_themes_and_accents_fall_back_to_the_defaults() {
        let settings: Settings = serde_json::from_str(
            r#"{ "theme_id": "aurora", "accent_override": "teal", "autostart": true }"#,
        )
        .expect("deserialize");
        assert_eq!(settings.theme_id, ThemeId::Violet);
        assert_eq!(settings.accent_override, None);
        assert!(settings.autostart);

        let settings: Settings =
            serde_json::from_str(r#"{ "theme_id": "Forest", "accent_override": 3 }"#)
                .expect("deserialize");
        assert_eq!(settings.theme_id, ThemeId::Violet);
        assert_eq!(settings.accent_override, None);

        let settings: Settings =
            serde_json::from_str(r#"{ "theme_id": "forest", "accent_override": null }"#)
                .expect("deserialize");
        assert_eq!(settings.theme_id, ThemeId::Forest);
        assert_eq!(settings.accent_override, None);
    }

    /// Every settings key, holding a value it cannot be read from, falls back
    /// to its product default and leaves the rest of the document alone.
    #[test]
    fn an_unusable_value_in_any_settings_key_falls_back_to_its_default() {
        // Unusable for every key: no field is a string other than the three
        // named ones (where "x" is an unknown name), an object of no known
        // shape, or a three-element array.
        let everywhere = ["null", r#""x""#, "{}", r#"{ "a": [] }"#, "[1, 2, 3]"];
        let numeric = ["overlay_opacity", "prune_after_days"];
        let boolean = ["autostart", "widget_visible"];
        let keys = [
            "switch_roles",
            "overlay_position",
            "overlay_opacity",
            "autostart",
            "prune_after_days",
            "hotkey",
            "cycle_hotkey",
            "device_hotkeys",
            "widget_visible",
            "widget_position",
            "theme_mode",
            "theme_id",
            "accent_override",
            "device_priority",
        ];
        for key in keys {
            let mut probes = everywhere.to_vec();
            if !numeric.contains(&key) {
                probes.extend(["7", "-1.5"]);
            }
            if !boolean.contains(&key) {
                probes.push("true");
            }
            // A sibling key with a usable, non-default value must survive.
            let (sibling, value) = if key == "prune_after_days" {
                ("overlay_opacity", "0.5")
            } else {
                ("prune_after_days", "45")
            };
            for bad in probes {
                let json = format!(r#"{{ "{key}": {bad}, "{sibling}": {value} }}"#);
                let settings: Settings = serde_json::from_str(&json)
                    .unwrap_or_else(|err| panic!("{key} = {bad} rejected the settings: {err}"));
                let mut expected = Settings::default();
                if key == "prune_after_days" {
                    expected.overlay_opacity = 0.5;
                } else {
                    expected.prune_after_days = 45;
                }
                assert_eq!(settings, expected, "{key} = {bad}");
            }
        }
    }

    /// A cleanup age outside its bounds is brought into them rather than
    /// dropped: a hand-edited "1" would otherwise empty the store at the next
    /// start, and "100000" would read as the 90-day default. Zero still turns
    /// the cleanup off, and a value that is not a whole number of days reads
    /// as the default.
    #[test]
    fn prune_after_days_is_read_leniently_into_bounds() {
        for (stored, read) in [
            ("0", 0),
            ("1", 7),
            ("6", 7),
            ("7", 7),
            ("45", 45),
            ("365", 365),
            ("366", 365),
            ("4294967296", 365),
            ("18446744073709551615", 365),
            ("-3", 90),
            ("30.5", 90),
            (r#""30""#, 90),
            ("null", 90),
        ] {
            let json = format!(r#"{{ "prune_after_days": {stored} }}"#);
            let settings: Settings = serde_json::from_str(&json).unwrap();
            assert_eq!(settings.prune_after_days, read, "{stored}");
        }
    }

    /// The case the review found: a `null` preset with no usable backup used
    /// to reject the whole store, so the next save overwrote every profile.
    #[test]
    fn a_null_or_malformed_theme_never_rejects_the_profile_store() {
        for (key, bad) in [
            ("theme_id", "null"),
            ("theme_id", "3"),
            ("theme_id", r#"{ "name": "forest" }"#),
            ("accent_override", "4"),
            ("accent_override", "[]"),
            ("theme_mode", "null"),
            ("theme_mode", "false"),
        ] {
            let json = format!(
                r#"{{
                    "schema_version": 1,
                    "endpoints": {{
                        "{{endpoint-guid}}": {{
                            "friendly_name": "Speakers",
                            "last_seen": {{ "secs": 1726000000, "nanos": 0 }},
                            "sessions": {{
                                "spotify.exe": {{
                                    "volume": 0.4,
                                    "muted": false,
                                    "updated_at": {{ "secs": 1726000000, "nanos": 0 }}
                                }}
                            }}
                        }}
                    }},
                    "settings": {{ "{key}": {bad}, "prune_after_days": 45 }}
                }}"#
            );
            let store: ProfileStore = serde_json::from_str(&json)
                .unwrap_or_else(|err| panic!("{key} = {bad} rejected the store: {err}"));
            assert_eq!(store.settings.theme_id, ThemeId::Violet);
            assert_eq!(store.settings.accent_override, None);
            assert_eq!(store.settings.theme_mode, ThemeMode::System);
            assert_eq!(store.settings.prune_after_days, 45);
            assert_eq!(store.endpoints.len(), 1, "{key} = {bad}: profiles kept");
        }
    }

    #[test]
    fn a_settings_object_that_is_not_an_object_falls_back_to_the_defaults() {
        for bad in ["null", "3", r#""settings""#, "[]"] {
            let json =
                format!(r#"{{ "schema_version": 1, "endpoints": {{}}, "settings": {bad} }}"#);
            let store: ProfileStore = serde_json::from_str(&json)
                .unwrap_or_else(|err| panic!("settings = {bad} rejected the store: {err}"));
            assert_eq!(store.settings, Settings::default());
        }
        let store: ProfileStore =
            serde_json::from_str(r#"{ "schema_version": 1, "endpoints": {} }"#)
                .expect("a store without settings loads");
        assert_eq!(store.settings, Settings::default());
    }

    /// Omitting one key at a time must leave the other fields alone.
    #[test]
    fn settings_single_missing_key_defaults_only_that_field() {
        let without_opacity: Settings = serde_json::from_str(
            r#"{
                "switch_roles": {
                    "console": false,
                    "multimedia": true,
                    "communications": false
                },
                "overlay_position": null,
                "autostart": true,
                "prune_after_days": 7
            }"#,
        )
        .expect("deserialize");
        assert_eq!(without_opacity.overlay_opacity, 0.9);
        assert_eq!(without_opacity.prune_after_days, 7);
        assert!(without_opacity.autostart);
        assert_eq!(
            without_opacity.switch_roles,
            RoleSet {
                console: false,
                multimedia: true,
                communications: false,
            }
        );

        let without_prune: Settings = serde_json::from_str(
            r#"{
                "overlay_opacity": 0.25,
                "autostart": false
            }"#,
        )
        .expect("deserialize");
        assert_eq!(without_prune.prune_after_days, 90);
        assert_eq!(without_prune.overlay_opacity, 0.25);
        assert_eq!(without_prune.switch_roles, RoleSet::all());

        // A document written before the widget existed carries no
        // `widget_visible` key at all; it has to come back on, not off.
        let without_widget: Settings = serde_json::from_str(
            r#"{
                "overlay_opacity": 0.5,
                "autostart": true,
                "prune_after_days": 30
            }"#,
        )
        .expect("deserialize");
        assert!(without_widget.widget_visible);
        assert!(without_widget.autostart);
        assert_eq!(without_widget.prune_after_days, 30);

        // Present and false is a user who hid it, and must survive the round
        // trip unchanged rather than being overwritten by the default.
        let widget_hidden: Settings =
            serde_json::from_str(r#"{ "widget_visible": false }"#).expect("deserialize");
        assert!(!widget_hidden.widget_visible);
        assert_eq!(widget_hidden.overlay_opacity, 0.9);

        // A dragged widget position survives, and its absence stays `None`
        // rather than collapsing to an origin the widget would jump to.
        let moved: Settings =
            serde_json::from_str(r#"{ "widget_position": [120.0, 480.0] }"#).expect("deserialize");
        assert_eq!(moved.widget_position, Some((120.0, 480.0)));
        assert!(moved.widget_visible);
    }

    /// `#[serde(default = "...")]` composes with `#[serde(with = "...")]`: the
    /// default is used only when the key is absent, and the `with` module's
    /// deserializer is used whenever it is present.
    #[test]
    fn settings_present_role_set_key_still_uses_the_shim_deserializer() {
        let settings: Settings = serde_json::from_str(
            r#"{
                "switch_roles": {
                    "console": false,
                    "multimedia": false,
                    "communications": true
                }
            }"#,
        )
        .expect("deserialize");
        assert_eq!(
            settings.switch_roles,
            RoleSet {
                console: false,
                multimedia: false,
                communications: true,
            }
        );
        assert_eq!(settings.hotkey, HotkeyConfig::default());
    }

    #[test]
    fn profile_store_round_trips_through_json() {
        let mut sessions = HashMap::new();
        sessions.insert(
            ProcessKey::from("spotify.exe"),
            SessionEntry {
                volume: 0.75,
                muted: false,
                updated_at: SystemTime::now(),
                locked: false,
            },
        );
        let mut endpoints = HashMap::new();
        endpoints.insert(
            EndpointId::from("{endpoint-guid}"),
            EndpointProfile {
                friendly_name: "Speakers".to_string(),
                flow: DataFlow::Render,
                last_seen: SystemTime::now(),
                sessions,
            },
        );
        let mut apps = HashMap::new();
        apps.insert(
            ProcessKey::from("spotify.exe"),
            AppRules {
                preferred_endpoint: Some(EndpointId::from("{headset}")),
                clear_pending: false,
            },
        );
        apps.insert(
            ProcessKey::from("discord.exe"),
            AppRules {
                preferred_endpoint: None,
                clear_pending: true,
            },
        );
        let store = ProfileStore {
            schema_version: 1,
            endpoints,
            settings: Settings::default(),
            apps,
        };

        let json = serde_json::to_string_pretty(&store).expect("serialize");
        let decoded: ProfileStore = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(store, decoded);
    }

    /// A document written before the rules existed loads with nothing
    /// locked and no preferred outputs.
    #[test]
    fn a_document_without_rules_loads_with_none() {
        let json = r#"{
            "schema_version": 1,
            "endpoints": {
                "{endpoint-guid}": {
                    "friendly_name": "Speakers",
                    "last_seen": { "secs": 1726000000, "nanos": 0 },
                    "sessions": {
                        "spotify.exe": {
                            "volume": 0.3,
                            "muted": false,
                            "updated_at": { "secs": 1726000000, "nanos": 0 }
                        }
                    }
                }
            },
            "settings": { "prune_after_days": 45 }
        }"#;
        let store: ProfileStore = serde_json::from_str(json).expect("deserialize");
        let entry = store.endpoints[&EndpointId::from("{endpoint-guid}")].sessions
            [&ProcessKey::from("spotify.exe")];
        assert!(!entry.locked);
        assert!(store.apps.is_empty());
        assert_eq!(store.settings.prune_after_days, 45);

        // Written out, both new keys are there, and it reads back the same.
        let written = serde_json::to_value(&store).expect("serialize");
        assert_eq!(written["apps"], serde_json::json!({}));
        assert_eq!(
            written["endpoints"]["{endpoint-guid}"]["sessions"]["spotify.exe"]["locked"],
            false
        );
        let reread: ProfileStore = serde_json::from_value(written).expect("reread");
        assert_eq!(reread, store);
    }

    /// An unusable `locked` value reads as unlocked and keeps the entry and
    /// every other profile.
    #[test]
    fn an_unusable_lock_reads_as_unlocked() {
        for bad in ["null", "1", r#""yes""#, "{}", "[true]"] {
            let json = format!(
                r#"{{
                    "schema_version": 1,
                    "endpoints": {{
                        "a": {{
                            "friendly_name": "Speakers",
                            "last_seen": {{ "secs": 1726000000, "nanos": 0 }},
                            "sessions": {{
                                "spotify.exe": {{
                                    "volume": 0.4,
                                    "muted": true,
                                    "updated_at": {{ "secs": 1726000000, "nanos": 0 }},
                                    "locked": {bad}
                                }},
                                "discord.exe": {{
                                    "volume": 0.2,
                                    "muted": false,
                                    "updated_at": {{ "secs": 1726000000, "nanos": 0 }},
                                    "locked": true
                                }}
                            }}
                        }}
                    }}
                }}"#
            );
            let store: ProfileStore = serde_json::from_str(&json)
                .unwrap_or_else(|err| panic!("locked = {bad} rejected the store: {err}"));
            let sessions = &store.endpoints[&EndpointId::from("a")].sessions;
            let spotify = sessions[&ProcessKey::from("spotify.exe")];
            assert!(!spotify.locked, "locked = {bad}");
            assert!(spotify.muted);
            assert!(sessions[&ProcessKey::from("discord.exe")].locked);
        }
    }

    /// One unreadable rule costs only itself; a `pid:` key, an empty device
    /// id and an entry that says nothing are dropped; anything but an object
    /// reads as no rules. None of it rejects the document.
    #[test]
    fn unreadable_app_rules_are_dropped_on_their_own() {
        let json = r#"{
            "schema_version": 1,
            "endpoints": {},
            "apps": {
                "spotify.exe": { "preferred_endpoint": "{headset}" },
                "discord.exe": { "preferred_endpoint": 7, "clear_pending": true },
                "firefox.exe": { "preferred_endpoint": "" },
                "vlc.exe": { "preferred_endpoint": null, "clear_pending": "x" },
                "pid:4120": { "preferred_endpoint": "{headset}" },
                "obs64.exe": "{headset}",
                "steam.exe": [1, 2],
                "player.exe": [null, true],
                "game.exe": ["{headset}", false],
                "mpv.exe": { "preferred_endpoint": "{speakers}", "clear_pending": null, "extra": 1 }
            }
        }"#;
        let store: ProfileStore = serde_json::from_str(json).expect("deserialize");
        let mut kept: Vec<(&str, Option<&str>, bool)> = store
            .apps
            .iter()
            .map(|(process, rules)| {
                (
                    &**process,
                    rules.preferred_endpoint.as_deref(),
                    rules.clear_pending,
                )
            })
            .collect();
        kept.sort();
        assert_eq!(
            kept,
            vec![
                ("discord.exe", None, true),
                ("mpv.exe", Some("{speakers}"), false),
                ("spotify.exe", Some("{headset}"), false),
            ]
        );

        for bad in ["null", "3", r#""apps""#, "[]", "true"] {
            let json = format!(r#"{{ "schema_version": 1, "endpoints": {{}}, "apps": {bad} }}"#);
            let store: ProfileStore = serde_json::from_str(&json)
                .unwrap_or_else(|err| panic!("apps = {bad} rejected the store: {err}"));
            assert!(store.apps.is_empty(), "apps = {bad}");
        }
    }
}
