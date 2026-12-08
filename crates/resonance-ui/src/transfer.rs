//! Export, import and cleanup of the saved profiles, as the Profiles view
//! drives them.
//!
//! The store belongs to the backend, so every step that needs it is a
//! `UiCommand` answered on a reply channel: the export document, an import's
//! preview, the import itself. What only the interface can do — asking the
//! user for a file, reading and writing it — runs on a short-lived worker
//! thread, so a dialog or a slow disk never holds up drawing. Results come
//! back on a channel that the panel polls each frame, and the worker asks for
//! a repaint when it has one.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, Sender};
use resonance_core::messages::{
    ImportMode, ImportOutcome, ImportProblem, ImportSummary, UiCommand, MAX_DOCUMENT_BYTES,
};

use crate::file_dialog::{FileDialogs, OwnerWindow};
use crate::i18n::{self, Key, Lang};

/// How long a worker waits for the backend to answer.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

const SECONDS_PER_DAY: u64 = 86_400;

/// The last thing an export or import did, shown under the buttons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Status<T = Message> {
    Done(T),
    Failed(T),
}

#[cfg(test)]
impl Status {
    /// The status as it reads in `lang`.
    pub(crate) fn text(&self, lang: Lang) -> Status<String> {
        match self {
            Status::Done(message) => Status::Done(message.text(lang)),
            Status::Failed(message) => Status::Failed(message.text(lang)),
        }
    }
}

/// Something an export or import reports. Kept as what happened rather than
/// as words, and put into words when it is shown, so it reads in whichever
/// language is in effect by then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Message {
    /// The export was written to the named file.
    SavedTo(String),
    /// An import was stored: how many entries, how many of them new and how
    /// many replaced one already saved, and whether the settings came too.
    Imported {
        entries: usize,
        new: usize,
        replaced: usize,
        settings: bool,
    },
    SaveDialogFailed,
    OpenDialogFailed,
    NothingToExport,
    TooManyToExport,
    /// The named file is one of the store's own.
    ProtectedFile(String),
    CouldNotSave(String),
    CouldNotRead(String),
    /// The named file is larger than a profile document can be.
    FileTooLarge(String),
    CouldNotStart,
    /// The backend did not answer in time.
    NoAnswer,
    /// A document that cannot be imported.
    Problem(ImportProblem),
}

impl Message {
    /// The message in `lang`.
    pub(crate) fn text(&self, lang: Lang) -> String {
        let named = |key, name: &str| i18n::fmt(lang, key, &[name]);
        match self {
            Message::SavedTo(name) => named(Key::SavedTo, name),
            Message::Imported {
                entries,
                new,
                replaced,
                settings,
            } => {
                let keys = if *settings {
                    (Key::ImportedWithSettingsOne, Key::ImportedWithSettingsMany)
                } else {
                    (Key::ImportedOne, Key::ImportedMany)
                };
                let single = *entries == 1 || (*entries == 0 && lang == Lang::Fr);
                let key = if single { keys.0 } else { keys.1 };
                let counts = [entries, new, replaced].map(|n| n.to_string());
                i18n::fmt(lang, key, &[&counts[0], &counts[1], &counts[2]])
            }
            Message::SaveDialogFailed => i18n::tr(lang, Key::SaveDialogFailed).to_owned(),
            Message::OpenDialogFailed => i18n::tr(lang, Key::OpenDialogFailed).to_owned(),
            Message::NothingToExport => i18n::tr(lang, Key::NothingToExport).to_owned(),
            Message::TooManyToExport => i18n::tr(lang, Key::TooManyToExport).to_owned(),
            Message::ProtectedFile(name) => named(Key::ProtectedFile, name),
            Message::CouldNotSave(name) => named(Key::CouldNotSave, name),
            Message::CouldNotRead(name) => named(Key::CouldNotRead, name),
            Message::FileTooLarge(name) => named(Key::NamedFileTooLarge, name),
            Message::CouldNotStart => i18n::tr(lang, Key::CouldNotStart).to_owned(),
            Message::NoAnswer => i18n::tr(lang, Key::NoAnswer).to_owned(),
            Message::Problem(problem) => problem_text(lang, *problem),
        }
    }
}

/// What the view is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Busy {
    /// The Save dialog is open, or the file is being written.
    Exporting,
    /// The Open dialog is open, or the file is being read and previewed.
    Opening,
    /// The backend is importing the file.
    Importing,
}

