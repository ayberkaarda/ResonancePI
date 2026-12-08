//! The opt-in update check: one HTTPS request to GitHub's releases API that
//! says whether a newer release than this build exists.
//!
//! Off until the user turns it on. When it is on, it runs a little after
//! startup and then about once a day (when the last answer is 20 hours old)
//! for as long as Resonance runs; the settings view's "Check now" runs it at
//! any time. It never downloads or installs anything: a newer release is named in
//! the settings view, with a link that opens its page in the browser, and
//! announced once with a toast.
//!
//! What GitHub is sent is one `GET` of [`API_PATH`] on [`API_HOST`] over
//! HTTPS, with the `User-Agent` [`USER_AGENT`] (the product's name and
//! version, and nothing that tells one installation from another), the two
//! headers GitHub's API documents, no cookies and no credentials. Redirects
//! are not followed. The system's proxy settings apply, so Windows may first
//! look for a proxy (WPAD, a PAC file) and send the request through one. See
//! ADR-0009.
//!
//! The pure parts — reading a version, judging GitHub's answer, deciding
//! whether a check is due — are plain functions, tested without a network.
//! The request itself is [`Fetch`], made with WinHTTP on a thread of its own,
//! never on the interface's or the audio threads.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossbeam_channel::Sender;
use resonance_core::messages::UiCommand;
use serde_json::Value;

use crate::app::lock;
use crate::i18n::{self, Key};
use crate::toast::{Toast, ToastContent, Tone};
use crate::{wake, SharedSettings, Waker};

/// The host the check asks.
pub(crate) const API_HOST: &str = "api.github.com";
/// The one resource the check reads: the newest published release.
pub(crate) const API_PATH: &str = "/repos/ayberkaarda/ResonancePI/releases/latest";
/// What the request calls itself: the product and its version, the same for
/// every installation of a release.
pub(crate) const USER_AGENT: &str = concat!("Resonance/", env!("CARGO_PKG_VERSION"));
/// Where every release page lives. A link from GitHub's answer is opened only
/// when it starts here.
const RELEASE_PAGES: &str = "https://github.com/ayberkaarda/ResonancePI/releases/";
/// The newest release's page, for a release remembered from an earlier run.
pub(crate) const LATEST_RELEASE_PAGE: &str =
    "https://github.com/ayberkaarda/ResonancePI/releases/latest";
/// How long a check stays fresh. A little under a day, so a machine started
/// a little earlier each morning still checks every day, and never twice in
/// one working day.
pub(crate) const CHECK_INTERVAL: u64 = 20 * 60 * 60;
/// How long after startup the automatic check first looks, so a start at
/// sign-in does not race the network coming up.
const STARTUP_DELAY: Duration = Duration::from_secs(20);
/// How often the automatic check looks again while Resonance keeps running,
/// so a session that lasts for days still checks daily. Looking costs a
/// clock read; only a due check sends anything.
const RECHECK_EVERY: Duration = Duration::from_secs(60 * 60);
/// The largest answer read; a release's description and its assets are far
/// smaller.
pub(crate) const MAX_ANSWER_BYTES: usize = 1024 * 1024;

// ------------------------------------------------------------- versions

/// A semantic version, as a release tag carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    /// The pre-release identifiers (`rc.1`), empty for a release.
    pre: Vec<Identifier>,
}

/// One dot-separated pre-release identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Identifier {
    // Declared first: a numeric identifier sorts before any other.
    Number(u64),
    Text(String),
}

impl Version {
    /// Reads `1.2.3`, `v1.2.3`, `1.2.3-rc.1` or `1.2.3+build`; anything else
    /// is `None`. Build metadata is read and ignored, as semver orders it.
    pub(crate) fn parse(text: &str) -> Option<Version> {
        let text = text.strip_prefix(['v', 'V']).unwrap_or(text);
        let (text, build) = match text.split_once('+') {
            Some((text, build)) => (text, Some(build)),
            None => (text, None),
        };
        if let Some(build) = build {
            if !build.split('.').all(is_identifier) {
                return None;
            }
        }
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let mut numbers = core.split('.').map(number);
        let (major, minor, patch) = (numbers.next()??, numbers.next()??, numbers.next()??);
        if numbers.next().is_some() {
            return None;
        }
        let pre = match pre {
            None => Vec::new(),
            Some(pre) => pre
                .split('.')
                .map(|part| {
                    if !is_identifier(part) {
                        None
                    } else if part.bytes().all(|byte| byte.is_ascii_digit()) {
                        number(part).map(Identifier::Number)
                    } else {
                        Some(Identifier::Text(part.to_owned()))
                    }
                })
                .collect::<Option<Vec<_>>>()?,
        };
        Some(Version {
            major,
            minor,
            patch,
            pre,
        })
    }

    /// This build's version.
    pub(crate) fn current() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version {
            major: 0,
            minor: 0,
            patch: 0,
            pre: Vec::new(),
        })
    }

    /// Whether this is a pre-release (`1.2.3-rc.1`).
    pub(crate) fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }
}

