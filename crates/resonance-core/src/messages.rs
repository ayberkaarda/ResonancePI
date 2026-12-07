use std::sync::Arc;

pub type EndpointId = Arc<str>;
pub type SessionInstanceId = Arc<str>;
pub type ProcessKey = Arc<str>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataFlow {
    Render,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
}

#[derive(Debug, Clone)]
pub struct EndpointView {
    pub id: EndpointId,
    pub friendly_name: Arc<str>,
    pub state: EndpointState,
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
    EndpointStateChanged {
        id: EndpointId,
        state: EndpointState,
    },
    /// A render endpoint appeared. `friendly_name` is the display name read
    /// from the device itself, so a consumer never has to invent one: an
    /// endpoint seen for the first time still gets a readable label rather
    /// than its id.
    EndpointAdded {
        id: EndpointId,
        friendly_name: Arc<str>,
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
    Shutdown,
}

pub enum UiCommand {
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
    SetHotkey(HotkeyConfig),
    SetAutostart(bool),
    SetThemeMode(ThemeMode),
    SetTheme(ThemeId),
    /// `None` returns to the theme's own accent.
    SetAccent(Option<AccentId>),
    SetWidgetVisible(bool),
    SetWidgetPosition(f32, f32),
    ToggleOverlay,
    Quit,
}

/// One saved profile entry: the level an application gets on an endpoint.
#[derive(Debug, Clone)]
pub struct SavedEntryView {
    pub endpoint: EndpointId,
    pub process: ProcessKey,
    pub volume: f32,
    pub muted: bool,
}

#[derive(Clone)]
pub struct Snapshot {
    pub endpoints: Arc<[EndpointView]>,
    pub default_endpoint: Option<EndpointId>,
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
    pub revision: u64,
}
