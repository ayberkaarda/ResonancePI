use crossbeam_channel::Sender;
use std::sync::Arc;

pub type EndpointId = Arc<str>;
pub type SessionInstanceId = Arc<str>;
pub type ProcessKey = Arc<str>;

/// Whether a process key names a program rather than standing in for one with
/// its pid (`pid:<n>`, used when the image name could not be read). A pid is
/// not an identity — it is reused — so only a named program is ever saved or
/// given a rule.
pub fn has_stable_identity(process: &str) -> bool {
    !process.is_empty() && !process.starts_with("pid:")
}

/// Whether an endpoint plays sound (an output) or records it (an input).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DataFlow {
    /// Playback: speakers, headphones, a display's audio. Everything saved
    /// before recording devices were supported is for playback.
    #[default]
    Render,
    /// Recording: microphones, a headset's microphone, line in.
    Capture,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Console,
    Multimedia,
    Communications,
}

/// A global keyboard shortcut, stored as the modifier keys held plus one
/// non-modifier key. The `key` field is a raw virtual-key code: this type
/// stays a platform-neutral bag of fields so it can be persisted from
/// `resonance-state` without that crate taking a dependency on `windows`;
/// translating `key` to and from a native key constant is the job of
/// whichever platform layer registers the shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HotkeyConfig {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    pub key: u32,
}

impl Default for HotkeyConfig {
    /// Ctrl+Alt+V — the shortcut this product has shipped with until now.
    /// `0x56` is the Windows virtual-key code for `V`.
    fn default() -> Self {
        Self {
            ctrl: true,
            alt: true,
            shift: false,
            win: false,
            key: 0x56,
        }
    }
}

impl HotkeyConfig {
    /// Whether the combination holds at least one modifier key. A bare key
    /// would be taken from every other application on the desktop, so no
    /// shortcut may be one.
    pub fn has_modifier(&self) -> bool {
        self.ctrl || self.alt || self.shift || self.win
    }
}

/// A global shortcut that makes one output device the default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceHotkey {
    pub endpoint_id: EndpointId,
    pub hotkey: HotkeyConfig,
}

/// What a global shortcut does when it is pressed.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ShortcutAction {
    /// Show or hide the panel: the shortcut this product has always had.
    OpenPanel,
    /// Make the next present output device the default, in the panel's tab
    /// order.
    CycleDevice,
    /// Make this output device the default.
    SwitchTo(EndpointId),
}

/// Why a combination could not be given to a shortcut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortcutConflict {
    /// Another shortcut of this application already uses the combination.
    TakenBy(ShortcutAction),
    /// The combination has no modifier key; see [`HotkeyConfig::has_modifier`].
    NoModifier,
}

/// Every global shortcut, in one value, so the rule that no two of them may
/// share a combination is checked in one place — by the interface before it
/// registers anything, and again by the reducer before it stores anything.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShortcutSet {
    pub open_panel: HotkeyConfig,
    pub cycle: Option<HotkeyConfig>,
    /// At most one entry per device, and no combination twice.
    pub devices: Vec<DeviceHotkey>,
}

impl ShortcutSet {
    /// The combination `action` is bound to, if any.
    pub fn get(&self, action: &ShortcutAction) -> Option<HotkeyConfig> {
        match action {
            ShortcutAction::OpenPanel => Some(self.open_panel),
            ShortcutAction::CycleDevice => self.cycle,
            ShortcutAction::SwitchTo(id) => self
                .devices
                .iter()
                .find(|device| &device.endpoint_id == id)
                .map(|device| device.hotkey),
        }
    }

    /// Every bound shortcut with what it does: the panel first, then the
    /// cycle, then the devices in the order they were added.
    pub fn bindings(&self) -> Vec<(ShortcutAction, HotkeyConfig)> {
        std::iter::once((ShortcutAction::OpenPanel, self.open_panel))
            .chain(self.cycle.map(|cycle| (ShortcutAction::CycleDevice, cycle)))
            .chain(self.devices.iter().map(|device| {
                (
                    ShortcutAction::SwitchTo(device.endpoint_id.clone()),
                    device.hotkey,
                )
            }))
            .collect()
    }

    /// The other shortcut that already uses `combo`, if one does.
    pub fn conflict(&self, action: &ShortcutAction, combo: HotkeyConfig) -> Option<ShortcutAction> {
        self.bindings()
            .into_iter()
            .find(|(other, bound)| other != action && *bound == combo)
            .map(|(other, _)| other)
    }

    /// Binds `action` to `combo`, or with `None` unbinds it. Returns whether
    /// anything changed.
    ///
    /// A combination another shortcut already uses, or one without a
    /// modifier, is refused and nothing changes. The panel's shortcut cannot
    /// be unbound: `None` leaves it as it is.
    pub fn set(
        &mut self,
        action: &ShortcutAction,
        combo: Option<HotkeyConfig>,
    ) -> Result<bool, ShortcutConflict> {
        if let Some(combo) = combo {
            if !combo.has_modifier() {
                return Err(ShortcutConflict::NoModifier);
            }
            if let Some(other) = self.conflict(action, combo) {
                return Err(ShortcutConflict::TakenBy(other));
            }
        }
        if self.get(action) == combo {
            return Ok(false);
        }

        match (action, combo) {
            (ShortcutAction::OpenPanel, None) => return Ok(false),
            (ShortcutAction::OpenPanel, Some(combo)) => self.open_panel = combo,
            (ShortcutAction::CycleDevice, combo) => self.cycle = combo,
            (ShortcutAction::SwitchTo(id), None) => {
                self.devices.retain(|device| &device.endpoint_id != id);
            }
            (ShortcutAction::SwitchTo(id), Some(combo)) => {
                match self
                    .devices
                    .iter_mut()
                    .find(|device| &device.endpoint_id == id)
                {
                    Some(device) => device.hotkey = combo,
                    None => self.devices.push(DeviceHotkey {
                        endpoint_id: id.clone(),
                        hotkey: combo,
                    }),
                }
            }
        }
        Ok(true)
    }