/// A file the user picked and is looking at before importing it.
#[derive(Debug, Clone)]
pub(crate) struct PendingImport {
    pub(crate) file_name: String,
    document: Arc<str>,
    pub(crate) summary: ImportSummary,
    pub(crate) mode: ImportMode,
    pub(crate) import_settings: bool,
}

#[cfg(test)]
impl PendingImport {
    /// A preview as it is shown, for rendering the view without a file.
    pub(crate) fn for_preview(file_name: &str, summary: ImportSummary) -> Self {
        Self {
            file_name: file_name.to_owned(),
            document: Arc::from("{}"),
            summary,
            mode: ImportMode::Merge,
            import_settings: false,
        }
    }
}

/// What a worker thread reports back.
enum Report {
    Exported(String),
    Previewed {
        file_name: String,
        document: Arc<str>,
        summary: ImportSummary,
    },
    Cancelled,
    Failed(Message),
}

pub(crate) struct Transfer {
    dialogs: Arc<dyn FileDialogs>,
    /// The profile store's own files, which an export never writes over.
    protected: Arc<[PathBuf]>,
    report_tx: Sender<Report>,
    report_rx: Receiver<Report>,
    import_reply: Option<Receiver<Result<ImportOutcome, ImportProblem>>>,
    pub(crate) busy: Option<Busy>,
    /// Whether an export carries the settings too.
    pub(crate) include_settings: bool,
    pub(crate) pending: Option<PendingImport>,
    pub(crate) status: Option<Status>,
    /// The language the file dialogs are shown in, set by the panel as it
    /// draws.
    pub(crate) lang: Lang,
}

impl Transfer {
    pub(crate) fn new(dialogs: Arc<dyn FileDialogs>) -> Self {
        let (report_tx, report_rx) = crossbeam_channel::unbounded();
        Self {
            dialogs,
            protected: Arc::from(Vec::new()),
            report_tx,
            report_rx,
            import_reply: None,
            busy: None,
            include_settings: true,
            pending: None,
            status: None,
            lang: Lang::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_dialogs(&mut self, dialogs: Arc<dyn FileDialogs>) {
        self.dialogs = dialogs;
    }

    /// Names the files an export must never write over.
    pub(crate) fn set_protected(&mut self, files: Vec<PathBuf>) {
        self.protected = files.into();
    }

    /// Asks where to save, then has the backend write the document and
    /// saves it there.
    pub(crate) fn start_export(
        &mut self,
        tx: Sender<UiCommand>,
        owner: OwnerWindow,
        waker: egui::Context,
    ) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(Busy::Exporting);
        self.status = None;
        let dialogs = Arc::clone(&self.dialogs);
        let report_tx = self.report_tx.clone();
        let include_settings = self.include_settings;
        let protected = Arc::clone(&self.protected);
        let lang = self.lang;
        self.spawn(waker, report_tx, move || {
            let Some(path) = dialogs
                .save_path(&owner, &default_file_name(SystemTime::now()), lang)
                .map_err(|err| {
                    tracing::warn!(error = %err, "the Save dialog failed");
                    Message::SaveDialogFailed
                })?
            else {
                return Ok(Report::Cancelled);
            };
            let (reply, answer) = crossbeam_channel::bounded(1);
            let asked = tx.send(UiCommand::ExportProfiles {
                include_settings,
                reply,
            });
            let document = asked
                .ok()
                .and_then(|()| answer.recv_timeout(REPLY_TIMEOUT).ok())
                .ok_or(Message::NoAnswer)?
                .map_err(|problem| match problem {
                    ImportProblem::Empty => Message::NothingToExport,
                    _ => Message::TooManyToExport,
                })?;
            let name = file_name(&path);
            if is_protected(&path, &protected) {
                return Err(Message::ProtectedFile(name));
            }
            write_file(&path, &document).map_err(|err| {
                tracing::warn!(error = %err, "could not write the export");
                Message::CouldNotSave(name.clone())
            })?;
            Ok(Report::Exported(name))
        });
    }

    /// Asks which file to import, reads it and has the backend preview it.
    pub(crate) fn start_import(
        &mut self,
        tx: Sender<UiCommand>,
        owner: OwnerWindow,
        waker: egui::Context,
    ) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(Busy::Opening);
        self.status = None;
        self.pending = None;
        let dialogs = Arc::clone(&self.dialogs);
        let report_tx = self.report_tx.clone();
        let lang = self.lang;
        self.spawn(waker, report_tx, move || {
            let Some(path) = dialogs.open_path(&owner, lang).map_err(|err| {
                tracing::warn!(error = %err, "the Open dialog failed");
                Message::OpenDialogFailed
            })?
            else {
                return Ok(Report::Cancelled);
            };
            let name = file_name(&path);
            let document: Arc<str> = read_file(&path, &name)?.into();
            let (reply, answer) = crossbeam_channel::bounded(1);
            let asked = tx.send(UiCommand::PreviewImport {
                document: Arc::clone(&document),
                reply,
            });
            let preview = asked
                .ok()
                .and_then(|()| answer.recv_timeout(REPLY_TIMEOUT).ok())
                .ok_or(Message::NoAnswer)?;
            match preview {
                Ok(summary) => Ok(Report::Previewed {
                    file_name: name,
                    document,
                    summary,
                }),
                Err(problem) => Err(Message::Problem(problem)),
            }
        });
    }