/// A non-empty run of ASCII letters, digits and hyphens.
fn is_identifier(part: &str) -> bool {
    !part.is_empty()
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// A version number: digits only, without a leading zero unless it is zero.
fn number(part: &str) -> Option<u64> {
    let digits = !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let leading_zero = part.len() > 1 && part.starts_with('0');
    if digits && !leading_zero {
        part.parse().ok()
    } else {
        None
    }
}

impl Ord for Version {
    /// Semver precedence: the three numbers, then a release above any of
    /// its pre-releases, then the pre-release identifiers in turn.
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => std::cmp::Ordering::Equal,
                (true, false) => std::cmp::Ordering::Greater,
                (false, true) => std::cmp::Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        for (index, identifier) in self.pre.iter().enumerate() {
            f.write_str(if index == 0 { "-" } else { "." })?;
            match identifier {
                Identifier::Number(n) => write!(f, "{n}")?,
                Identifier::Text(text) => f.write_str(text)?,
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------- the answer

/// A release newer than this build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Release {
    pub(crate) version: Version,
    /// Its page on GitHub, which "Open release page" opens.
    pub(crate) page: String,
}

/// What came back from GitHub: the status, how many requests the rate limit
/// still allows, and the body (at most [`MAX_ANSWER_BYTES`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reply {
    pub(crate) status: u16,
    pub(crate) rate_limit_remaining: Option<u64>,
    pub(crate) body: Vec<u8>,
}

/// Why a check did not say whether there is a newer release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    /// GitHub could not be reached: no network, a name that did not
    /// resolve, a refused connection or a timeout.
    Offline,
    /// GitHub asked the check to wait (its rate limit for this address).
    RateLimited,
    /// GitHub answered with something the check could not use.
    Unexpected,
}

/// What a check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    UpToDate,
    Available(Release),
    Failed(Failure),
}

/// Reads the release a successful answer describes: `Ok(None)` for a draft or
/// a pre-release, which the check ignores, and [`Failure::Unexpected`] for an
/// answer it cannot read (not JSON, not an object, no usable tag).
pub(crate) fn parse_release(body: &[u8]) -> Result<Option<Release>, Failure> {
    let value: Value = serde_json::from_slice(body).map_err(|_| Failure::Unexpected)?;
    let release = value.as_object().ok_or(Failure::Unexpected)?;
    let flag = |name: &str| match release.get(name) {
        None | Some(Value::Null) => Ok(false),
        Some(value) => value.as_bool().ok_or(Failure::Unexpected),
    };
    if flag("draft")? || flag("prerelease")? {
        return Ok(None);
    }
    let version = release
        .get("tag_name")
        .and_then(Value::as_str)
        .and_then(Version::parse)
        .ok_or(Failure::Unexpected)?;
    if version.is_prerelease() {
        return Ok(None);
    }
    let page = release
        .get("html_url")
        .and_then(Value::as_str)
        .filter(|url| is_release_page(url))
        .unwrap_or(LATEST_RELEASE_PAGE)
        .to_owned();
    Ok(Some(Release { version, page }))
}

/// Whether `url` is one of this project's release pages, and nothing a
/// browser could read otherwise: under [`RELEASE_PAGES`], one or more
/// segments of letters, digits, `-`, `.`, `_` and `~`, none of them empty
/// or made of dots only (`.`, `..`), which a browser would resolve to
/// another path. No percent escape, backslash, query or fragment.
pub(crate) fn is_release_page(url: &str) -> bool {
    let Some(path) = url.strip_prefix(RELEASE_PAGES) else {
        return false;
    };
    let clean = |segment: &str| {
        !segment.is_empty()
            && !segment.bytes().all(|byte| byte == b'.')
            && segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte))
    };
    url.len() <= 300 && path.split('/').all(clean)
}

/// What a check's answer means for a build of version `current`.
pub(crate) fn judge(reply: Result<Reply, Failure>, current: &Version) -> Outcome {
    let reply = match reply {
        Ok(reply) => reply,
        Err(failure) => return Outcome::Failed(failure),
    };
    match reply.status {
        200 => match parse_release(&reply.body) {
            Ok(Some(release)) if release.version > *current => Outcome::Available(release),
            Ok(_) => Outcome::UpToDate,
            Err(failure) => Outcome::Failed(failure),
        },
        // No release has been published yet: nothing is newer.
        404 => Outcome::UpToDate,
        429 => Outcome::Failed(Failure::RateLimited),
        403 if reply.rate_limit_remaining == Some(0) => Outcome::Failed(Failure::RateLimited),
        _ => Outcome::Failed(Failure::Unexpected),
    }
}

// ------------------------------------------------------------ schedule

/// Whether the automatic check is due at `now`, given when a check last got
/// an answer (both in seconds since the Unix epoch): never checked,
/// [`CHECK_INTERVAL`] or more ago, or at a time still ahead of the clock, which only a clock that
/// was set back can leave behind and which would otherwise hold the check
/// back until that day comes.
pub(crate) fn is_due(last_checked: Option<u64>, now: u64) -> bool {
    match last_checked {
        None => true,
        Some(last) => last > now || now - last >= CHECK_INTERVAL,
    }
}

/// Seconds since the Unix epoch.
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

// ---------------------------------------------------------------- state

/// What the settings view says about updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Status {
    /// No check has run since startup, and none found a newer release
    /// before.
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Failed(Failure),
}

/// The update check's setting and what it has done, shared by the settings
/// view, the snapshot bridge (which applies an import's setting) and the
/// thread a check runs on.
pub(crate) struct Updates {
    enabled: AtomicBool,
    /// When a check last got an answer.
    last_checked: Mutex<Option<u64>>,
    /// The newest release a check has found.
    known: Mutex<Option<String>>,
    status: Mutex<Status>,
}

impl Default for Updates {
    fn default() -> Self {
        Self::new(false, None, None)
    }
}