    /// Drops whatever breaks the set's rules — a combination without a
    /// modifier, a second entry for one device, or a combination already used
    /// by the panel, the cycle or an earlier device — keeping the first of
    /// each. A bare panel shortcut falls back to the default one. A stored
    /// document is only ever written through [`ShortcutSet::set`], so this
    /// matters only for one edited by hand. Returns whether anything changed.
    pub fn drop_conflicts(&mut self) -> bool {
        let before = (self.open_panel, self.cycle, self.devices.len());
        if !self.open_panel.has_modifier() {
            self.open_panel = HotkeyConfig::default();
        }
        if self.cycle.is_some_and(|cycle| !cycle.has_modifier()) {
            self.cycle = None;
        }
        self.devices.retain(|device| device.hotkey.has_modifier());
        if self.cycle == Some(self.open_panel) {
            self.cycle = None;
        }
        // Sets, not lists: an imported or hand-edited document may hold
        // thousands of bindings, and this runs on the reducer.
        let mut taken: std::collections::HashSet<HotkeyConfig> =
            std::iter::once(self.open_panel).chain(self.cycle).collect();
        let mut seen: std::collections::HashSet<EndpointId> = std::collections::HashSet::new();
        self.devices.retain(|device| {
            let keep = !taken.contains(&device.hotkey) && !seen.contains(&device.endpoint_id);
            if keep {
                taken.insert(device.hotkey);
                seen.insert(device.endpoint_id.clone());
            }
            keep
        });
        before != (self.open_panel, self.cycle, self.devices.len())
    }
}

/// Which light/dark variant of the interface's colours to use.
///
/// `System` follows the "app mode" Windows reports for applications (the
/// `AppsUseLightTheme` value under the current user's `Personalize` key), so
/// the overlay and the corner widget change along with the rest of the
/// desktop. `Light` and `Dark` pin one variant regardless of that setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

/// One of the interface's colour presets.
///
/// Each preset is a light and a dark table of the same colour tokens, so
/// switching changes colour only; [`ThemeMode`] picks which of the two
/// tables is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeId {
    #[default]
    Violet,
    Midnight,
    Graphite,
    Sakura,
    Ember,
    Forest,
}

impl ThemeId {
    /// Every preset, in the order a picker lists them.
    pub const ALL: [ThemeId; 6] = [
        ThemeId::Violet,
        ThemeId::Midnight,
        ThemeId::Graphite,
        ThemeId::Sakura,
        ThemeId::Ember,
        ThemeId::Forest,
    ];

    /// The name shown to the user.
    pub fn name(self) -> &'static str {
        match self {
            ThemeId::Violet => "Violet",
            ThemeId::Midnight => "Midnight",
            ThemeId::Graphite => "Graphite",
            ThemeId::Sakura => "Sakura",
            ThemeId::Ember => "Ember",
            ThemeId::Forest => "Forest",
        }
    }
}

/// An accent colour that replaces the active theme's own.
///
/// Stored as `Option<AccentId>`: `None` keeps the theme's accent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccentId {
    Violet,
    Cyan,
    Mint,
    Orange,
    Rose,
    Gold,
    Sky,
}

impl AccentId {
    /// Every accent, in the order a picker lists them.
    pub const ALL: [AccentId; 7] = [
        AccentId::Violet,
        AccentId::Cyan,
        AccentId::Mint,
        AccentId::Orange,
        AccentId::Rose,
        AccentId::Gold,
        AccentId::Sky,
    ];

    /// The name shown to the user.
    pub fn name(self) -> &'static str {
        match self {
            AccentId::Violet => "Violet",
            AccentId::Cyan => "Cyan",
            AccentId::Mint => "Mint",
            AccentId::Orange => "Orange",
            AccentId::Rose => "Rose",
            AccentId::Gold => "Gold",
            AccentId::Sky => "Sky",
        }
    }

    /// Position in [`AccentId::ALL`].
    pub fn index(self) -> usize {
        self as usize
    }
}

/// The language the interface is shown in.
///
/// `System` follows the Windows display language, falling back to English
/// when that is not one the interface is translated into. The others pin
/// one language regardless of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Language {
    #[default]
    System,
    English,
    Turkish,
    German,
    French,
    Spanish,
}

impl Language {
    /// Every choice, in the order a picker lists them.
    pub const ALL: [Language; 6] = [
        Language::System,
        Language::English,
        Language::Turkish,
        Language::German,
        Language::French,
        Language::Spanish,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RoleSet {
    pub console: bool,
    pub multimedia: bool,
    pub communications: bool,
}

impl RoleSet {
    pub fn all() -> Self {
        Self {
            console: true,
            multimedia: true,
            communications: true,
        }
    }
}

impl RoleSet {
    /// Whether no role at all is selected.
    pub fn is_empty(&self) -> bool {
        !(self.console || self.multimedia || self.communications)
    }
}

/// The default playback endpoint for each of the three roles Windows keeps
/// apart. `None` where there is none, or it is not known yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleDefaults {
    pub console: Option<EndpointId>,
    pub multimedia: Option<EndpointId>,
    pub communications: Option<EndpointId>,
}

impl RoleDefaults {
    pub fn get(&self, role: Role) -> Option<&EndpointId> {
        match role {
            Role::Console => self.console.as_ref(),
            Role::Multimedia => self.multimedia.as_ref(),
            Role::Communications => self.communications.as_ref(),
        }
    }