    /// Imports the file being previewed, the way the user chose.
    pub(crate) fn confirm_import(&mut self, tx: &Sender<UiCommand>) {
        let Some(pending) = &self.pending else {
            return;
        };
        if self.busy.is_some() {
            return;
        }
        let (reply, answer) = crossbeam_channel::bounded(1);
        let command = UiCommand::ImportProfiles {
            document: Arc::clone(&pending.document),
            mode: pending.mode,
            import_settings: pending.import_settings && pending.summary.has_settings,
            reply,
        };
        if tx.send(command).is_err() {
            self.pending = None;
            self.status = Some(Status::Failed(Message::NoAnswer));
            return;
        }
        self.busy = Some(Busy::Importing);
        self.import_reply = Some(answer);
    }

    /// Drops the file being previewed.
    pub(crate) fn cancel_import(&mut self) {
        if self.busy != Some(Busy::Importing) {
            self.pending = None;
        }
    }

    /// Takes in what the workers and the backend have answered. The
    /// settings an import brings are applied outside the panel, from the
    /// snapshot, so they take effect even if the panel has closed.
    pub(crate) fn poll(&mut self) {
        while let Ok(report) = self.report_rx.try_recv() {
            self.busy = None;
            match report {
                Report::Exported(name) => {
                    self.status = Some(Status::Done(Message::SavedTo(name)));
                }
                Report::Previewed {
                    file_name,
                    document,
                    summary,
                } => {
                    self.pending = Some(PendingImport {
                        file_name,
                        document,
                        summary,
                        mode: ImportMode::Merge,
                        import_settings: false,
                    });
                }
                Report::Cancelled => {}
                Report::Failed(text) => self.status = Some(Status::Failed(text)),
            }
        }

        let Some(reply) = &self.import_reply else {
            return;
        };
        let outcome = match reply.try_recv() {
            Err(crossbeam_channel::TryRecvError::Empty) => return,
            Err(crossbeam_channel::TryRecvError::Disconnected) => None,
            Ok(outcome) => Some(outcome),
        };
        self.import_reply = None;
        self.busy = None;
        self.pending = None;
        self.status = Some(match outcome {
            None => Status::Failed(Message::NoAnswer),
            Some(Ok(outcome)) => Status::Done(Message::Imported {
                entries: outcome.summary.entries,
                new: outcome.summary.new_entries,
                replaced: outcome.summary.replaced_entries,
                settings: outcome.settings.is_some(),
            }),
            Some(Err(problem)) => Status::Failed(Message::Problem(problem)),
        });
    }

    /// Runs `work` on its own thread and reports what it returns.
    fn spawn(
        &mut self,
        waker: egui::Context,
        report_tx: Sender<Report>,
        work: impl FnOnce() -> Result<Report, Message> + Send + 'static,
    ) {
        let spawned = std::thread::Builder::new()
            .name("resonance-profile-file".into())
            .spawn(move || {
                let report = work().unwrap_or_else(Report::Failed);
                let _ = report_tx.send(report);
                waker.request_repaint();
            });
        if spawned.is_err() {
            self.busy = None;
            self.status = Some(Status::Failed(Message::CouldNotStart));
        }
    }
}