impl Updates {
    /// The setting, when a check last got an answer and the newest release
    /// one found, as stored. A release found on an earlier run that is still
    /// newer than this build is shown as available from the start.
    pub(crate) fn new(enabled: bool, last_checked: Option<u64>, known: Option<String>) -> Self {
        let status = known_release(known.as_deref()).map_or(Status::Idle, Status::Available);
        Self {
            enabled: AtomicBool::new(enabled),
            last_checked: Mutex::new(last_checked),
            known: Mutex::new(known),
            status: Mutex::new(status),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Changes the setting. Returns whether it changed.
    pub(crate) fn set_enabled(&self, enabled: bool) -> bool {
        self.enabled.swap(enabled, Ordering::Relaxed) != enabled
    }

    pub(crate) fn status(&self) -> Status {
        lock(&self.status).clone()
    }

    #[cfg(test)]
    pub(crate) fn set_status(&self, status: Status) {
        *lock(&self.status) = status;
    }

    /// The release a check found earlier, if it is still newer than this
    /// build.
    fn known_release(&self) -> Option<Release> {
        known_release(lock(&self.known).as_deref())
    }

    /// Whether the automatic check should run at `now`.
    fn due(&self, now: u64) -> bool {
        self.enabled() && is_due(*lock(&self.last_checked), now)
    }

    /// Marks a check as running, unless one already is. Returns whether it
    /// was marked, and so whether the caller runs it.
    fn begin(&self) -> bool {
        let mut status = lock(&self.status);
        if *status == Status::Checking {
            return false;
        }
        *status = Status::Checking;
        true
    }
}

/// `known`, a release a check found, if it is newer than this build; its
/// page is the newest release's.
fn known_release(known: Option<&str>) -> Option<Release> {
    known
        .and_then(Version::parse)
        .filter(|version| *version > Version::current())
        .map(|version| Release {
            version,
            page: LATEST_RELEASE_PAGE.to_owned(),
        })
}

// ------------------------------------------------------------ the check

/// Asks GitHub for the newest release.
pub(crate) trait Fetch: Send + Sync {
    fn fetch(&self) -> Result<Reply, Failure>;
}

/// Whether a check runs by itself or because the user asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trigger {
    Automatic,
    Manual,
}

/// Runs checks on a thread of their own and reports what they found: to the
/// settings view (through [`Updates`] and a repaint), to the backend, which
/// stores when a check got an answer and the release it found, and once per
/// release with a toast.
#[derive(Clone)]
pub(crate) struct Checker {
    shared: Arc<SharedSettings>,
    tx: Sender<UiCommand>,
    waker: Waker,
    toast: Option<Arc<Toast>>,
    fetch: Arc<dyn Fetch>,
}

impl Checker {
    /// A checker that asks GitHub with WinHTTP.
    pub(crate) fn new(
        shared: Arc<SharedSettings>,
        tx: Sender<UiCommand>,
        waker: Waker,
        toast: Option<Arc<Toast>>,
    ) -> Self {
        Self::with_fetch(shared, tx, waker, toast, Arc::new(winhttp::WinHttp))
    }

    pub(crate) fn with_fetch(
        shared: Arc<SharedSettings>,
        tx: Sender<UiCommand>,
        waker: Waker,
        toast: Option<Arc<Toast>>,
        fetch: Arc<dyn Fetch>,
    ) -> Self {
        Self {
            shared,
            tx,
            waker,
            toast,
            fetch,
        }
    }

    /// Checks now, on a thread of its own, unless a check is already
    /// running. The user asked, so it runs whether or not the automatic
    /// check is on.
    pub(crate) fn check_now(&self) {
        if !self.shared.updates.begin() {
            return;
        }
        let checker = self.clone();
        self.spawn(move || checker.run(Trigger::Manual));
        wake(&self.waker);
    }

    /// Starts the automatic check's thread: a little after startup, and
    /// every [`RECHECK_EVERY`] after that, it checks when the switch is on
    /// and a check is due. It sleeps in between and lives as long as the
    /// process.
    pub(crate) fn start_automatic(&self) {
        let checker = self.clone();
        self.spawn(move || {
            std::thread::sleep(STARTUP_DELAY);
            loop {
                checker.automatic();
                std::thread::sleep(RECHECK_EVERY);
            }
        });
    }

    /// One look of the automatic check, on the calling thread: checks when
    /// the switch is on, a check is due and none is running. Returns whether
    /// it checked.
    pub(crate) fn automatic(&self) -> bool {
        let updates = &self.shared.updates;
        if !(updates.due(unix_now()) && updates.begin()) {
            return false;
        }
        wake(&self.waker);
        self.run(Trigger::Automatic);
        true
    }

    fn spawn(&self, work: impl FnOnce() + Send + 'static) {
        let spawned = std::thread::Builder::new()
            .name("resonance-update-check".into())
            .spawn(work);
        if let Err(err) = spawned {
            tracing::warn!(error = %err, "could not start the update check");
            let mut status = lock(&self.shared.updates.status);
            if *status == Status::Checking {
                *status = Status::Failed(Failure::Unexpected);
            }
        }
    }

    /// One check, on the calling thread, already marked as running.
    pub(crate) fn run(&self, trigger: Trigger) {
        let reply = self.fetch.fetch();
        // Only an answer counts as a check: one that never reached GitHub
        // is tried again at the automatic check's next look rather than a
        // day later.
        let answered = reply.is_ok();
        let outcome = judge(reply, &Version::current());
        tracing::info!(?outcome, ?trigger, "update check finished");
        let updates = &self.shared.updates;
        if answered {
            let now = unix_now();
            *lock(&updates.last_checked) = Some(now);
            self.send(UiCommand::UpdateChecked(now));
        }
        if let Outcome::Available(release) = &outcome {
            let version = release.version.to_string();
            let new = lock(&updates.known).as_deref() != Some(version.as_str());
            if new {
                *lock(&updates.known) = Some(version.clone());
                self.send(UiCommand::UpdateFound(version.clone()));
                // The user who asked is looking at the answer already.
                if trigger == Trigger::Automatic {
                    self.announce(&version);
                }
            }
        }
        let status = match outcome {
            Outcome::UpToDate => Status::UpToDate,
            Outcome::Available(release) => Status::Available(release),
            // A check that failed says nothing new about a release already
            // known to be newer: it stays shown, link and all.
            Outcome::Failed(failure) => updates
                .known_release()
                .map_or(Status::Failed(failure), Status::Available),
        };
        *lock(&updates.status) = status;
        wake(&self.waker);
    }