    /// Records `id` for `role`. Returns whether anything changed.
    pub fn set(&mut self, role: Role, id: Option<EndpointId>) -> bool {
        let slot = match role {
            Role::Console => &mut self.console,
            Role::Multimedia => &mut self.multimedia,
            Role::Communications => &mut self.communications,
        };
        let changed = slot.as_deref() != id.as_deref();
        *slot = id;
        changed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointState {
    Active,
    Disabled,
    NotPresent,
    Unplugged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Active,
    Inactive,
    Expired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectReason {
    DeviceRemoval,
    ServerShutdown,
    FormatChanged,
    SessionLogoff,
    SessionDisconnected,
    ExclusiveModeOverride,
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub instance: SessionInstanceId,
    pub process: ProcessKey,
    /// Id of the process that owns the session, as the audio service reports
    /// it. Not an identity — ids are reused — only a handle a UI can use to
    /// look the running process up (for its icon) while the session is live.
    pub pid: u32,
    pub endpoint: EndpointId,
    pub volume: f32,
    pub muted: bool,
    /// Whether the session is playing (or recording) when it is hooked. An
    /// expired session is never hooked.
    pub state: SessionState,
}

#[derive(Debug, Clone)]
pub struct EndpointView {
    pub id: EndpointId,
    pub friendly_name: Arc<str>,
    pub state: EndpointState,
    /// Playback or recording, or `None` when the device would not say. Only
    /// an endpoint known to be for playback is ever switched or cycled to.
    pub flow: Option<DataFlow>,
}

#[derive(Debug, Clone)]
pub struct SessionView {
    pub instance: SessionInstanceId,
    pub process: ProcessKey,
    /// See [`SessionInfo::pid`].
    pub pid: u32,
    pub endpoint: EndpointId,
    pub volume: f32,
    pub muted: bool,
    pub state: SessionState,
}

#[derive(Debug, Clone)]
pub enum CoreError {
    ComInitFailed(String),
    DeviceEnumerationFailed(String),
    Other(String),
}

pub enum AudioEvent {
    DefaultEndpointChanged {
        flow: DataFlow,
        role: Role,
        id: Option<EndpointId>,
    },
    /// An endpoint's state changed. Windows reports this for recording
    /// devices as well as playback ones; `flow` says which.
    EndpointStateChanged {
        id: EndpointId,
        state: EndpointState,
        flow: Option<DataFlow>,
    },
    /// An endpoint appeared. `friendly_name` is the display name read from
    /// the device itself, so a consumer never has to invent one: an endpoint
    /// seen for the first time still gets a readable label rather than its
    /// id. Windows reports recording devices here too; `flow` says which.
    ///
    /// Windows announces a device when it is installed or paired, connected
    /// or not; `state` says which, and a device that is not active has not
    /// arrived in any sense a user would mean.
    EndpointAdded {
        id: EndpointId,
        friendly_name: Arc<str>,
        flow: Option<DataFlow>,
        state: EndpointState,
    },
    EndpointRemoved(EndpointId),
    SessionCreated {
        endpoint: EndpointId,
        session: SessionInfo,
    },
    SessionVolumeChanged {
        instance: SessionInstanceId,
        volume: f32,
        muted: bool,
        own_change: bool,
    },
    /// A session's level as read back by a resync (`ResyncEndpoint`), not a
    /// change anyone just made. A locked level is not put back on it: the
    /// restore queued with the resync already does that.
    SessionVolumeRead {
        instance: SessionInstanceId,
        volume: f32,
        muted: bool,
    },
    /// The outcome of `SetProcessEndpoint` (`endpoint` is `Some`) or
    /// `ClearProcessEndpoint` (`None`). `applied` only when Windows took the
    /// write for both roles; a command refused because the pid no longer
    /// holds a live session of `process` is reported as not applied.
    ///
    /// `request` is the id the command carried; only the result of the
    /// newest request for an application counts.
    ProcessRouteResult {
        pid: u32,
        process: ProcessKey,
        endpoint: Option<EndpointId>,
        request: u64,
        applied: bool,
    },
    SessionStateChanged {
        instance: SessionInstanceId,
        state: SessionState,
    },
    SessionDisconnected {
        instance: SessionInstanceId,
        reason: DisconnectReason,
    },
    CoreError(CoreError),
}

pub enum CoreCommand {
    ApplySessionVolume {
        instance: SessionInstanceId,
        volume: f32,
        muted: bool,
    },
    SetDefaultEndpoint {
        id: EndpointId,
        roles: RoleSet,
    },
    ResyncEndpoint(EndpointId),
    /// Ask Windows to play this process on `endpoint` (per-app routing,
    /// behind the `app-routing` feature). Dropped when routing is
    /// unavailable.
    ///
    /// `process` is what the pid is expected to run: the core writes nothing
    /// unless the pid still holds a live session of it, so a pid reused by
    /// another program is never routed.
    ///
    /// `request` identifies the preference this carries out, and comes back
    /// in `AudioEvent::ProcessRouteResult`.
    SetProcessEndpoint {
        pid: u32,
        process: ProcessKey,
        endpoint: EndpointId,
        request: u64,
    },
    /// Remove this process's per-app output, so it follows the default again.
    /// Checked against `process` the same way.
    ClearProcessEndpoint {
        pid: u32,
        process: ProcessKey,
        request: u64,
    },
    Shutdown,
}

pub enum UiCommand {
    /// Make a present device the default for its own flow: a playback
    /// device the default output, a recording device the default input.
    /// Refused for a device that is not present or whose flow is unknown.
    SwitchEndpoint(EndpointId),
    SetSessionVolume {
        endpoint: EndpointId,
        process: ProcessKey,
        volume: f32,
    },
    SetSessionMute {
        endpoint: EndpointId,
        process: ProcessKey,
        muted: bool,
    },
    ForgetProfileEntry {
        endpoint: EndpointId,
        process: ProcessKey,
    },
    /// Hold an application's saved level on a device: a change made outside
    /// Resonance is put back. Ignored for a process without a stable name.
    SetVolumeLock {
        endpoint: EndpointId,
        process: ProcessKey,
        locked: bool,
    },
    /// The output an application plays on, or `None` to follow the default.
    /// Refused while routing is unavailable, for a device that is not a
    /// present playback device, and for a process without a stable name.
    SetPreferredEndpoint {
        process: ProcessKey,
        endpoint: Option<EndpointId>,
    },
    /// The panel's shortcut. Refused if another shortcut already uses it.
    SetHotkey(HotkeyConfig),
    /// The "next device" shortcut, or `None` to remove it. Refused if
    /// another shortcut already uses the combination.
    SetCycleHotkey(Option<HotkeyConfig>),
    /// One device's shortcut, or `None` to remove it. Refused if another
    /// shortcut already uses the combination.
    SetDeviceHotkey {
        endpoint: EndpointId,
        hotkey: Option<HotkeyConfig>,
    },
    SetAutostart(bool),
    SetThemeMode(ThemeMode),
    SetTheme(ThemeId),
    /// `None` returns to the theme's own accent.
    SetAccent(Option<AccentId>),
    SetLanguage(Language),
    SetWidgetVisible(bool),
    SetWidgetPosition(f32, f32),
    /// Whether to ask GitHub, at most once a day at startup, whether a newer
    /// release exists. Off until the user turns it on.
    SetCheckForUpdates(bool),
    /// An update check got an answer from GitHub at this time, in whole
    /// seconds since the Unix epoch: the next one is due a day later.
    UpdateChecked(u64),
    /// An update check found this release, newer than the running build:
    /// it is announced once, and still shown as available after a restart.
    UpdateFound(String),
    /// One flow's device priority rule: whether it is on, and the devices
    /// it prefers, most wanted first. Replaces the flow's whole list; a
    /// device of the other flow, one of unknown flow, a repeat and anything
    /// past [`MAX_PRIORITY_DEVICES`] are dropped. A change starts the rule
    /// afresh: a choice made by hand stops holding it back, and it applies
    /// at once.
    SetDevicePriority {
        flow: DataFlow,
        enabled: bool,
        devices: Vec<EndpointId>,
    },
    /// Remove saved entries not seen for this many days, now and from then
    /// on; zero turns the cleanup off. Other values are brought into
    /// [`PRUNE_DAYS_MIN`]`..=`[`PRUNE_DAYS_MAX`].
    SetPruneAfterDays(u32),
    /// Write the saved profiles as an export document and send it back on
    /// `reply`; refused with [`ImportProblem::TooLarge`] when the document
    /// could not be imported again.
    ExportProfiles {
        include_settings: bool,
        reply: Sender<Result<String, ImportProblem>>,
    },
    /// Read an export (or a bare backup) and say what importing it would do,
    /// without changing anything.
    PreviewImport {
        document: Arc<str>,
        reply: Sender<Result<ImportSummary, ImportProblem>>,
    },
    /// Import an export (or a bare backup), store the result at once and say
    /// what it did once the store has been written; a write that fails is
    /// answered with [`ImportProblem::NotSaved`].
    ImportProfiles {
        document: Arc<str>,
        mode: ImportMode,
        import_settings: bool,
        reply: Sender<Result<ImportOutcome, ImportProblem>>,
    },
    ToggleOverlay,
    Quit,
}

/// Fewest days a saved entry is kept without being seen.
pub const PRUNE_DAYS_MIN: u32 = 7;
/// Most days a saved entry is kept without being seen, short of never
/// removing it.
pub const PRUNE_DAYS_MAX: u32 = 365;
/// `prune_after_days` that turns the cleanup off.
pub const PRUNE_DAYS_OFF: u32 = 0;

/// The largest export document, in bytes, that is written or read. Shared
/// by both directions, so whatever is exported can be imported again.
pub const MAX_DOCUMENT_BYTES: usize = 8 * 1024 * 1024;

/// Brings a cleanup age into bounds. Zero, which turns the cleanup off, is
/// kept.
pub fn clamp_prune_days(days: u32) -> u32 {
    if days == PRUNE_DAYS_OFF {
        PRUNE_DAYS_OFF
    } else {
        days.clamp(PRUNE_DAYS_MIN, PRUNE_DAYS_MAX)
    }
}

/// How an import meets the profiles already saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportMode {
    /// Add the file's entries, replacing the same application on the same
    /// device, and keep the rest.
    Merge,
    /// Drop every saved entry and keep only the file's.
    Replace,
}

/// What an import holds, counted against the profiles saved now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportSummary {
    pub endpoints: usize,
    pub entries: usize,
    pub new_entries: usize,
    pub replaced_entries: usize,
    pub has_settings: bool,
    /// Applications that would play on another output (or be released to
    /// the default) after a Merge.
    pub changed_routes: usize,
    /// The same after a Replace, which also releases every preference the
    /// file leaves out.
    pub replace_routes: usize,
}

/// Why a document cannot be imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportProblem {
    NotJson,
    WrongFormat,
    UnsupportedVersion(u32),
    /// Nothing in the document could be used.
    Empty,
    /// More than a profile document can hold: too many bytes, devices,
    /// entries or rules.
    TooLarge,
    /// The import was applied but the store could not be written.
    NotSaved,
}

/// The settings an import put into effect, for the interface to apply to
/// what it holds itself: the shortcuts, the theme, the corner widget.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedSettings {
    pub hotkey: HotkeyConfig,
    pub cycle_hotkey: Option<HotkeyConfig>,
    pub device_hotkeys: Vec<DeviceHotkey>,
    pub autostart: bool,
    pub widget_visible: bool,
    pub theme_mode: ThemeMode,
    pub theme_id: ThemeId,
    pub accent_override: Option<AccentId>,
    pub language: Language,
    pub check_for_updates: bool,
}