/// What the user is told about a file that cannot be imported, in `lang`.
pub(crate) fn problem_text(lang: Lang, problem: ImportProblem) -> String {
    let key = match problem {
        ImportProblem::NotJson => Key::NotJson,
        ImportProblem::WrongFormat => Key::WrongFormat,
        // A version number that could not be read at all is reported as
        // the largest one; there is no format number worth showing.
        ImportProblem::UnsupportedVersion(u32::MAX) => Key::NeedsNewer,
        ImportProblem::UnsupportedVersion(version) => {
            return i18n::fmt(lang, Key::NeedsNewerFormat, &[&version.to_string()]);
        }
        ImportProblem::Empty => Key::NoUsableProfiles,
        ImportProblem::TooLarge => Key::FileTooLarge,
        ImportProblem::NotSaved => Key::ImportNotSaved,
    };
    i18n::tr(lang, key).to_owned()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Whether `target` is one of `protected`.
///
/// Compared by what the file is, not by how it is named: a share that
/// exposes the store's folder (`\\host\share\...`) gives the same file a
/// canonical path of its own. A target that exists is compared by its
/// identity (volume serial number and file index) with every protected file
/// that exists; a target is also the protected file whose folder has the
/// same identity and whose name is the same, which covers one that does not
/// exist yet. Canonical paths, without regard to case, remain the fallback
/// where an identity cannot be read.
fn is_protected(target: &Path, protected: &[PathBuf]) -> bool {
    // Windows drops trailing dots and spaces from a name: `profiles.json.`
    // is `profiles.json`.
    let trimmed = target.file_name().map(|name| {
        let name = name.to_string_lossy();
        target.with_file_name(name.trim_end_matches(['.', ' ']))
    });
    let target = trimmed.as_deref().unwrap_or(target);
    let name = |path: &Path| path.file_name().map(|n| n.to_string_lossy().to_lowercase());
    let same = |a: &Option<identity::Identity>, b: Option<identity::Identity>| {
        a.as_ref().zip(b).is_some_and(|(a, b)| a.same(&b))
    };
    let target_id = identity::of(target);
    let target_folder = folder(target).and_then(identity::of);
    let by_identity = protected.iter().any(|path| {
        let same_file = same(&target_id, identity::of(path));
        let same_place = name(target).is_some()
            && name(target) == name(path)
            && same(&target_folder, folder(path).and_then(identity::of));
        same_file || same_place
    });
    by_identity || same_canonical_path(target, protected)
}

/// The folder `path` names a file in; `.` for a bare file name.
fn folder(path: &Path) -> Option<&Path> {
    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Some(Path::new(".")),
        parent => parent,
    }
}

/// Whether `target` is one of `protected`, compared as canonical paths. A
/// file that does not exist yet is compared by its canonical folder and its
/// name; Windows paths compare without regard to case.
fn same_canonical_path(target: &Path, protected: &[PathBuf]) -> bool {
    let canonical = |path: &Path| -> Option<String> {
        let resolved = std::fs::canonicalize(path).ok().or_else(|| {
            let parent = path.parent().filter(|p| !p.as_os_str().is_empty())?;
            Some(std::fs::canonicalize(parent).ok()?.join(path.file_name()?))
        })?;
        Some(resolved.to_string_lossy().to_lowercase())
    };
    let Some(target) = canonical(target) else {
        return false;
    };
    protected
        .iter()
        .filter_map(|path| canonical(path))
        .any(|path| path == target)
}