    fn announce(&self, version: &str) {
        let Some(toast) = &self.toast else { return };
        let lang = self.shared.lang();
        toast.show(ToastContent {
            caption: i18n::tr(lang, Key::ToastUpdateAvailable).to_owned(),
            title: i18n::fmt(lang, Key::ToastUpdateVersion, &[version]),
            tone: Tone::Note,
        });
    }

    fn send(&self, command: UiCommand) {
        if self.tx.send(command).is_err() {
            tracing::warn!("the backend had already stopped when an update check finished");
        }
    }
}

/// Opens a release page in the browser, on a short-lived thread of its own:
/// the shell may take a moment, and wants a single-threaded apartment the
/// interface's thread does not promise. Anything but one of this project's
/// release pages is refused.
pub(crate) fn open_release_page(url: &str) {
    if !is_release_page(url) {
        tracing::warn!("refused to open a page that is not a release page");
        return;
    }
    let url = url.to_owned();
    let spawned = std::thread::Builder::new()
        .name("resonance-open-page".into())
        .spawn(move || winhttp::open_in_browser(&url));
    if let Err(err) = spawned {
        tracing::warn!(error = %err, "could not open the release page");
    }
}

// --------------------------------------------------------------- WinHTTP

mod winhttp {
    use std::ffi::c_void;

    use windows::core::{w, HSTRING, PCWSTR};
    use windows::Win32::Networking::WinHttp::{
        WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
        WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
        WinHttpSetTimeouts, INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
        WINHTTP_AUTOLOGON_SECURITY_LEVEL_HIGH, WINHTTP_DISABLE_AUTHENTICATION,
        WINHTTP_DISABLE_COOKIES, WINHTTP_DISABLE_REDIRECTS, WINHTTP_FLAG_SECURE,
        WINHTTP_OPTION_AUTOLOGON_POLICY, WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_QUERY_CUSTOM,
        WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    };

    use super::{Failure, Fetch, Reply, API_HOST, API_PATH, MAX_ANSWER_BYTES, USER_AGENT};

    /// Resolving the name, connecting, sending and receiving each give up
    /// after this long, in milliseconds.
    const RESOLVE_TIMEOUT: i32 = 5_000;
    const CONNECT_TIMEOUT: i32 = 5_000;
    const SEND_TIMEOUT: i32 = 5_000;
    const RECEIVE_TIMEOUT: i32 = 10_000;

    /// The request's two headers besides the `User-Agent`, as GitHub's API
    /// documents them.
    const HEADERS: &str = "Accept: application/vnd.github+json\r\nX-GitHub-Api-Version: 2022-11-28";

    /// What the request turns off: no cookies and no credentials of any
    /// kind, whatever a server or a proxy asks for, and no redirect, so the
    /// one GET is the only request sent to GitHub (a redirect is answered
    /// as unexpected instead).
    pub(super) const DISABLED_FEATURES: u32 =
        WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION | WINHTTP_DISABLE_REDIRECTS;

    /// WinHTTP, the HTTP stack Windows ships: TLS, the system's proxy
    /// settings and certificate checks come with it.
    pub(super) struct WinHttp;

    /// A WinHTTP handle, closed when dropped.
    struct Handle(*mut c_void);