/// What an import did.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportOutcome {
    pub summary: ImportSummary,
    /// The settings now in effect, when the import replaced them.
    pub settings: Option<ImportedSettings>,
}

/// Most devices one priority list holds.
pub const MAX_PRIORITY_DEVICES: usize = 32;

/// A device in a priority list, or one that could be added to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriorityDevice {
    pub id: EndpointId,
    /// The name it has now, or the one it last had when it is not here.
    pub name: Arc<str>,
    /// Whether it is connected and enabled, so the rule can pick it.
    pub present: bool,
}

/// What a priority rule is doing right now.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PriorityStatus {
    /// The rule is off.
    #[default]
    Off,
    /// The rule is on but lists no device.
    Empty,
    /// None of the listed devices is connected; Windows keeps its choice.
    NoneConnected,
    /// The first connected device in the list is the default, or is being
    /// made the default.
    Following(EndpointId),
    /// A default chosen by hand holds until a listed device arrives or
    /// leaves (or the chosen one leaves).
    Manual(EndpointId),
    /// The default kept changing, so the rule stands aside for a while.
    Paused,
}

/// One flow's priority rule as the interface shows it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PriorityView {
    pub enabled: bool,
    /// The list, most wanted first; a device that is not connected stays.
    pub devices: Vec<PriorityDevice>,
    /// Every other device of the flow this machine knows, present or
    /// remembered, by name: what can be added.
    pub others: Vec<PriorityDevice>,
    pub status: PriorityStatus,
}

/// Something a priority rule did that is worth telling the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PriorityEvent {
    /// Windows confirmed the switch the rule asked for.
    Switched {
        flow: DataFlow,
        endpoint: EndpointId,
        name: Arc<str>,
    },
    /// The default kept changing; the rule stands aside for a while.
    Paused { flow: DataFlow },
}

/// Both priority rules, and what they last did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PrioritySnapshot {
    pub outputs: PriorityView,
    pub inputs: PriorityView,
    pub last_event: Option<PriorityEvent>,
    /// Moves each time a rule records a new `last_event`.
    pub sequence: u64,
}

impl PrioritySnapshot {
    /// The rule for `flow`.
    pub fn view(&self, flow: DataFlow) -> &PriorityView {
        match flow {
            DataFlow::Render => &self.outputs,
            DataFlow::Capture => &self.inputs,
        }
    }
}

/// One saved profile entry: the level an application gets on an endpoint.
#[derive(Debug, Clone)]
pub struct SavedEntryView {
    pub endpoint: EndpointId,
    pub process: ProcessKey,
    pub volume: f32,
    pub muted: bool,
    /// A change made outside Resonance is put back to this level.
    pub locked: bool,
    /// When the application was last seen on the device or its level last
    /// set, in seconds since the Unix epoch; `None` when unknown.
    pub seen_at: Option<u64>,
}

/// An application's preferred output device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppRoute {
    pub process: ProcessKey,
    pub endpoint: EndpointId,
}