/// What a file or folder is, whatever it is called.
mod identity {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    /// A file's identity: the volume serial number with the 128-bit file
    /// id (`FILE_ID_INFO`), and with the 64-bit file index, as far as the
    /// file system gives them. A zero id is taken as unknown: some network
    /// servers answer with one for every file.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Identity {
        full: Option<(u64, u128)>,
        basic: Option<(u32, u64)>,
    }

    impl Identity {
        pub(super) fn from_parts(full: Option<(u64, u128)>, basic: Option<(u32, u64)>) -> Self {
            Self {
                full: full.filter(|(_, id)| *id != 0),
                basic: basic.filter(|(_, index)| *index != 0),
            }
        }

        /// Whether both name the same file, by the widest identity both
        /// have; never when neither is known on both sides.
        pub(super) fn same(&self, other: &Self) -> bool {
            match ((self.full, other.full), (self.basic, other.basic)) {
                ((Some(a), Some(b)), _) => a == b,
                (_, (Some(a), Some(b))) => a == b,
                _ => false,
            }
        }
    }

    /// The identity of what `path` names, read through a handle that asks
    /// for no access and shares everything, so it never stands in the way
    /// of a writer. `None` when there is nothing there, it cannot be
    /// opened, or the file system gives no usable id.
    pub(super) fn of(path: &Path) -> Option<Identity> {
        let file = std::fs::OpenOptions::new()
            .access_mode(0)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0)
            // Needed to open a folder at all.
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
            .open(path)
            .ok()?;
        let handle = HANDLE(file.as_raw_handle());

        let mut ex = FILE_ID_INFO::default();
        // SAFETY: The handle is open for the whole call, and `ex` is a valid
        // place of the size given for the class asked for.
        let full = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&raw mut ex).cast(),
                std::mem::size_of::<FILE_ID_INFO>() as u32,
            )
        }
        .ok()
        .map(|()| {
            (
                ex.VolumeSerialNumber,
                u128::from_le_bytes(ex.FileId.Identifier),
            )
        });

        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: As above; `info` is a valid place for the answer.
        let basic = unsafe { GetFileInformationByHandle(handle, &mut info) }
            .ok()
            .map(|()| {
                let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
                (info.dwVolumeSerialNumber, index)
            });

        let identity = Identity::from_parts(full, basic);
        (identity.full.is_some() || identity.basic.is_some()).then_some(identity)
    }
}

/// Gives every staging file of this process its own name.
static STAGING: AtomicU64 = AtomicU64::new(0);

/// Writes to a staging file of its own next to the target — created fresh,
/// so an existing file is never truncated — then moves it into place, so a
/// failed write never leaves half a file where a good export used to be.
fn write_file(path: &Path, contents: &str) -> std::io::Result<()> {
    let folder = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = file_name(path);
    let mut attempts = 0;
    let (temp, mut file) = loop {
        let n = STAGING.fetch_add(1, Ordering::Relaxed);
        let temp = folder.join(format!(".{name}.{}-{n}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => break (temp, file),
            // Someone else's file by that name: take the next name.
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && attempts < 100 => {
                attempts += 1;
            }
            Err(err) => return Err(err),
        }
    };
    let written = file
        .write_all(contents.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    written
        .and_then(|()| std::fs::rename(&temp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temp);
        })
}

/// Reads a file to import, never more than a profile document can be, so a
/// file that grows while it is read cannot run away with memory.
fn read_file(path: &Path, name: &str) -> Result<String, Message> {
    let unreadable = |err: std::io::Error| {
        tracing::warn!(error = %err, "could not read the import");
        Message::CouldNotRead(name.to_owned())
    };
    let file = std::fs::File::open(path).map_err(unreadable)?;
    let mut bytes = Vec::new();
    file.take(MAX_DOCUMENT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    if bytes.len() > MAX_DOCUMENT_BYTES {
        return Err(Message::FileTooLarge(name.to_owned()));
    }
    let text = String::from_utf8(bytes).map_err(|_| Message::Problem(ImportProblem::NotJson))?;
    // An editor may have saved it with a byte-order mark.
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
}

/// `resonance-profiles-YYYY-MM-DD.json`, for the local date.
pub(crate) fn default_file_name(now: SystemTime) -> String {
    let (year, month, day) = local_date(now);
    format!("resonance-profiles-{year:04}-{month:02}-{day:02}.json")
}

#[cfg(windows)]
fn local_date(_now: SystemTime) -> (u32, u32, u32) {
    // SAFETY: GetLocalTime only writes the returned structure.
    let time = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    (time.wYear.into(), time.wMonth.into(), time.wDay.into())
}

#[cfg(not(windows))]
fn local_date(now: SystemTime) -> (u32, u32, u32) {
    let days = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) / SECONDS_PER_DAY;
    civil_date(days)
}

/// The proleptic Gregorian date of a day counted from 1970-01-01.
#[cfg_attr(windows, allow(dead_code))]
fn civil_date(days: u64) -> (u32, u32, u32) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year as u32, month as u32, day as u32)
}