    impl Handle {
        fn new(raw: *mut c_void) -> Result<Self, Failure> {
            if raw.is_null() {
                Err(Failure::Offline)
            } else {
                Ok(Self(raw))
            }
        }
    }

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: A handle WinHTTP returned and nothing closed yet;
            // requests are dropped before their connection and session.
            let _ = unsafe { WinHttpCloseHandle(self.0) };
        }
    }

    impl Fetch for WinHttp {
        fn fetch(&self) -> Result<Reply, Failure> {
            // SAFETY: Every pointer passed below outlives the call it is
            // passed to, and every handle is closed by its guard, request
            // first.
            unsafe {
                let session = Handle::new(WinHttpOpen(
                    &HSTRING::from(USER_AGENT),
                    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    0,
                ))?;
                WinHttpSetTimeouts(
                    session.0,
                    RESOLVE_TIMEOUT,
                    CONNECT_TIMEOUT,
                    SEND_TIMEOUT,
                    RECEIVE_TIMEOUT,
                )
                .map_err(|_| Failure::Offline)?;
                let connection = Handle::new(WinHttpConnect(
                    session.0,
                    &HSTRING::from(API_HOST),
                    INTERNET_DEFAULT_HTTPS_PORT,
                    0,
                ))?;
                let request = Handle::new(WinHttpOpenRequest(
                    connection.0,
                    w!("GET"),
                    &HSTRING::from(API_PATH),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    std::ptr::null(),
                    WINHTTP_FLAG_SECURE,
                ))?;
                WinHttpSetOption(
                    Some(request.0),
                    WINHTTP_OPTION_DISABLE_FEATURE,
                    Some(&DISABLED_FEATURES.to_ne_bytes()),
                )
                .map_err(|_| Failure::Offline)?;
                WinHttpSetOption(
                    Some(request.0),
                    WINHTTP_OPTION_AUTOLOGON_POLICY,
                    Some(&WINHTTP_AUTOLOGON_SECURITY_LEVEL_HIGH.to_ne_bytes()),
                )
                .map_err(|_| Failure::Offline)?;
                let headers: Vec<u16> = HEADERS.encode_utf16().collect();
                WinHttpSendRequest(request.0, Some(&headers), None, 0, 0, 0)
                    .map_err(|_| Failure::Offline)?;
                WinHttpReceiveResponse(request.0, std::ptr::null_mut())
                    .map_err(|_| Failure::Offline)?;

                let status = number_header(&request, WINHTTP_QUERY_STATUS_CODE, None)
                    .ok_or(Failure::Unexpected)?;
                let rate_limit_remaining = number_header(
                    &request,
                    WINHTTP_QUERY_CUSTOM,
                    Some(&HSTRING::from("X-RateLimit-Remaining")),
                );
                let body = read_body(&request)?;
                Ok(Reply {
                    status: u16::try_from(status).unwrap_or(0),
                    rate_limit_remaining: rate_limit_remaining.map(u64::from),
                    body,
                })
            }
        }
    }

    /// A header read as a number, or `None` when the answer has none.
    ///
    /// # Safety
    /// `request` is a request whose response has been received.
    unsafe fn number_header(request: &Handle, level: u32, name: Option<&HSTRING>) -> Option<u32> {
        let mut value = 0u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        let name = name.map_or(PCWSTR::null(), |name| PCWSTR(name.as_ptr()));
        // SAFETY: `value` is a u32 and `size` says so.
        unsafe {
            WinHttpQueryHeaders(
                request.0,
                level | WINHTTP_QUERY_FLAG_NUMBER,
                name,
                Some((&mut value as *mut u32).cast()),
                &mut size,
                std::ptr::null_mut(),
            )
        }
        .ok()
        .map(|()| value)
    }

    /// The body, up to [`MAX_ANSWER_BYTES`]; a longer one is not a release.
    ///
    /// # Safety
    /// `request` is a request whose response has been received.
    unsafe fn read_body(request: &Handle) -> Result<Vec<u8>, Failure> {
        let mut body = Vec::new();
        let mut chunk = vec![0u8; 16 * 1024];
        loop {
            let mut read = 0u32;
            // SAFETY: `chunk` holds as many bytes as are asked for.
            unsafe {
                WinHttpReadData(
                    request.0,
                    chunk.as_mut_ptr().cast(),
                    chunk.len() as u32,
                    &mut read,
                )
            }
            .map_err(|_| Failure::Offline)?;
            if read == 0 {
                return Ok(body);
            }
            body.extend_from_slice(&chunk[..read as usize]);
            if body.len() > MAX_ANSWER_BYTES {
                return Err(Failure::Unexpected);
            }
        }
    }

    /// Hands `url` to the shell, which opens it in the default browser.
    pub(super) fn open_in_browser(url: &str) {
        use windows::Win32::System::Com::{
            CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
        };
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        // SAFETY: A thread of its own with no other COM state; balanced
        // below when it succeeded.
        let entered =
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        // SAFETY: Every string outlives the call.
        let instance = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                &HSTRING::from(url),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        // ShellExecuteW reports success with a value above 32.
        if instance.0 as usize <= 32 {
            tracing::warn!(code = instance.0 as usize, "the release page did not open");
        }
        if entered.is_ok() {
            // SAFETY: Balances the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
    }
}

/// A stand-in for GitHub, so no test touches the network.
#[cfg(test)]
pub(crate) mod fake {
    use super::{Failure, Fetch, Reply};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Answers every check with the same reply and counts them.
    pub(crate) struct Canned {
        reply: Result<Reply, Failure>,
        pub(crate) calls: AtomicUsize,
    }

    impl Canned {
        pub(crate) fn new(reply: Result<Reply, Failure>) -> Self {
            Self {
                reply,
                calls: AtomicUsize::new(0),
            }
        }

        /// A successful answer naming `tag`.
        pub(crate) fn release(tag: &str) -> Self {
            Self::new(Ok(Reply {
                status: 200,
                rate_limit_remaining: Some(59),
                body: format!(r#"{{ "tag_name": "{tag}" }}"#).into_bytes(),
            }))
        }
    }

    impl Fetch for Canned {
        fn fetch(&self) -> Result<Reply, Failure> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.reply.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::Canned;
    use super::*;
    use crate::theme::{Appearance, ThemeId};
    use resonance_core::messages::ThemeMode;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap_or_else(|| panic!("{text} should parse"))
    }

    #[test]
    fn versions_read_with_or_without_a_v() {
        assert_eq!(v("v1.2.3"), v("1.2.3"));
        assert_eq!(v("V0.1.0"), v("0.1.0"));
        assert_eq!(v("1.2.3").to_string(), "1.2.3");
        assert_eq!(v("v1.2.3-rc.1").to_string(), "1.2.3-rc.1");
        assert_eq!(v("1.2.3+build.5").to_string(), "1.2.3");
        assert_eq!(v("1.2.3-beta+exp.sha.5114f85").to_string(), "1.2.3-beta");
    }