#[derive(Clone)]
pub struct Snapshot {
    /// The playback devices present, sorted by name.
    pub endpoints: Arc<[EndpointView]>,
    /// The recording devices present, sorted by name. Kept apart from
    /// `endpoints` so that everything that only ever deals with playback
    /// (the corner widget, the tray, the device shortcuts) cannot pick a
    /// microphone by accident.
    pub capture_endpoints: Arc<[EndpointView]>,
    /// Every device the profile store remembers, present or not, plus every
    /// present one, sorted by name. One that is not present carries
    /// [`EndpointState::NotPresent`]. This is what lets a shortcut be bound to
    /// a device that is unplugged right now, and named when it is pressed.
    pub known_endpoints: Arc<[EndpointView]>,
    /// The default playback device (multimedia role).
    pub default_endpoint: Option<EndpointId>,
    /// The default recording device (multimedia role), as far as it is known.
    pub capture_default: Option<EndpointId>,
    /// The default recording device per role, as far as it is known.
    pub capture_role_defaults: RoleDefaults,
    /// The default playback endpoint per role, as far as it is known.
    pub role_defaults: RoleDefaults,
    /// Counts every change to `role_defaults`. Unlike `revision`, which any
    /// change moves, this one moving means Windows reported a new default
    /// for some role.
    pub role_sequence: u64,
    /// The roles a switch changes (`Settings.switch_roles`).
    pub switch_roles: RoleSet,
    /// Every live session, on playback and recording devices alike; each
    /// names the endpoint it belongs to.
    pub live_sessions: Arc<[SessionView]>,
    /// Every saved profile entry for the endpoints currently present, so a UI
    /// can tell a saved application from one that is only playing, and list
    /// what will apply to applications that are not playing yet.
    pub saved: Arc<[SavedEntryView]>,
    /// Whether the default endpoint can be changed from this application. When
    /// it cannot (the `switching` feature is off, or the system refused the
    /// interface at startup) Resonance runs in profile-only mode: levels still
    /// follow a default changed in Windows, but nothing offers to change it.
    pub switching_available: bool,
    /// Every application with a preferred output device, sorted by process.
    pub routes: Arc<[AppRoute]>,
    /// Whether an application's output can be chosen from this application
    /// (the `app-routing` feature, and Windows answering to it at startup).
    /// When it cannot, the panel shows the choice disabled.
    pub routing_available: bool,
    /// Saved entries not seen for this many days are removed; zero when the
    /// cleanup is off.
    pub prune_after_days: u32,
    /// Every saved entry, on every device present or not, by when it was last
    /// seen (seconds since the Unix epoch). Zero when that is unknown or the
    /// entry is never removed by a cleanup (it is locked, its application has
    /// rules, or it is playing). Enough to count what a cleanup would remove.
    pub stored_entries: Arc<[u64]>,
    /// How many devices hold at least one saved entry.
    pub stored_devices: usize,
    /// The settings the last import put into effect, for the interface to
    /// apply to what it holds itself (shortcuts, theme, corner icon).
    pub imported_settings: Option<Arc<ImportedSettings>>,
    /// Moves each time an import puts settings into effect; the interface
    /// applies `imported_settings` when it sees it move.
    pub settings_sequence: u64,
    /// The device priority rules, for the settings and the toast.
    pub priority: Arc<PrioritySnapshot>,
    pub revision: u64,
}

impl EndpointView {
    /// Whether this is a playback endpoint that is connected and enabled:
    /// the only kind a switch may target.
    pub fn can_play(&self) -> bool {
        self.is_active_for(DataFlow::Render)
    }

    /// Whether this is a recording endpoint that is connected and enabled.
    pub fn can_record(&self) -> bool {
        self.is_active_for(DataFlow::Capture)
    }

    /// Whether this endpoint is known to be of `flow`, connected and
    /// enabled. A device whose flow is unknown is neither.
    pub fn is_active_for(&self, flow: DataFlow) -> bool {
        self.flow == Some(flow) && self.state == EndpointState::Active
    }
}

impl Snapshot {
    /// The devices present for `flow`: the playback devices or the
    /// recording ones.
    pub fn devices(&self, flow: DataFlow) -> &[EndpointView] {
        match flow {
            DataFlow::Render => &self.endpoints,
            DataFlow::Capture => &self.capture_endpoints,
        }
    }

    /// The default device for `flow`.
    pub fn default_for(&self, flow: DataFlow) -> Option<&EndpointId> {
        match flow {
            DataFlow::Render => self.default_endpoint.as_ref(),
            DataFlow::Capture => self.capture_default.as_ref(),
        }
    }

    /// Whether a switch to `id`, a device of `flow`, has nothing left to do:
    /// every role a switch changes already has it as that flow's default.
    /// With no role configured, whether it is the multimedia default.
    pub fn holds_roles(&self, flow: DataFlow, id: &EndpointId) -> bool {
        let roles = self.switch_roles;
        if roles.is_empty() {
            return self.default_for(flow) == Some(id);
        }
        let defaults = match flow {
            DataFlow::Render => &self.role_defaults,
            DataFlow::Capture => &self.capture_role_defaults,
        };
        [
            (roles.console, Role::Console),
            (roles.multimedia, Role::Multimedia),
            (roles.communications, Role::Communications),
        ]
        .into_iter()
        .filter(|(selected, _)| *selected)
        .all(|(_, role)| defaults.get(role) == Some(id))
    }

    /// Whether `id` is one of the recording devices present.
    pub fn is_capture(&self, id: &EndpointId) -> bool {
        self.capture_endpoints
            .iter()
            .any(|endpoint| &endpoint.id == id)
    }

    /// Whether `id` is a connected playback device, usable right now.
    pub fn is_present(&self, id: &EndpointId) -> bool {
        self.endpoints
            .iter()
            .any(|endpoint| &endpoint.id == id && endpoint.can_play())
    }

    /// Whether a switch to `id` has nothing left to do: every role a switch
    /// changes already has `id` as its default. `false` when no role is
    /// configured, since nothing could then confirm a switch at all.
    pub fn roles_on(&self, id: &EndpointId) -> bool {
        let roles = self.switch_roles;
        if roles.is_empty() {
            return false;
        }
        [
            (roles.console, Role::Console),
            (roles.multimedia, Role::Multimedia),
            (roles.communications, Role::Communications),
        ]
        .into_iter()
        .filter(|(selected, _)| *selected)
        .all(|(_, role)| self.role_defaults.get(role) == Some(id))
    }