/// Seconds since the Unix epoch.
pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// How many saved entries a cleanup at `days` would remove now: those whose
/// time is known and strictly older. Zero when the cleanup is off.
pub(crate) fn stale_entries(entries: &[u64], now: u64, days: u32) -> usize {
    if days == 0 {
        return 0;
    }
    let max_age = u64::from(days) * SECONDS_PER_DAY;
    entries
        .iter()
        .filter(|seen| **seen > 0 && now.saturating_sub(**seen) > max_age)
        .count()
}

/// When a saved row's application was last seen, in words. Every count it
/// names is at least two, so the plural always fits.
pub(crate) fn seen_caption(lang: Lang, seen_at: u64, now: u64) -> String {
    let days = now.saturating_sub(seen_at) / SECONDS_PER_DAY;
    let ago = |key, n: u64| i18n::fmt(lang, key, &[&n.to_string()]);
    match days {
        0 => i18n::tr(lang, Key::SeenToday).to_owned(),
        1 => i18n::tr(lang, Key::SeenYesterday).to_owned(),
        2..=13 => ago(Key::SeenDaysAgo, days),
        14..=59 => ago(Key::SeenWeeksAgo, days / 7),
        60..=364 => ago(Key::SeenMonthsAgo, days / 30),
        _ => i18n::tr(lang, Key::SeenOverAYearAgo).to_owned(),
    }
}

/// The ages the cleanup stepper offers, shortest first; zero (never) last.
pub(crate) const CLEANUP_STEPS: [u32; 8] = [7, 14, 30, 60, 90, 180, 365, 0];

/// `days` as the stepper shows it. Every step but a year is several days.
pub(crate) fn cleanup_label(lang: Lang, days: u32) -> String {
    match days {
        0 => i18n::tr(lang, Key::CleanupNever).to_owned(),
        365 => i18n::tr(lang, Key::CleanupOneYear).to_owned(),
        days => i18n::fmt(lang, Key::CleanupDays, &[&days.to_string()]),
    }
}