    #[test]
    fn garbage_tags_are_not_versions() {
        for tag in [
            "",
            "v",
            "latest",
            "1",
            "1.2",
            "1.2.3.4",
            "v.1.2.3",
            "vv1.2.3",
            " 1.2.3",
            "1.2.3 ",
            "01.2.3",
            "1.02.3",
            "1.2.x",
            "-1.2.3",
            "+1.2.3",
            "1.2.3-",
            "1.2.3-rc..1",
            "1.2.3-rc.01",
            "1.2.3-rc_1",
            "1.2.3+",
            "1.2.3+a..b",
            "1.2.3-é",
            "99999999999999999999.0.0",
            "release-1.2.3",
        ] {
            assert_eq!(Version::parse(tag), None, "{tag:?}");
        }
    }

    #[test]
    fn versions_compare_by_semver_precedence() {
        let ordered = [
            "0.1.0",
            "0.1.1",
            "0.2.0-alpha",
            "0.2.0-alpha.1",
            "0.2.0-alpha.beta",
            "0.2.0-beta",
            "0.2.0-beta.2",
            "0.2.0-beta.11",
            "0.2.0-rc.1",
            "0.2.0",
            "0.10.0",
            "1.0.0",
            "10.0.0",
        ];
        for pair in ordered.windows(2) {
            assert!(v(pair[0]) < v(pair[1]), "{} < {}", pair[0], pair[1]);
        }
        // Build metadata takes no part.
        assert_eq!(v("1.0.0+a").cmp(&v("1.0.0+b")), std::cmp::Ordering::Equal);
        assert!(v("1.0.0-rc.1").is_prerelease());
        assert!(!v("v1.0.0+build").is_prerelease());
    }

    #[test]
    fn this_build_has_a_version() {
        assert_eq!(
            Version::current().to_string(),
            v(env!("CARGO_PKG_VERSION")).to_string()
        );
        assert!(USER_AGENT.starts_with("Resonance/"));
        assert!(USER_AGENT.ends_with(env!("CARGO_PKG_VERSION")));
    }

    fn body(json: &str) -> Vec<u8> {
        json.as_bytes().to_vec()
    }

    #[test]
    fn a_release_answer_is_read() {
        let release = parse_release(&body(
            r#"{ "tag_name": "v0.4.2", "draft": false, "prerelease": false,
                 "html_url": "https://github.com/ayberkaarda/ResonancePI/releases/tag/v0.4.2",
                 "assets": [], "body": "Notes" }"#,
        ))
        .unwrap()
        .unwrap();
        assert_eq!(release.version, v("0.4.2"));
        assert_eq!(
            release.page,
            "https://github.com/ayberkaarda/ResonancePI/releases/tag/v0.4.2"
        );
    }

    #[test]
    fn drafts_and_prereleases_are_ignored() {
        for json in [
            r#"{ "tag_name": "v9.0.0", "draft": true, "prerelease": false }"#,
            r#"{ "tag_name": "v9.0.0", "draft": false, "prerelease": true }"#,
            r#"{ "tag_name": "v9.0.0-rc.1" }"#,
        ] {
            assert_eq!(parse_release(&body(json)), Ok(None), "{json}");
        }
    }

    #[test]
    fn missing_fields_and_malformed_answers_are_unexpected() {
        for json in [
            "",
            "not json",
            "{",
            "[]",
            "null",
            r#""v1.0.0""#,
            "{}",
            r#"{ "tag_name": null }"#,
            r#"{ "tag_name": 7 }"#,
            r#"{ "tag_name": "nightly" }"#,
            r#"{ "tag_name": "v1.0.0", "draft": "no" }"#,
            r#"{ "tag_name": "v1.0.0", "prerelease": 0 }"#,
            r#"{ "message": "Not Found" }"#,
        ] {
            assert_eq!(
                parse_release(&body(json)),
                Err(Failure::Unexpected),
                "{json}"
            );
        }
        assert_eq!(parse_release(&[0xFF, 0xFE, 0x00]), Err(Failure::Unexpected));
    }