    /// The name to show for `id`: from the devices present, else from the
    /// ones the profile store remembers.
    pub fn endpoint_name(&self, id: &EndpointId) -> Option<Arc<str>> {
        self.endpoints
            .iter()
            .chain(self.known_endpoints.iter())
            .find(|endpoint| &endpoint.id == id)
            .map(|endpoint| endpoint.friendly_name.clone())
    }

    /// The device `process` prefers to play on, if it has one.
    pub fn route_for(&self, process: &str) -> Option<&EndpointId> {
        self.routes
            .iter()
            .find(|route| &*route.process == process)
            .map(|route| &route.endpoint)
    }

    /// Whether `process` has its level held on `endpoint`.
    pub fn is_locked(&self, endpoint: &EndpointId, process: &str) -> bool {
        self.saved
            .iter()
            .any(|entry| &entry.endpoint == endpoint && &*entry.process == process && entry.locked)
    }

    /// The device that holds the roles a switch changes: the default for the
    /// first configured role Windows has reported, multimedia first. With no
    /// role configured, the multimedia default. This is where "next device"
    /// moves on from, whichever roles are configured.
    pub fn switch_holder(&self) -> Option<&EndpointId> {
        self.default_holder(DataFlow::Render)
    }

    /// The device of `flow` that holds the roles a switch changes, the way
    /// [`Snapshot::switch_holder`] picks it: the default for the first
    /// configured role Windows has reported, multimedia first, else the
    /// multimedia default. This is the device a panel marks as the default,
    /// so the mark and the device line never name two different devices.
    pub fn default_holder(&self, flow: DataFlow) -> Option<&EndpointId> {
        let roles = self.switch_roles;
        let defaults = match flow {
            DataFlow::Render => &self.role_defaults,
            DataFlow::Capture => &self.capture_role_defaults,
        };
        [
            (roles.multimedia, Role::Multimedia),
            (roles.console, Role::Console),
            (roles.communications, Role::Communications),
        ]
        .into_iter()
        .filter(|(selected, _)| *selected)
        .find_map(|(_, role)| defaults.get(role))
        .or(self.default_for(flow))
    }

    /// The device the "next device" shortcut moves to from the default. See
    /// [`Snapshot::cycle_target_from`].
    pub fn cycle_target(&self) -> Option<&EndpointView> {
        self.cycle_target_from(self.default_endpoint.as_ref())
    }