/// The next age up or down from `days`, which may lie between steps (a
/// stored value the stepper does not offer). `None` at either end.
pub(crate) fn cleanup_step(days: u32, up: bool) -> Option<u32> {
    // Never sorts above every number of days.
    let rank = |days: u32| if days == 0 { u32::MAX } else { days };
    let current = rank(days);
    if up {
        CLEANUP_STEPS.into_iter().find(|step| rank(*step) > current)
    } else {
        CLEANUP_STEPS
            .into_iter()
            .rev()
            .find(|step| rank(*step) < current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A version that names a format says which; one that could not be
    /// read says only that a newer Resonance is needed.
    #[test]
    fn an_unreadable_version_is_not_shown_as_a_number() {
        assert_eq!(
            problem_text(Lang::En, ImportProblem::UnsupportedVersion(2)),
            "This file needs a newer Resonance (format 2)."
        );
        assert_eq!(
            problem_text(Lang::En, ImportProblem::UnsupportedVersion(u32::MAX)),
            "This file needs a newer Resonance."
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("resonance-transfer-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The staging file is the writer's own: a sibling that happens to have
    /// the old staging name is left alone.
    #[test]
    fn an_export_never_truncates_a_sibling() {
        let dir = scratch("sibling");
        let target = dir.join("backup.json");
        let sibling = dir.join("backup.json.tmp");
        std::fs::write(&sibling, "keep me").unwrap();

        write_file(&target, "{}").unwrap();

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{}");
        assert_eq!(std::fs::read_to_string(&sibling).unwrap(), "keep me");
        let leftovers = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(leftovers, 2, "no staging file is left behind");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_store_files_are_recognised_however_they_are_named() {
        let dir = scratch("protected");
        let store = dir.join("profiles.json");
        std::fs::write(&store, "{}").unwrap();
        let protected = vec![store.clone(), dir.join("profiles.json.bak")];

        assert!(is_protected(&store, &protected));
        assert!(is_protected(&dir.join("PROFILES.JSON"), &protected));
        assert!(is_protected(
            &dir.join(".").join("profiles.json"),
            &protected
        ));
        assert!(
            is_protected(&dir.join("profiles.json.bak"), &protected),
            "not there yet"
        );
        assert!(!is_protected(&dir.join("other.json"), &protected));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A second name for the store's own file (a hard link elsewhere) has
    /// another canonical path but is the same file, and is refused.
    #[test]
    fn the_store_file_is_recognised_by_its_identity() {
        let dir = scratch("identity");
        let store = dir.join("profiles.json");
        std::fs::write(&store, "{}").unwrap();
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let alias = elsewhere.join("backup.json");
        std::fs::hard_link(&store, &alias).unwrap();
        let protected = vec![store.clone(), dir.join("profiles.json.bak")];

        assert!(is_protected(&alias, &protected));
        assert!(!is_protected(&elsewhere.join("profiles.json"), &protected));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The same folder seen through the administrative share of its drive
    /// (`\\localhost\C$\...`): the store file and the backup it does not
    /// have yet are both refused. Skipped where the share is not reachable.
    #[test]
    fn the_store_files_are_recognised_through_a_share() {
        let dir = scratch("share");
        let store = dir.join("profiles.json");
        std::fs::write(&store, "{}").unwrap();
        let protected = vec![store.clone(), dir.join("profiles.json.bak")];

        let Some(share) = admin_share(&dir) else {
            eprintln!("skipped: the temporary folder is not on a drive letter");
            let _ = std::fs::remove_dir_all(dir);
            return;
        };
        if std::fs::metadata(share.join("profiles.json")).is_err() {
            eprintln!("skipped: the administrative share is not reachable here");
            let _ = std::fs::remove_dir_all(dir);
            return;
        }
        assert!(is_protected(&share.join("profiles.json"), &protected));
        assert!(is_protected(&share.join("PROFILES.JSON.BAK"), &protected));
        assert!(!is_protected(&share.join("other.json"), &protected));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The same folder through the administrative share of its drive, or
    /// `None` for a folder that is not on a drive letter.
    fn admin_share(dir: &Path) -> Option<PathBuf> {
        let local = dir.to_str()?;
        let (drive, rest) = local.split_once(":\\")?;
        let letter = drive.len() == 1 && drive.chars().all(|c| c.is_ascii_alphabetic());
        letter.then(|| PathBuf::from(format!(r"\\localhost\{drive}$\{rest}")))
    }

    #[test]
    fn only_a_drive_folder_has_an_administrative_share() {
        assert_eq!(
            admin_share(Path::new(r"C:\Temp\x")),
            Some(PathBuf::from(r"\\localhost\C$\Temp\x"))
        );
        assert_eq!(admin_share(Path::new(r"\\server\share\x")), None);
        assert_eq!(admin_share(Path::new(r"\\?\C:\Temp\x")), None);
    }

    /// Windows drops trailing dots and spaces from a name, so these name
    /// the store's backup even while it does not exist yet.
    #[test]
    fn trailing_dots_and_spaces_do_not_hide_a_store_file() {
        let dir = scratch("trailing");
        let protected = vec![dir.join("profiles.json"), dir.join("profiles.json.bak")];
        for name in [
            "profiles.json.bak.",
            "profiles.json.bak ",
            "profiles.json.bak . .",
        ] {
            assert!(is_protected(&dir.join(name), &protected), "{name:?}");
        }
        assert!(!is_protected(&dir.join("profiles.json.bak2"), &protected));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The 128-bit identity decides when both sides have it, the 64-bit
    /// one only otherwise, and a zero id is no identity at all.
    #[test]
    fn identities_compare_by_the_widest_both_have() {
        use identity::Identity;
        let both = |id: u128, index: u64| Identity::from_parts(Some((9, id)), Some((9, index)));
        assert!(both(5, 1).same(&both(5, 1)));
        assert!(!both(5, 1).same(&both(6, 1)), "the 128-bit ids differ");
        let basic = Identity::from_parts(None, Some((9, 1)));
        assert!(basic.same(&both(5, 1)), "only the 64-bit one is on both");
        let zero = Identity::from_parts(Some((9, 0)), Some((9, 0)));
        assert!(!zero.same(&zero), "a zero id says nothing");
        let none = Identity::from_parts(None, None);
        assert!(!none.same(&none));
    }

    #[test]
    fn dates_are_counted_from_the_epoch() {
        assert_eq!(civil_date(0), (1970, 1, 1));
        assert_eq!(civil_date(59), (1970, 3, 1));
        assert_eq!(civil_date(20_794), (2026, 12, 7));
        assert_eq!(civil_date(11_016), (2000, 2, 29));
    }

    #[test]
    fn the_suggested_name_carries_the_date() {
        let name = default_file_name(SystemTime::now());
        assert!(name.starts_with("resonance-profiles-"), "{name}");
        assert!(name.ends_with(".json"), "{name}");
        let date = &name["resonance-profiles-".len()..name.len() - ".json".len()];
        let parts: Vec<&str> = date.split('-').collect();
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), [4, 2, 2]);
    }

    #[test]
    fn only_known_times_older_than_the_age_are_counted() {
        let now = 100 * SECONDS_PER_DAY;
        let entries = [
            0,
            now - 5 * SECONDS_PER_DAY,
            now - 30 * SECONDS_PER_DAY,
            now - 30 * SECONDS_PER_DAY - 1,
            now - 90 * SECONDS_PER_DAY,
        ];
        assert_eq!(stale_entries(&entries, now, 30), 2);
        assert_eq!(stale_entries(&entries, now, 7), 3);
        assert_eq!(stale_entries(&entries, now, 0), 0, "off");
    }

    #[test]
    fn seen_captions_read_naturally() {
        let now = 1000 * SECONDS_PER_DAY;
        let ago = |days: u64| now - days * SECONDS_PER_DAY;
        assert_eq!(seen_caption(Lang::En, now + 50, now), "Seen today");
        assert_eq!(seen_caption(Lang::En, ago(0), now), "Seen today");
        assert_eq!(seen_caption(Lang::En, ago(1), now), "Seen yesterday");
        assert_eq!(seen_caption(Lang::En, ago(6), now), "Seen 6 days ago");
        assert_eq!(seen_caption(Lang::En, ago(21), now), "Seen 3 weeks ago");
        assert_eq!(seen_caption(Lang::En, ago(95), now), "Seen 3 months ago");
        assert_eq!(
            seen_caption(Lang::En, ago(400), now),
            "Seen over a year ago"
        );
    }

    #[test]
    fn the_stepper_walks_the_steps_from_any_value() {
        assert_eq!(cleanup_step(90, true), Some(180));
        assert_eq!(cleanup_step(90, false), Some(60));
        assert_eq!(cleanup_step(7, false), None);
        assert_eq!(cleanup_step(365, true), Some(0), "past a year is never");
        assert_eq!(cleanup_step(0, true), None);
        assert_eq!(cleanup_step(0, false), Some(365));
        assert_eq!(cleanup_step(45, true), Some(60), "between steps");
        assert_eq!(cleanup_step(45, false), Some(30));
        assert_eq!(cleanup_label(Lang::En, 0), "Never");
        assert_eq!(cleanup_label(Lang::En, 365), "1 year");
        assert_eq!(cleanup_label(Lang::En, 30), "30 days");
        assert_eq!(cleanup_label(Lang::Tr, 30), "30 gün");
        assert_eq!(cleanup_label(Lang::De, 0), "Für immer");
    }

    /// A report is kept as what happened and worded when it is shown, so a
    /// language picked afterwards applies to it too.
    #[test]
    fn reports_are_worded_in_the_language_they_are_shown_in() {
        let imported = Message::Imported {
            entries: 5,
            new: 3,
            replaced: 2,
            settings: true,
        };
        assert_eq!(
            imported.text(Lang::En),
            "Imported 5 entries and settings (3 new, 2 replaced)."
        );
        assert_eq!(
            imported.text(Lang::Tr),
            "5 kayıt ve ayarlar içe aktarıldı (3 yeni, 2 değişen)."
        );
        let one = Message::Imported {
            entries: 1,
            new: 1,
            replaced: 0,
            settings: false,
        };
        assert_eq!(one.text(Lang::En), "Imported 1 entry (1 new, 0 replaced).");
        assert_eq!(
            Message::ProtectedFile("profiles.json".to_owned()).text(Lang::Tr),
            "profiles.json, Resonance’ın kendi profil dosyası. Başka bir ad seçin."
        );
        assert_eq!(
            Message::SavedTo("backup.json".to_owned()).text(Lang::De),
            "In backup.json gespeichert."
        );
        assert_eq!(
            Message::Problem(ImportProblem::UnsupportedVersion(4)).text(Lang::Fr),
            "Nécessite un Resonance plus récent (format 4)."
        );
    }
}