    #[test]
    fn missing_flags_and_links_have_safe_defaults() {
        let release = parse_release(&body(r#"{ "tag_name": "1.0.0" }"#))
            .unwrap()
            .unwrap();
        assert_eq!(release.page, LATEST_RELEASE_PAGE);
        // A link anywhere else is never opened; the newest release's page
        // is, instead.
        for url in [
            "https://example.com/releases/tag/v1.0.0",
            "http://github.com/ayberkaarda/ResonancePI/releases/tag/v1.0.0",
            "https://github.com/ayberkaarda/ResonancePI/releases/tag/v1.0.0 calc.exe",
            "https://github.com/ayberkaarda/ResonancePI/releases/tag/v1.0.0?x=\"",
            "https://github.com/ayberkaarda/ResonancePI/releasesX",
            "file:///C:/Windows/System32/calc.exe",
        ] {
            let json = format!(r#"{{ "tag_name": "1.0.0", "html_url": {url:?} }}"#);
            let release = parse_release(&body(&json)).unwrap().unwrap();
            assert_eq!(release.page, LATEST_RELEASE_PAGE, "{url}");
            assert!(!is_release_page(url), "{url}");
        }
        assert!(is_release_page(LATEST_RELEASE_PAGE));
    }

    /// Only a clean path under this project's releases is a release page: a
    /// segment that is empty, `.` or `..`, a percent escape (which could
    /// spell either) or a backslash could lead a browser somewhere else on
    /// github.com.
    #[test]
    fn release_pages_have_clean_segments_only() {
        const BASE: &str = "https://github.com/ayberkaarda/ResonancePI/releases";
        for good in [
            "/latest",
            "/tag/v1.2.3",
            "/tag/v1.2.3-rc.1",
            "/tag/v1.0.0_x~y",
        ] {
            assert!(is_release_page(&format!("{BASE}{good}")), "{good}");
        }
        for bad in [
            "",
            "/",
            "/tag/",
            "//tag/v1",
            "/tag//v1",
            "/.",
            "/./latest",
            "/..",
            "/../../../other/repo/releases/download/v1/x.exe",
            "/tag/v1/..",
            "/tag/...",
            "/%2e%2e/x",
            "/%2E%2E/x",
            "/tag/v1%2F..",
            "/tag\\..\\..\\x",
            "\\latest",
            "/tag/v1?x=1",
            "/tag/v1#x",
        ] {
            assert!(!is_release_page(&format!("{BASE}{bad}")), "{bad:?}");
        }
    }

    /// The request never follows a redirect, so the one GET it sends is the
    /// only one, and a redirect it receives is an unexpected answer; it
    /// sends no cookie and no credential either.
    #[test]
    fn the_request_follows_no_redirect_and_sends_no_cookie_or_credential() {
        use windows::Win32::Networking::WinHttp::{
            WINHTTP_DISABLE_AUTHENTICATION, WINHTTP_DISABLE_COOKIES, WINHTTP_DISABLE_REDIRECTS,
        };
        for feature in [
            WINHTTP_DISABLE_REDIRECTS,
            WINHTTP_DISABLE_COOKIES,
            WINHTTP_DISABLE_AUTHENTICATION,
        ] {
            assert_eq!(winhttp::DISABLED_FEATURES & feature, feature, "{feature}");
        }
        for status in [301, 302, 307, 308] {
            assert_eq!(
                judge(reply(status, None, ""), &v("0.1.0")),
                Outcome::Failed(Failure::Unexpected),
                "{status}"
            );
        }
    }

    fn reply(status: u16, remaining: Option<u64>, json: &str) -> Result<Reply, Failure> {
        Ok(Reply {
            status,
            rate_limit_remaining: remaining,
            body: body(json),
        })
    }

    #[test]
    fn answers_are_judged_against_this_build() {
        let current = v("0.2.0");
        let newer = r#"{ "tag_name": "v0.3.0" }"#;
        assert!(matches!(
            judge(reply(200, Some(59), newer), &current),
            Outcome::Available(release) if release.version == v("0.3.0")
        ));
        for same_or_older in [r#"{ "tag_name": "v0.2.0" }"#, r#"{ "tag_name": "0.1.9" }"#] {
            assert_eq!(
                judge(reply(200, None, same_or_older), &current),
                Outcome::UpToDate
            );
        }
        // A pre-release build sees the release it leads up to as newer.
        assert!(matches!(
            judge(
                reply(200, None, r#"{ "tag_name": "v0.2.0" }"#),
                &v("0.2.0-rc.1")
            ),
            Outcome::Available(_)
        ));
        // Nothing published yet.
        assert_eq!(
            judge(reply(404, None, r#"{ "message": "Not Found" }"#), &current),
            Outcome::UpToDate
        );
        assert_eq!(
            judge(reply(200, None, "{oops"), &current),
            Outcome::Failed(Failure::Unexpected)
        );
    }

    #[test]
    fn rate_limits_offline_and_errors_are_told_apart() {
        let current = v("0.2.0");
        assert_eq!(
            judge(reply(403, Some(0), "{}"), &current),
            Outcome::Failed(Failure::RateLimited)
        );
        assert_eq!(
            judge(reply(429, None, ""), &current),
            Outcome::Failed(Failure::RateLimited)
        );
        // A refusal with requests left is not the rate limit.
        assert_eq!(
            judge(reply(403, Some(12), "{}"), &current),
            Outcome::Failed(Failure::Unexpected)
        );
        for status in [0, 301, 500, 502, 503] {
            assert_eq!(
                judge(reply(status, None, ""), &current),
                Outcome::Failed(Failure::Unexpected),
                "{status}"
            );
        }
        assert_eq!(
            judge(Err(Failure::Offline), &current),
            Outcome::Failed(Failure::Offline)
        );
    }

    #[test]
    fn a_check_is_due_once_a_day() {
        let hour = 60 * 60;
        let day = 24 * hour;
        let now = 1_765_000_000;
        assert!(is_due(None, now), "never checked");
        assert!(!is_due(Some(now), now), "just checked");
        assert!(!is_due(Some(now - 12 * hour), now), "half a day ago");
        assert!(
            !is_due(Some(now - 20 * hour + 1), now),
            "a second short of 20 h"
        );
        assert!(is_due(Some(now - 20 * hour), now), "20 h ago");
        // A machine started a little earlier each day still checks daily.
        assert!(is_due(Some(now - day + 60), now), "a minute short of a day");
        assert!(is_due(Some(now - day), now), "a day ago");
        assert!(is_due(Some(now - 30 * day), now), "a month ago");
        // A time ahead of the clock: the clock was set back.
        assert!(is_due(Some(now + 1), now));
        assert!(is_due(Some(u64::MAX), now));
        assert!(!is_due(Some(0), 0));
        assert!(is_due(Some(0), day));
    }

    /// The automatic check runs when it is on and due, and then not again
    /// until it is due once more; off, it asks nothing.
    #[test]
    fn the_automatic_check_runs_only_when_on_and_due() {
        let (checker, canned, _rx) = checker(reply(404, None, ""), Updates::default());
        assert!(!checker.automatic(), "off");
        assert_eq!(canned.calls.load(Ordering::Relaxed), 0);

        checker.shared.updates.set_enabled(true);
        assert!(checker.automatic(), "on and never checked");
        assert_eq!(canned.calls.load(Ordering::Relaxed), 1);
        assert_eq!(checker.shared.updates.status(), Status::UpToDate);
        assert!(!checker.automatic(), "checked just now");
        assert_eq!(canned.calls.load(Ordering::Relaxed), 1);

        // Due again once the last answer is old enough.
        *lock(&checker.shared.updates.last_checked) = Some(unix_now() - CHECK_INTERVAL);
        assert!(checker.automatic());
        assert_eq!(canned.calls.load(Ordering::Relaxed), 2);
    }

    // ----------------------------------------------------------- checker

    fn checker(
        reply: Result<Reply, Failure>,
        updates: Updates,
    ) -> (Checker, Arc<Canned>, crossbeam_channel::Receiver<UiCommand>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut shared = SharedSettings::new(
            false,
            true,
            Appearance::new(ThemeMode::Dark, ThemeId::Violet, None),
        );
        shared.updates = updates;
        let canned = Arc::new(Canned::new(reply));
        let checker = Checker::with_fetch(
            Arc::new(shared),
            tx,
            Arc::new(Mutex::new(None)),
            None,
            canned.clone(),
        );
        (checker, canned, rx)
    }

    fn newer_than_this_build() -> String {
        let current = Version::current();
        format!(r#"{{ "tag_name": "v{}.0.0" }}"#, current.major + 1)
    }

    #[test]
    fn a_check_that_finds_a_release_records_it_once() {
        let (checker, _, rx) = checker(
            reply(200, None, &newer_than_this_build()),
            Updates::default(),
        );
        let updates = &checker.shared.updates;
        assert!(updates.begin());
        assert!(!updates.begin(), "one check at a time");
        checker.run(Trigger::Manual);
        let Status::Available(release) = updates.status() else {
            panic!("{:?}", updates.status());
        };
        let version = release.version.to_string();
        let commands: Vec<_> = rx.try_iter().collect();
        assert!(matches!(commands[0], UiCommand::UpdateChecked(_)));
        assert!(matches!(&commands[1], UiCommand::UpdateFound(found) if *found == version));
        assert_eq!(commands.len(), 2);

        // The same release again is not recorded again.
        assert!(updates.begin());
        checker.run(Trigger::Automatic);
        let commands: Vec<_> = rx.try_iter().collect();
        assert_eq!(commands.len(), 1);
        assert!(matches!(commands[0], UiCommand::UpdateChecked(_)));
        assert!(
            !updates.due(unix_now()),
            "checked just now (and off anyway)"
        );
    }

    #[test]
    fn a_check_that_never_reached_github_is_not_recorded() {
        let (checker, _, rx) = checker(Err(Failure::Offline), Updates::new(true, None, None));
        assert!(checker.shared.updates.begin());
        checker.run(Trigger::Automatic);
        assert_eq!(
            checker.shared.updates.status(),
            Status::Failed(Failure::Offline)
        );
        assert_eq!(rx.try_iter().count(), 0);
        assert!(
            checker.shared.updates.due(unix_now()),
            "tried again next time"
        );
    }

    /// A check that fails does not hide a release already known to be
    /// newer: it stays available, with its link and the gear's dot.
    #[test]
    fn a_failed_check_keeps_a_known_release() {
        let next = format!("{}.0.0", Version::current().major + 1);
        for failure in [
            Err(Failure::Offline),
            reply(403, Some(0), "{}"),
            reply(500, None, ""),
        ] {
            let known = Updates::new(true, None, Some(next.clone()));
            let (checker, _, _rx) = checker(failure.clone(), known);
            assert!(checker.shared.updates.begin());
            checker.run(Trigger::Manual);
            assert!(
                matches!(
                    checker.shared.updates.status(),
                    Status::Available(release) if release.version.to_string() == next
                ),
                "{failure:?}: {:?}",
                checker.shared.updates.status()
            );
        }
        // With nothing known, a failure is shown as such.
        let (checker, _, _rx) = checker(Err(Failure::Offline), Updates::default());
        assert!(checker.shared.updates.begin());
        checker.run(Trigger::Manual);
        assert_eq!(
            checker.shared.updates.status(),
            Status::Failed(Failure::Offline)
        );
    }

    #[test]
    fn a_rate_limited_check_counts_as_a_check() {
        let (checker, _, rx) = checker(reply(403, Some(0), "{}"), Updates::new(true, None, None));
        assert!(checker.shared.updates.begin());
        checker.run(Trigger::Automatic);
        assert_eq!(
            checker.shared.updates.status(),
            Status::Failed(Failure::RateLimited)
        );
        assert!(matches!(
            rx.try_iter().collect::<Vec<_>>()[..],
            [UiCommand::UpdateChecked(_)]
        ));
        assert!(!checker.shared.updates.due(unix_now()));
    }

    #[test]
    fn the_automatic_check_waits_for_its_switch_and_its_day() {
        let now = unix_now();
        assert!(!Updates::new(false, None, None).due(now), "off");
        assert!(Updates::new(true, None, None).due(now), "on, never checked");
        assert!(
            !Updates::new(true, Some(now - 60), None).due(now),
            "checked a minute ago"
        );
        assert!(Updates::new(true, Some(now - CHECK_INTERVAL), None).due(now));
    }

    #[test]
    fn a_release_found_before_is_shown_until_this_build_reaches_it() {
        let next = format!("{}.0.0", Version::current().major + 1);
        assert!(matches!(
            Updates::new(false, None, Some(next)).status(),
            Status::Available(release) if release.page == LATEST_RELEASE_PAGE
        ));
        for known in [env!("CARGO_PKG_VERSION"), "0.0.1", "garbage"] {
            assert_eq!(
                Updates::new(true, None, Some(known.to_owned())).status(),
                Status::Idle,
                "{known}"
            );
        }
    }
}