    /// The device the "next device" shortcut moves to from `current`: the
    /// first present playback device after it, in the order the panel lists
    /// its tabs, wrapping around. With no `current` (or one that is not
    /// listed) it is the first present device; with `current` the only
    /// present device, it is `current` itself. `None` when no device is
    /// present at all.
    pub fn cycle_target_from(&self, current: Option<&EndpointId>) -> Option<&EndpointView> {
        let present = |endpoint: &&EndpointView| endpoint.can_play();
        let start = current.and_then(|current| {
            self.endpoints
                .iter()
                .position(|endpoint| &endpoint.id == current)
        });
        match start {
            Some(start) => self
                .endpoints
                .iter()
                .cycle()
                .skip(start + 1)
                .take(self.endpoints.len())
                .find(present),
            None => self.endpoints.iter().find(present),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The conflict check runs on the reducer over whatever a document
    /// holds; thousands of bindings must not take quadratic time.
    #[test]
    fn thousands_of_device_shortcuts_are_checked_at_once() {
        let mut shortcuts = ShortcutSet {
            devices: (0..40_000u32)
                .map(|i| DeviceHotkey {
                    endpoint_id: Arc::from(format!("device-{}", i % 30_000)),
                    hotkey: combo(1_000 + i % 20_000),
                })
                .collect(),
            ..ShortcutSet::default()
        };
        let started = std::time::Instant::now();
        assert!(shortcuts.drop_conflicts());
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(shortcuts.devices.len(), 20_000, "one per combination");
    }

    #[test]
    fn cleanup_ages_are_kept_in_bounds_and_zero_stays_off() {
        assert_eq!(clamp_prune_days(0), PRUNE_DAYS_OFF);
        assert_eq!(clamp_prune_days(1), PRUNE_DAYS_MIN);
        assert_eq!(clamp_prune_days(7), 7);
        assert_eq!(clamp_prune_days(90), 90);
        assert_eq!(clamp_prune_days(365), 365);
        assert_eq!(clamp_prune_days(366), PRUNE_DAYS_MAX);
        assert_eq!(clamp_prune_days(u32::MAX), PRUNE_DAYS_MAX);
    }

    fn combo(key: u32) -> HotkeyConfig {
        HotkeyConfig {
            ctrl: true,
            alt: false,
            shift: true,
            win: false,
            key,
        }
    }

    fn device(id: &str) -> ShortcutAction {
        ShortcutAction::SwitchTo(Arc::from(id))
    }

    #[test]
    fn a_combination_can_only_be_bound_once() {
        let mut set = ShortcutSet::default();
        assert_eq!(set.set(&device("a"), Some(combo(0x31))), Ok(true));

        // Another device, the cycle and the panel are all refused it.
        let taken = Err(ShortcutConflict::TakenBy(device("a")));
        assert_eq!(set.set(&device("b"), Some(combo(0x31))), taken);
        assert_eq!(
            set.set(&ShortcutAction::CycleDevice, Some(combo(0x31))),
            taken
        );
        assert_eq!(
            set.set(&ShortcutAction::OpenPanel, Some(combo(0x31))),
            taken
        );

        // And the panel's own combination is refused to everything else.
        let panel = HotkeyConfig::default();
        assert_eq!(
            set.set(&device("b"), Some(panel)),
            Err(ShortcutConflict::TakenBy(ShortcutAction::OpenPanel))
        );
        assert_eq!(set.devices.len(), 1, "nothing changed");
    }

    #[test]
    fn rebinding_a_shortcut_to_its_own_combination_is_no_change() {
        let mut set = ShortcutSet::default();
        set.set(&device("a"), Some(combo(0x31))).expect("free");
        assert_eq!(set.set(&device("a"), Some(combo(0x31))), Ok(false));
        assert_eq!(set.set(&device("a"), Some(combo(0x32))), Ok(true));
        assert_eq!(set.get(&device("a")), Some(combo(0x32)));
        assert_eq!(set.devices.len(), 1, "one entry per device");
    }

    #[test]
    fn clearing_unbinds_everything_but_the_panel() {
        let mut set = ShortcutSet::default();
        set.set(&device("a"), Some(combo(0x31))).expect("free");
        set.set(&ShortcutAction::CycleDevice, Some(combo(0x32)))
            .expect("free");

        assert_eq!(set.set(&device("a"), None), Ok(true));
        assert_eq!(set.set(&ShortcutAction::CycleDevice, None), Ok(true));
        assert_eq!(set.set(&ShortcutAction::OpenPanel, None), Ok(false));
        assert_eq!(set.set(&device("a"), None), Ok(false));
        assert_eq!(set.bindings().len(), 1);
        assert_eq!(set.open_panel, HotkeyConfig::default());

        // A freed combination can be bound again.
        assert_eq!(set.set(&device("b"), Some(combo(0x31))), Ok(true));
    }

    #[test]
    fn a_combination_without_a_modifier_is_never_bound() {
        let bare = HotkeyConfig {
            ctrl: false,
            alt: false,
            shift: false,
            win: false,
            key: 0x41,
        };
        let mut set = ShortcutSet::default();
        for action in [
            ShortcutAction::OpenPanel,
            ShortcutAction::CycleDevice,
            device("a"),
        ] {
            assert_eq!(
                set.set(&action, Some(bare)),
                Err(ShortcutConflict::NoModifier)
            );
        }

        // A stored document holding bare combinations loses them on load.
        let mut set = ShortcutSet {
            open_panel: bare,
            cycle: Some(bare),
            devices: vec![
                DeviceHotkey {
                    endpoint_id: Arc::from("a"),
                    hotkey: bare,
                },
                DeviceHotkey {
                    endpoint_id: Arc::from("b"),
                    hotkey: combo(0x31),
                },
            ],
        };
        assert!(set.drop_conflicts());
        assert_eq!(set.open_panel, HotkeyConfig::default());
        assert_eq!(set.cycle, None);
        let kept: Vec<&str> = set.devices.iter().map(|d| &*d.endpoint_id).collect();
        assert_eq!(kept, ["b"]);
    }

    #[test]
    fn hand_edited_conflicts_keep_the_first_binding() {
        let mut set = ShortcutSet {
            open_panel: HotkeyConfig::default(),
            cycle: Some(HotkeyConfig::default()),
            devices: vec![
                DeviceHotkey {
                    endpoint_id: Arc::from("a"),
                    hotkey: combo(0x31),
                },
                DeviceHotkey {
                    endpoint_id: Arc::from("b"),
                    hotkey: combo(0x31),
                },
                DeviceHotkey {
                    endpoint_id: Arc::from("a"),
                    hotkey: combo(0x33),
                },
                DeviceHotkey {
                    endpoint_id: Arc::from("c"),
                    hotkey: HotkeyConfig::default(),
                },
                DeviceHotkey {
                    endpoint_id: Arc::from("d"),
                    hotkey: combo(0x34),
                },
            ],
        };

        assert!(set.drop_conflicts());
        assert_eq!(set.cycle, None);
        let kept: Vec<&str> = set.devices.iter().map(|d| &*d.endpoint_id).collect();
        assert_eq!(kept, ["a", "d"]);
        assert_eq!(set.get(&device("a")), Some(combo(0x31)));
        assert!(!set.drop_conflicts(), "a clean set is left alone");
    }

    fn endpoint(id: &str, state: EndpointState) -> EndpointView {
        EndpointView {
            id: Arc::from(id),
            friendly_name: Arc::from(id.to_uppercase()),
            state,
            flow: Some(DataFlow::Render),
        }
    }

    fn microphone(id: &str) -> EndpointView {
        EndpointView {
            flow: Some(DataFlow::Capture),
            ..endpoint(id, EndpointState::Active)
        }
    }

    fn snapshot(endpoints: Vec<EndpointView>, default: Option<&str>) -> Snapshot {
        Snapshot {
            endpoints: endpoints.into(),
            capture_endpoints: Arc::from(Vec::new()),
            known_endpoints: Arc::from(Vec::new()),
            default_endpoint: default.map(Arc::from),
            capture_default: None,
            capture_role_defaults: RoleDefaults::default(),
            role_defaults: RoleDefaults::default(),
            role_sequence: 0,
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
            priority: Arc::default(),
            revision: 1,
        }
    }

    fn target(snapshot: &Snapshot) -> Option<&str> {
        snapshot.cycle_target().map(|endpoint| &*endpoint.id)
    }

    #[test]
    fn cycling_moves_to_the_next_present_device_and_wraps() {
        let active = EndpointState::Active;
        let devices = || {
            vec![
                endpoint("a", active),
                endpoint("b", EndpointState::Unplugged),
                endpoint("c", active),
                endpoint("d", EndpointState::Disabled),
            ]
        };

        assert_eq!(target(&snapshot(devices(), Some("a"))), Some("c"));
        assert_eq!(target(&snapshot(devices(), Some("c"))), Some("a"), "wraps");
        assert_eq!(target(&snapshot(devices(), None)), Some("a"));
        assert_eq!(target(&snapshot(devices(), Some("gone"))), Some("a"));
        assert_eq!(
            target(&snapshot(vec![endpoint("a", active)], Some("a"))),
            Some("a"),
            "a lone device cycles to itself"
        );
        assert_eq!(
            target(&snapshot(
                vec![endpoint("b", EndpointState::Unplugged)],
                None
            )),
            None
        );
    }

    /// A microphone plugged in while running is an active endpoint too, but
    /// it is never a playback device to cycle to or switch to.
    #[test]
    fn cycling_skips_recording_devices() {
        let devices = vec![
            endpoint("a", EndpointState::Active),
            microphone("m"),
            endpoint("c", EndpointState::Active),
        ];
        let snap = snapshot(devices, Some("a"));
        assert_eq!(target(&snap), Some("c"));
        assert!(!snap.is_present(&Arc::from("m")));

        let snap = snapshot(vec![microphone("m")], None);
        assert_eq!(target(&snap), None);

        // A device whose flow could not be read is never taken for playback.
        let unknown = EndpointView {
            flow: None,
            ..endpoint("u", EndpointState::Active)
        };
        let snap = snapshot(
            vec![endpoint("a", EndpointState::Active), unknown],
            Some("a"),
        );
        assert_eq!(target(&snap), Some("a"));
        assert!(!snap.is_present(&Arc::from("u")));
    }

    /// A device that is the multimedia default but not the communications
    /// one still has a switch to make, for either flow.
    #[test]
    fn a_device_holds_the_roles_only_when_every_configured_role_is_on_it() {
        let mut snap = snapshot(vec![endpoint("a", EndpointState::Active)], Some("a"));
        snap.capture_endpoints = Arc::from(vec![microphone("m"), microphone("n")]);
        let m: EndpointId = Arc::from("m");
        snap.capture_default = Some(m.clone());
        snap.capture_role_defaults
            .set(Role::Console, Some(m.clone()));
        snap.capture_role_defaults
            .set(Role::Multimedia, Some(m.clone()));
        snap.capture_role_defaults
            .set(Role::Communications, Some(Arc::from("n")));
        assert!(!snap.holds_roles(DataFlow::Capture, &m), "calls are on n");
        snap.switch_roles.communications = false;
        assert!(snap.holds_roles(DataFlow::Capture, &m));
        snap.switch_roles = RoleSet::default();
        assert!(
            snap.holds_roles(DataFlow::Capture, &m),
            "the multimedia default"
        );
        assert!(!snap.holds_roles(DataFlow::Capture, &Arc::from("n")));
        assert_eq!(snap.default_holder(DataFlow::Capture), Some(&m));

        // With calls the only role a switch changes, the device holding
        // them is the one marked, and the one that holds the roles.
        snap.switch_roles = RoleSet {
            console: false,
            multimedia: false,
            communications: true,
        };
        let n: EndpointId = Arc::from("n");
        assert_eq!(snap.default_holder(DataFlow::Capture), Some(&n));
        assert!(snap.holds_roles(DataFlow::Capture, &n));
        assert!(!snap.holds_roles(DataFlow::Capture, &m));
    }

    /// Recording devices are a list of their own, with their own default,
    /// and are never taken for playback ones.
    #[test]
    fn each_flow_has_its_own_devices_and_default() {
        let mut snap = snapshot(vec![endpoint("a", EndpointState::Active)], Some("a"));
        snap.capture_endpoints = Arc::from(vec![microphone("m")]);
        snap.capture_default = Some(Arc::from("m"));

        let ids = |flow| -> Vec<&str> {
            snap.devices(flow)
                .iter()
                .map(|endpoint| &*endpoint.id)
                .collect()
        };
        assert_eq!(ids(DataFlow::Render), ["a"]);
        assert_eq!(ids(DataFlow::Capture), ["m"]);
        assert_eq!(
            snap.default_for(DataFlow::Render).map(|id| &**id),
            Some("a")
        );
        assert_eq!(
            snap.default_for(DataFlow::Capture).map(|id| &**id),
            Some("m")
        );
        assert!(snap.is_capture(&Arc::from("m")));
        assert!(!snap.is_capture(&Arc::from("a")));

        let mic = microphone("m");
        assert!(mic.can_record() && !mic.can_play());
        let speakers = endpoint("a", EndpointState::Active);
        assert!(speakers.can_play() && !speakers.can_record());
        let unplugged = EndpointView {
            state: EndpointState::Unplugged,
            ..microphone("u")
        };
        assert!(!unplugged.can_record());
        let unknown = EndpointView {
            flow: None,
            ..microphone("x")
        };
        assert!(!unknown.can_record() && !unknown.can_play());
        assert_eq!(DataFlow::default(), DataFlow::Render);
    }

    /// With only communications configured, the cycle moves on from where
    /// calls are, not from the multimedia default.
    #[test]
    fn cycling_moves_on_from_the_device_holding_the_configured_roles() {
        let active = EndpointState::Active;
        let mut snap = snapshot(
            vec![
                endpoint("a", active),
                endpoint("b", active),
                endpoint("c", active),
            ],
            Some("a"),
        );
        snap.role_defaults
            .set(Role::Multimedia, Some(Arc::from("a")));
        snap.role_defaults
            .set(Role::Communications, Some(Arc::from("b")));
        snap.switch_roles = RoleSet {
            console: false,
            multimedia: false,
            communications: true,
        };

        assert_eq!(snap.switch_holder().map(|id| &**id), Some("b"));
        let next = snap.cycle_target_from(snap.switch_holder());
        assert_eq!(next.map(|endpoint| &*endpoint.id), Some("c"));

        snap.switch_roles = RoleSet::all();
        assert_eq!(snap.switch_holder().map(|id| &**id), Some("a"));
    }

    #[test]
    fn a_device_has_the_roles_only_when_every_configured_role_is_on_it() {
        let mut snap = snapshot(vec![endpoint("a", EndpointState::Active)], Some("a"));
        let a: EndpointId = Arc::from("a");
        snap.role_defaults.set(Role::Console, Some(a.clone()));
        snap.role_defaults.set(Role::Multimedia, Some(a.clone()));
        snap.role_defaults
            .set(Role::Communications, Some(Arc::from("headset")));
        assert!(!snap.roles_on(&a), "calls are still on the headset");

        snap.switch_roles.communications = false;
        assert!(snap.roles_on(&a));

        snap.switch_roles = RoleSet::default();
        assert!(!snap.roles_on(&a), "no role configured confirms nothing");

        let mut defaults = RoleDefaults::default();
        assert!(defaults.set(Role::Console, Some(a.clone())));
        assert!(!defaults.set(Role::Console, Some(a)));
    }

    #[test]
    fn only_a_named_program_has_a_stable_identity() {
        assert!(has_stable_identity("spotify.exe"));
        assert!(!has_stable_identity("pid:4120"));
        assert!(!has_stable_identity(""));
    }

    #[test]
    fn routes_and_locks_are_read_per_application() {
        let mut snap = snapshot(vec![endpoint("a", EndpointState::Active)], Some("a"));
        snap.routes = Arc::from(vec![AppRoute {
            process: Arc::from("spotify.exe"),
            endpoint: Arc::from("b"),
        }]);
        snap.saved = Arc::from(vec![SavedEntryView {
            endpoint: Arc::from("a"),
            process: Arc::from("spotify.exe"),
            volume: 0.4,
            muted: false,
            locked: true,
            seen_at: None,
        }]);
        assert_eq!(snap.route_for("spotify.exe").map(|id| &**id), Some("b"));
        assert_eq!(snap.route_for("discord.exe"), None);
        assert!(snap.is_locked(&Arc::from("a"), "spotify.exe"));
        assert!(!snap.is_locked(&Arc::from("b"), "spotify.exe"));
    }

    #[test]
    fn a_device_is_named_even_when_it_is_not_present() {
        let mut snap = snapshot(vec![endpoint("a", EndpointState::Active)], Some("a"));
        snap.known_endpoints = Arc::from(vec![endpoint("z", EndpointState::NotPresent)]);

        assert!(snap.is_present(&Arc::from("a")));
        assert!(!snap.is_present(&Arc::from("z")));
        assert_eq!(snap.endpoint_name(&Arc::from("z")).as_deref(), Some("Z"));
        assert_eq!(snap.endpoint_name(&Arc::from("q")), None);
    }
}
