//! Profile export, import, and pruning without I/O.

use crate::store::{
    AppRules, EndpointProfile, ProfileStore, ReadingNote, Settings, SCHEMA_VERSION,
};
use resonance_core::messages::{DataFlow, EndpointId, ProcessKey, MAX_DOCUMENT_BYTES};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::time::{Duration, UNIX_EPOCH};

pub const EXPORT_FORMAT: &str = "resonance-profiles";
/// The export version this build writes and reads.
///
/// An export holds the playback devices only: a recording device keeps no
/// saved level (a capture session's level is the microphone's own), so there
/// is nothing of one to carry, and a document without them reads the same
/// in every release that reads version 1.
pub const EXPORT_VERSION: u32 = 1;

/// Most devices a document may hold; also bounds its device shortcuts.
pub const MAX_IMPORT_ENDPOINTS: usize = 1_000;
/// Most saved entries, over all devices, a document may hold.
pub const MAX_IMPORT_ENTRIES: usize = 10_000;
/// Most application rules a document may hold.
pub const MAX_IMPORT_APPS: usize = 10_000;
/// Most JSON values (objects, arrays and scalars alike) a document may hold.
/// A document at every limit above, every field filled in, holds about
/// 100,000; this bounds the tree a compact file of tiny values could build.
pub const MAX_IMPORT_VALUES: usize = 250_000;

// A parsed import needs to carry settings presence alongside its default-filled
// Settings. Zero is reserved for imports that omitted settings.
const WITHOUT_SETTINGS: u32 = 0;
const SECONDS_PER_DAY: u64 = 86_400;

#[derive(Serialize)]
struct ExportDocument<'a> {
    format: &'static str,
    version: u32,
    exported_at: u64,
    store: ExportStore<'a>,
}

#[derive(Serialize)]
struct ExportStore<'a> {
    schema_version: u32,
    endpoints: HashMap<&'a EndpointId, &'a EndpointProfile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    settings: Option<Settings>,
    apps: &'a HashMap<ProcessKey, AppRules>,
}

pub fn export_document(
    store: &ProfileStore,
    include_settings: bool,
    exported_at_unix: u64,
) -> String {
    let document = ExportDocument {
        format: EXPORT_FORMAT,
        version: EXPORT_VERSION,
        exported_at: exported_at_unix,
        store: ExportStore {
            schema_version: persisted_schema_version(store.schema_version),
            endpoints: store
                .endpoints
                .iter()
                .filter(|(_, profile)| profile.flow == DataFlow::Render)
                .collect(),
            // Without what belongs to this machine alone: when the update
            // check last ran, and the release it last found.
            settings: include_settings.then(|| store.settings.portable()),
            apps: &store.apps,
        },
    };
    serde_json::to_string_pretty(&document).expect("a profile store serializes to JSON")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportError {
    NotJson,
    WrongFormat,
    UnsupportedVersion(u32),
    Empty,
    TooLarge,
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotJson => f.write_str("The import is not valid JSON"),
            Self::WrongFormat => f.write_str("The import is not a recognized profile document"),
            Self::UnsupportedVersion(version) => {
                write!(f, "Profile export version {version} is unsupported")
            }
            Self::Empty => f.write_str("The import contains no usable profiles or settings"),
            Self::TooLarge => f.write_str("The import is larger than a profile document can be"),
        }
    }
}

impl std::error::Error for ImportError {}

/// Counts importable endpoints and sessions against the current store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportPreview {
    pub endpoints: usize,
    pub entries: usize,
    pub has_settings: bool,
    pub new_entries: usize,
    pub replaced_entries: usize,
}

/// Reads an export or a bare backup for use with [`apply_import`].
///
/// Only the playback devices under `endpoints` are read, each as one; the
/// recording devices a backup remembers (`capture_endpoints`) hold no saved
/// level and are left out. A store of a newer schema than this build knows
/// is refused as [`ImportError::UnsupportedVersion`]: its records may mean
/// something this build would misread, and a Replace with what it could
/// read would drop the levels saved here.
///
/// A store without settings carries schema version zero until it is applied
/// or exported. A record that cannot be read is skipped rather than turned
/// into a default; a document left with nothing usable (no saved entry, no
/// application rule, no settings object) is [`ImportError::Empty`], and one
/// past the size limits is [`ImportError::TooLarge`] before anything in it is
/// expanded.
pub fn parse_import(text: &str) -> Result<ProfileStore, ImportError> {
    if text.len() > MAX_DOCUMENT_BYTES {
        return Err(ImportError::TooLarge);
    }
    scan(text)?;
    let value: Value = serde_json::from_str(text).map_err(|_| ImportError::NotJson)?;
    let root = value.as_object().ok_or(ImportError::WrongFormat)?;
    let document = if root.contains_key("format")
        || (root.contains_key("version") && root.contains_key("store"))
    {
        if root.get("format").and_then(Value::as_str) != Some(EXPORT_FORMAT) {
            return Err(ImportError::WrongFormat);
        }
        let version = match root.get("version") {
            None | Some(Value::Null) => return Err(ImportError::WrongFormat),
            Some(version) => read_version(version)?,
        };
        if version != EXPORT_VERSION {
            return Err(ImportError::UnsupportedVersion(version));
        }
        root.get("store")
            .and_then(Value::as_object)
            .ok_or(ImportError::WrongFormat)?
    } else {
        root
    };
    // A schema this build cannot place (a newer one, or a number it cannot
    // read at all) is refused, never taken as absent.
    let schema = match document.get("schema_version") {
        None | Some(Value::Null) => None,
        Some(schema) => Some(read_version(schema)?),
    };
    if let Some(schema) = schema.filter(|schema| *schema > SCHEMA_VERSION) {
        return Err(ImportError::UnsupportedVersion(schema));
    }

    let endpoints: Map<String, Value> = document
        .get("endpoints")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(id, endpoint)| Some((id.clone(), normalize_endpoint(endpoint)?)))
        .collect();
    // Only an object can be settings; anything else is no settings at all.
    let settings = document
        .get("settings")
        .filter(|settings| settings.is_object());
    // A blank or `pid:` key names no program; such a rule is dropped here,
    // before it could count as content.
    let apps: Option<Map<String, Value>> =
        document.get("apps").and_then(Value::as_object).map(|apps| {
            apps.iter()
                .filter(|(process, _)| is_program(process))
                .map(|(process, rules)| (process.clone(), rules.clone()))
                .collect()
        });
    let schema_version = if settings.is_some() {
        persisted_schema_version(schema.unwrap_or(WITHOUT_SETTINGS))
    } else {
        WITHOUT_SETTINGS
    };
    let mut store: ProfileStore = serde_json::from_value(json!({
        "schema_version": schema_version,
        "endpoints": endpoints,
        "settings": settings,
        "apps": apps,
    }))
    .map_err(|_| ImportError::WrongFormat)?;
    // Settings exported before the language setting existed say nothing
    // about it; importing them must not reset the language in use.
    store.settings.language_missing = ReadingNote(settings.is_some_and(|settings| {
        settings
            .get("language")
            .and_then(Value::as_str)
            .and_then(crate::store::language::from_code)
            .is_none()
    }));
    // Judged after the lenient reading, so a record it dropped is no reason
    // to accept the document.
    if !has_content(&store, settings.is_some()) {
        return Err(ImportError::Empty);
    }
    Ok(store)
}

/// Whether an import, once applied, brings anything: a saved level on a
/// playback device, an application rule, or settings. A file whose only
/// levels belong to recording devices brings nothing, and a Replace with
/// it would only erase the levels saved here.
pub fn brings_content(preview: &ImportPreview, imported: &ProfileStore) -> bool {
    preview.entries > 0 || !imported.apps.is_empty() || preview.has_settings
}

/// Whether a store holds anything an import can use: a saved entry of a
/// named program, an application rule, or (when they are part of the
/// document) settings. A device remembered with nothing saved on it is not
/// content. Export and import both go by this, so whatever is exported can
/// be imported again.
pub fn has_content(store: &ProfileStore, with_settings: bool) -> bool {
    with_settings
        || !store.apps.is_empty()
        || store
            .endpoints
            .values()
            .any(|profile| profile.sessions.keys().any(|process| is_program(process)))
}

// A key that names a program: not blank and not a `pid:` stand-in.
fn is_program(process: &str) -> bool {
    !process.trim().is_empty() && !process.starts_with("pid:")
}

/// Whether `store` fits the limits [`parse_import`] enforces, so an export of
/// it can be imported again. Device shortcuts count only when the settings
/// are exported with it.
pub fn fits_import_limits(store: &ProfileStore, with_settings: bool) -> bool {
    // Only what an export carries counts: the playback devices.
    let exported = || {
        store
            .endpoints
            .values()
            .filter(|profile| profile.flow == DataFlow::Render)
    };
    let entries: usize = exported().map(|profile| profile.sessions.len()).sum();
    exported().count() <= MAX_IMPORT_ENDPOINTS
        && entries <= MAX_IMPORT_ENTRIES
        && store.apps.len() <= MAX_IMPORT_APPS
        && (!with_settings || store.settings.device_hotkeys.len() <= MAX_IMPORT_ENDPOINTS)
}

/// Reads `text` once without building it, counting the devices, entries,
/// application rules, device shortcuts and values it holds, and stops at
/// the first one past its limit. Only a document that passes is built into
/// a tree. Strings are bounded by the byte cap and nesting by the JSON
/// reader's own depth limit.
///
/// It counts the way the parser reads: the top level (a bare backup) and
/// `store` (an export) are counted apart, since only one of them is read,
/// and a key repeated in a counted object counts once, since only its last
/// copy is kept. It is stricter in two ways, both out of reach of any file
/// Resonance writes: the section the parser will ignore must also be within
/// the limits (which one is read is only known once the whole top level
/// is), and a repeated device or `sessions` object counts every copy's
/// entries. The value limit counts everything, ignored parts included,
/// since the tree holds them all.
///
/// A file past a limit is too large, unless the reading has already seen
/// that it is no profile document at all: a top level that is not an
/// object, or a `format` that is not ours.
fn scan(text: &str) -> Result<(), ImportError> {
    use serde::de::DeserializeSeed;
    let mut counts = Counts::default();
    let mut reader = serde_json::Deserializer::from_str(text);
    let read = Scan {
        place: Place::Root,
        counts: &mut counts,
    }
    .deserialize(&mut reader)
    .and_then(|()| reader.end());
    match read {
        Ok(()) => Ok(()),
        Err(_) if counts.over && counts.foreign => Err(ImportError::WrongFormat),
        Err(_) if counts.over => Err(ImportError::TooLarge),
        Err(_) => Err(ImportError::NotJson),
    }
}

/// The top level of a bare backup, or `store` of an export.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Top = 0,
    Store = 1,
}

/// What one section holds so far.
#[derive(Default)]
struct Tally {
    endpoints: usize,
    entries: usize,
    apps: usize,
    device_hotkeys: usize,
}

/// Picks one count out of a [`Tally`].
type Counter = fn(&mut Tally) -> &mut usize;

/// What has been read so far; `over` once a limit was crossed, `foreign`
/// once the document showed it is not a profile document.
#[derive(Default)]
struct Counts {
    values: usize,
    sections: [Tally; 2],
    over: bool,
    foreign: bool,
}

impl Counts {
    /// Counts one more in `section` and says whether it is within `limit`.
    fn add(&mut self, section: Section, count: Counter, limit: usize) -> bool {
        let counter = count(&mut self.sections[section as usize]);
        *counter += 1;
        let within = *counter <= limit;
        self.over |= !within;
        within
    }

    fn add_value(&mut self) -> bool {
        self.values += 1;
        let within = self.values <= MAX_IMPORT_VALUES;
        self.over |= !within;
        within
    }
}

/// Where in a document a value sits, as far as the limits care.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Root,
    Format,
    Store,
    Endpoints(Section),
    Endpoint(Section),
    Sessions(Section),
    Settings(Section),
    DeviceHotkeys(Section),
    Apps(Section),
    Other,
}

impl Place {
    /// The place of the value under `key` in an object at `self`.
    fn child(self, key: &str) -> Place {
        let section = match self {
            Place::Root => Some(Section::Top),
            Place::Store => Some(Section::Store),
            _ => None,
        };
        match (self, section, key) {
            (Place::Root, _, "format") => Place::Format,
            (Place::Root, _, "store") => Place::Store,
            (_, Some(section), "endpoints") => Place::Endpoints(section),
            (_, Some(section), "settings") => Place::Settings(section),
            (_, Some(section), "apps") => Place::Apps(section),
            (Place::Endpoints(section), _, _) => Place::Endpoint(section),
            (Place::Endpoint(section), _, "sessions") => Place::Sessions(section),
            (Place::Settings(section), _, "device_hotkeys") => Place::DeviceHotkeys(section),
            _ => Place::Other,
        }
    }
}

const OVER_LIMIT: &str = "past the import limits";

/// Reads one value at `place` and everything under it.
struct Scan<'c> {
    place: Place,
    counts: &'c mut Counts,
}

impl Scan<'_> {
    /// Counts this value; at the top level or as the format, also notes
    /// whether it shows a foreign document.
    fn value<E: serde::de::Error>(self, kind: Kind<'_>) -> Result<(), E> {
        match (self.place, kind) {
            (Place::Root, Kind::Map) => {}
            (Place::Root, _) => self.counts.foreign = true,
            (Place::Format, Kind::Str(format)) if format == EXPORT_FORMAT => {}
            (Place::Format, _) => self.counts.foreign = true,
            _ => {}
        }
        if self.counts.add_value() {
            Ok(())
        } else {
            Err(E::custom(OVER_LIMIT))
        }
    }
}

/// What kind of value was read, as far as [`Scan::value`] cares.
enum Kind<'a> {
    Map,
    Str(&'a str),
    Other,
}

impl<'de> serde::de::DeserializeSeed<'de> for Scan<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, reader: D) -> Result<(), D::Error> {
        reader.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for Scan<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<(), E> {
        self.value(Kind::Other)
    }

    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<(), E> {
        self.value(Kind::Other)
    }

    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<(), E> {
        self.value(Kind::Other)
    }

    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<(), E> {
        self.value(Kind::Other)
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<(), E> {
        self.value(Kind::Str(text))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
        self.value(Kind::Other)
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<(), E> {
        self.value(Kind::Other)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let Scan { place, counts } = self;
        Scan {
            place,
            counts: &mut *counts,
        }
        .value(Kind::Other)?;
        while seq
            .next_element_seed(Scan {
                place: Place::Other,
                counts: &mut *counts,
            })?
            .is_some()
        {
            if let Place::DeviceHotkeys(section) = place {
                if !counts.add(section, |t| &mut t.device_hotkeys, MAX_IMPORT_ENDPOINTS) {
                    return Err(serde::de::Error::custom(OVER_LIMIT));
                }
            }
        }
        Ok(())
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let Scan { place, counts } = self;
        Scan {
            place,
            counts: &mut *counts,
        }
        .value(Kind::Map)?;
        let counted: Option<(Section, Counter, usize)> = match place {
            Place::Endpoints(section) => {
                Some((section, |t| &mut t.endpoints, MAX_IMPORT_ENDPOINTS))
            }
            Place::Sessions(section) => Some((section, |t| &mut t.entries, MAX_IMPORT_ENTRIES)),
            Place::Apps(section) => Some((section, |t| &mut t.apps, MAX_IMPORT_APPS)),
            _ => None,
        };
        // The keys of a counted object, so a repeated one counts once; never
        // more of them than its limit allows.
        let mut seen: HashSet<String> = HashSet::new();
        while let Some(key) = map.next_key_seed(Key {
            place,
            keep: counted.is_some(),
        })? {
            if let (Some((section, count, limit)), Some(name)) = (counted, key.name) {
                if seen.insert(name) && !counts.add(section, count, limit) {
                    return Err(serde::de::Error::custom(OVER_LIMIT));
                }
            }
            map.next_value_seed(Scan {
                place: key.place,
                counts: &mut *counts,
            })?;
        }
        Ok(())
    }
}

/// Reads a key: the place of its value, and the key itself when `keep`.
struct Key {
    place: Place,
    keep: bool,
}

/// A key as [`Key`] read it.
struct ReadKey {
    place: Place,
    name: Option<String>,
}

impl<'de> serde::de::DeserializeSeed<'de> for Key {
    type Value = ReadKey;

    fn deserialize<D: serde::Deserializer<'de>>(self, reader: D) -> Result<ReadKey, D::Error> {
        reader.deserialize_str(self)
    }
}

impl<'de> serde::de::Visitor<'de> for Key {
    type Value = ReadKey;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an object key")
    }

    fn visit_str<E: serde::de::Error>(self, key: &str) -> Result<ReadKey, E> {
        Ok(ReadKey {
            place: self.place.child(key),
            name: self.keep.then(|| key.to_owned()),
        })
    }
}

fn persisted_schema_version(schema_version: u32) -> u32 {
    if schema_version == WITHOUT_SETTINGS {
        ProfileStore::default().schema_version
    } else {
        schema_version
    }
}

fn read_u32(value: &Value) -> Option<u32> {
    u32::try_from(value.as_u64()?).ok()
}

/// A version or schema number that is present. One that is not a whole
/// number this build can hold is refused as a version it does not know
/// ([`UNREADABLE_VERSION`]).
fn read_version(value: &Value) -> Result<u32, ImportError> {
    read_u32(value).ok_or(ImportError::UnsupportedVersion(UNREADABLE_VERSION))
}

/// What [`ImportError::UnsupportedVersion`] carries for a version number
/// that cannot be read.
pub const UNREADABLE_VERSION: u32 = u32::MAX;

// Fill fields required by the store's deserializer while keeping valid
// siblings. An endpoint that is not an object is skipped. Every device read
// here is a playback device, whatever it says.
fn normalize_endpoint(endpoint: &Value) -> Option<Value> {
    let endpoint = endpoint.as_object()?;
    let sessions: Map<String, Value> = endpoint
        .get("sessions")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(process, _)| is_program(process))
        .filter_map(|(process, entry)| Some((process.clone(), normalize_session(entry)?)))
        .collect();
    Some(json!({
        "friendly_name": endpoint.get("friendly_name").and_then(Value::as_str).unwrap_or_default(),
        "flow": "render",
        "last_seen": normalize_timestamp(endpoint.get("last_seen").unwrap_or(&Value::Null)),
        "sessions": sessions,
    }))
}

// A saved entry needs a level in range; a mute or lock that is present must
// be a flag. Anything else is a damaged record and is skipped, never read as
// a default full-volume entry. A missing or unreadable time reads as unknown.
fn normalize_session(entry: &Value) -> Option<Value> {
    let entry = entry.as_object()?;
    let volume = entry
        .get("volume")?
        .as_f64()
        .filter(|volume| (0.0..=1.0).contains(volume))?;
    let flag = |key: &str| match entry.get(key) {
        None => Some(false),
        Some(value) => value.as_bool(),
    };
    Some(json!({
        "volume": volume,
        "muted": flag("muted")?,
        "updated_at": normalize_timestamp(entry.get("updated_at").unwrap_or(&Value::Null)),
        "locked": flag("locked")?,
    }))
}

fn normalize_timestamp(value: &Value) -> Value {
    if checked_timestamp(value).is_some() {
        value.clone()
    } else {
        json!({ "secs": 0, "nanos": 0 })
    }
}

// Check the range before the store deserializer constructs a SystemTime.
fn checked_timestamp(value: &Value) -> Option<std::time::SystemTime> {
    let secs = value["secs"].as_u64()?;
    let nanos = read_u32(&value["nanos"])?;
    let duration = Duration::from_secs(secs).checked_add(Duration::from_nanos(nanos.into()))?;
    UNIX_EPOCH.checked_add(duration)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMode {
    Merge,
    Replace,
}

/// Applies imported sessions and optionally settings. Merge keeps metadata
/// (name, flow, last seen) for existing endpoints. Both modes count overlaps
/// with the current store.
///
/// Application rules follow the mode too: merge keeps the current ones and
/// lets the import's preferred outputs win, replace keeps only the import's.
/// A release still pending here is never dropped, and an application that
/// loses its preferred output is marked for release, since Windows keeps the
/// override until it is cleared.
pub fn apply_import(
    current: &ProfileStore,
    imported: &ProfileStore,
    mode: MergeMode,
    import_settings: bool,
) -> (ProfileStore, ImportPreview) {
    apply_import_with(current, imported, mode, import_settings, &HashSet::new())
}

/// [`apply_import`], also told which devices are recording devices on this
/// machine (`recording`: present ones, and ones whose flow is not known
/// yet). Neither they nor the recording devices the store remembers get a
/// level from the file, and none is ever stored as a playback device.
pub fn apply_import_with(
    current: &ProfileStore,
    imported: &ProfileStore,
    mode: MergeMode,
    import_settings: bool,
    recording: &HashSet<EndpointId>,
) -> (ProfileStore, ImportPreview) {
    let has_settings = imported.schema_version != WITHOUT_SETTINGS;
    let is_recording = |id: &EndpointId| {
        recording.contains(id)
            || current
                .endpoints
                .get(id)
                .is_some_and(|profile| profile.flow == DataFlow::Capture)
    };
    let mut result = ProfileStore {
        schema_version: persisted_schema_version(current.schema_version),
        // A Replace keeps the recording devices remembered here: a file
        // never carries any, so it has nothing to replace them with.
        endpoints: match mode {
            MergeMode::Merge => current.endpoints.clone(),
            MergeMode::Replace => current
                .endpoints
                .iter()
                .filter(|(_, profile)| profile.flow == DataFlow::Capture)
                .map(|(id, profile)| (id.clone(), profile.clone()))
                .collect(),
        },
        settings: if import_settings && has_settings {
            // What belongs to this machine alone is never taken from a file.
            let mut settings = imported.settings.clone().keeping_local(&current.settings);
            if settings.language_missing.0 {
                settings.language = current.settings.language;
                settings.language_missing = ReadingNote(false);
            }
            settings
        } else {
            current.settings.clone()
        },
        apps: import_apps(&current.apps, &imported.apps, mode),
    };
    let mut preview = ImportPreview {
        endpoints: imported
            .endpoints
            .keys()
            .filter(|id| !is_recording(id))
            .count(),
        entries: 0,
        has_settings,
        new_entries: 0,
        replaced_entries: 0,
    };

    for (id, source) in &imported.endpoints {
        // A recording device keeps no saved level, and keeps its flow.
        if is_recording(id) {
            continue;
        }
        let existing = current.endpoints.get(id);
        let target = result
            .endpoints
            .entry(id.clone())
            .or_insert_with(|| EndpointProfile {
                friendly_name: source.friendly_name.clone(),
                flow: source.flow,
                last_seen: source.last_seen,
                sessions: HashMap::new(),
            });
        for (process, entry) in source
            .sessions
            .iter()
            .filter(|(key, _)| !key.starts_with("pid:"))
        {
            target.sessions.insert(process.clone(), *entry);
            preview.entries += 1;
            if existing.is_some_and(|profile| profile.sessions.contains_key(process)) {
                preview.replaced_entries += 1;
            } else {
                preview.new_entries += 1;
            }
        }
    }
    (result, preview)
}

// An imported preference wins. An imported pending release is honoured on
// Replace — restoring a backup after the local profiles were lost — and on
// Merge only for an application Resonance already routes or releases here:
// a release from another machine would otherwise clear an output the user
// chose in Windows itself. It never undoes a preference kept here.
fn import_apps(
    current: &HashMap<ProcessKey, AppRules>,
    imported: &HashMap<ProcessKey, AppRules>,
    mode: MergeMode,
) -> HashMap<ProcessKey, AppRules> {
    let mut apps = match mode {
        MergeMode::Merge => current.clone(),
        MergeMode::Replace => HashMap::new(),
    };
    for (process, rules) in imported {
        if let Some(endpoint) = &rules.preferred_endpoint {
            let target = apps.entry(process.clone()).or_default();
            target.preferred_endpoint = Some(endpoint.clone());
            target.clear_pending = false;
        } else if rules.clear_pending {
            let ours = current.get(process).is_some_and(|rules| !rules.is_empty());
            if mode == MergeMode::Replace || ours {
                let target = apps.entry(process.clone()).or_default();
                target.clear_pending = target.preferred_endpoint.is_none();
            }
        }
    }
    for (process, rules) in current {
        let routed = rules.preferred_endpoint.is_some() || rules.clear_pending;
        let kept = apps
            .get(process)
            .is_some_and(|rules| rules.preferred_endpoint.is_some());
        if routed && !kept {
            let target = apps.entry(process.clone()).or_default();
            target.preferred_endpoint = None;
            target.clear_pending = true;
        }
    }
    apps.retain(|_, rules| !rules.is_empty());
    apps
}

/// Removes sessions whose updates are strictly older than the given age.
pub fn prune_stale(
    store: &ProfileStore,
    now_unix: u64,
    older_than_days: u32,
) -> (ProfileStore, usize) {
    let now = Duration::from_secs(now_unix);
    let max_age = Duration::from_secs(u64::from(older_than_days) * SECONDS_PER_DAY);
    let mut result = store.clone();
    let mut removed = 0;
    for profile in result.endpoints.values_mut() {
        let before = profile.sessions.len();
        profile.sessions.retain(|_, entry| {
            // Imports use the epoch for missing or unreadable timestamps.
            match entry.updated_at.duration_since(UNIX_EPOCH) {
                Ok(updated) => updated.is_zero() || now.saturating_sub(updated) <= max_age,
                Err(before_epoch) => now.saturating_add(before_epoch.duration()) <= max_age,
            }
        });
        removed += before - profile.sessions.len();
    }
    (result, removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{DevicePriority, PriorityEntry, PriorityList, SessionEntry};
    use resonance_core::messages::{DataFlow, ProcessKey};

    fn session(volume: f32, updated_at: u64) -> SessionEntry {
        SessionEntry {
            volume,
            muted: false,
            updated_at: UNIX_EPOCH + Duration::from_secs(updated_at),
            locked: false,
        }
    }

    fn endpoint(sessions: &[(&str, SessionEntry)]) -> EndpointProfile {
        EndpointProfile {
            friendly_name: "Speakers".into(),
            flow: DataFlow::Render,
            last_seen: UNIX_EPOCH + Duration::from_secs(1),
            sessions: sessions
                .iter()
                .map(|(process, entry)| (ProcessKey::from(*process), *entry))
                .collect(),
        }
    }

    fn sample_store() -> ProfileStore {
        ProfileStore {
            endpoints: HashMap::from([(
                EndpointId::from("speakers"),
                endpoint(&[("music.exe", session(0.4, 12))]),
            )]),
            settings: Settings {
                autostart: true,
                ..Settings::default()
            },
            ..ProfileStore::default()
        }
    }

    /// A file exported before the language setting existed says nothing
    /// about the language, so importing its settings keeps the one in use;
    /// a file that names one, "same as Windows" included, brings it.
    #[test]
    fn imported_settings_without_a_language_keep_the_current_one() {
        use resonance_core::messages::Language;
        let document = |settings: &str| {
            format!(
                r#"{{ "format": "resonance-profiles", "version": 1, "exported_at": 1,
                    "store": {{ "schema_version": 2, "endpoints": {{}},
                                "settings": {settings}, "apps": {{}} }} }}"#
            )
        };
        let mut current = ProfileStore::default();
        current.settings.language = Language::Turkish;

        let old = parse_import(&document(r#"{ "autostart": true }"#)).unwrap();
        for mode in [MergeMode::Merge, MergeMode::Replace] {
            let (applied, _) = apply_import(&current, &old, mode, true);
            assert_eq!(applied.settings.language, Language::Turkish, "{mode:?}");
            assert!(applied.settings.autostart, "{mode:?}");
            assert_eq!(applied.settings, {
                let mut expected = old.settings.clone();
                expected.language = Language::Turkish;
                expected
            });
        }

        for (code, language) in [("de", Language::German), ("system", Language::System)] {
            let named = parse_import(&document(&format!(r#"{{ "language": "{code}" }}"#))).unwrap();
            let (applied, _) = apply_import(&current, &named, MergeMode::Merge, true);
            assert_eq!(applied.settings.language, language, "{code}");
        }

        // A value it cannot read is no language either.
        let unreadable = parse_import(&document(r#"{ "language": 7 }"#)).unwrap();
        let (applied, _) = apply_import(&current, &unreadable, MergeMode::Merge, true);
        assert_eq!(applied.settings.language, Language::Turkish);
    }

    /// The update switch travels with the settings; when the check last ran
    /// and the release it found belong to the machine and never do. Settings
    /// exported before the switch existed read it as off.
    #[test]
    fn the_update_switch_travels_and_its_record_stays_home() {
        let mut there = sample_store();
        there.settings.check_for_updates = true;
        there.settings.last_update_check = Some(1_765_000_000);
        there.settings.known_update = Some("0.9.0".to_owned());
        let export = export_document(&there, true, 1);
        let value: Value = serde_json::from_str(&export).unwrap();
        let settings = &value["store"]["settings"];
        assert_eq!(settings["check_for_updates"], true);
        assert!(settings.get("last_update_check").is_none(), "{settings}");
        assert!(settings.get("known_update").is_none(), "{settings}");

        let mut here = ProfileStore::default();
        here.settings.last_update_check = Some(42);
        here.settings.known_update = Some("0.2.0".to_owned());
        let imported = parse_import(&export).unwrap();
        for mode in [MergeMode::Merge, MergeMode::Replace] {
            let (applied, _) = apply_import(&here, &imported, mode, true);
            assert!(applied.settings.check_for_updates, "{mode:?}");
            assert_eq!(applied.settings.last_update_check, Some(42), "{mode:?}");
            assert_eq!(
                applied.settings.known_update.as_deref(),
                Some("0.2.0"),
                "{mode:?}"
            );
        }

        // A backup that does carry a record (a bare profiles.json) does not
        // bring it either.
        let bare = serde_json::to_string(&there).unwrap();
        let (applied, _) =
            apply_import(&here, &parse_import(&bare).unwrap(), MergeMode::Merge, true);
        assert!(applied.settings.check_for_updates);
        assert_eq!(applied.settings.last_update_check, Some(42));

        // Settings from before the switch: off, whatever was on here.
        here.settings.check_for_updates = true;
        let old = r#"{ "format": "resonance-profiles", "version": 1, "exported_at": 1,
            "store": { "schema_version": 3, "endpoints": {},
                       "settings": { "autostart": true }, "apps": {} } }"#;
        let (applied, _) = apply_import(&here, &parse_import(old).unwrap(), MergeMode::Merge, true);
        assert!(!applied.settings.check_for_updates);
        assert_eq!(applied.settings.last_update_check, Some(42));
    }

    #[test]
    fn round_trip_with_settings_matches_repository_shape() {
        let store = sample_store();
        let export = export_document(&store, true, u64::MAX);
        let value: Value = serde_json::from_str(&export).unwrap();
        let bare: Value =
            serde_json::from_str(&serde_json::to_string_pretty(&store).unwrap()).unwrap();
        assert!(export.contains("\n  "));
        assert_eq!(value["format"], EXPORT_FORMAT);
        assert_eq!(value["version"], EXPORT_VERSION);
        assert_eq!(value["exported_at"], u64::MAX);
        assert_eq!(value["store"], bare);
        assert_eq!(parse_import(&export).unwrap(), store);
    }

    #[test]
    fn round_trip_without_settings_omits_the_field() {
        let store = sample_store();
        let export = export_document(&store, false, 123);
        let value: Value = serde_json::from_str(&export).unwrap();
        assert!(value["store"].get("settings").is_none());

        let imported = parse_import(&export).unwrap();
        assert_eq!(imported.endpoints, store.endpoints);
        assert_eq!(imported.settings, Settings::default());
        let reexport: Value =
            serde_json::from_str(&export_document(&imported, false, 123)).unwrap();
        assert_eq!(reexport, value);
        let (applied, preview) = apply_import(&store, &imported, MergeMode::Replace, true);
        assert!(!preview.has_settings);
        assert_eq!(applied, store);
    }

    #[test]
    fn accepts_a_bare_backup() {
        let store = sample_store();
        let backup = serde_json::to_string_pretty(&store).unwrap();
        assert_eq!(parse_import(&backup).unwrap(), store);
    }

    #[test]
    fn reports_invalid_or_empty_documents() {
        assert_eq!(parse_import("{"), Err(ImportError::NotJson));
        assert_eq!(parse_import("[]"), Err(ImportError::WrongFormat));
        assert_eq!(
            parse_import(r#"{"format":"other","version":1,"store":{}}"#),
            Err(ImportError::WrongFormat)
        );
        assert_eq!(
            parse_import(r#"{"format":"resonance-profiles","store":{}}"#),
            Err(ImportError::WrongFormat)
        );
        assert_eq!(
            parse_import(r#"{"format":"resonance-profiles","version":2,"store":{}}"#),
            Err(ImportError::UnsupportedVersion(2))
        );
        assert_eq!(
            parse_import(r#"{"format":"resonance-profiles","version":0,"store":{}}"#),
            Err(ImportError::UnsupportedVersion(0))
        );
        assert_eq!(
            parse_import(r#"{"format":"resonance-profiles","version":1,"store":{}}"#),
            Err(ImportError::Empty)
        );
        assert_eq!(parse_import(r#"{"endpoints":{}}"#), Err(ImportError::Empty));
    }

    #[test]
    fn skips_damaged_records_and_keeps_valid_siblings() {
        let imported = parse_import(
            r#"{
                "settings": { "overlay_opacity": "bad", "autostart": true },
                "endpoints": {
                    "speakers": {
                        "friendly_name": 17,
                        "last_seen": { "secs": 18446744073709551615, "nanos": 0 },
                        "sessions": {
                            "music.exe": {
                                "volume": 0.25, "muted": true,
                                "updated_at": { "secs": 12, "nanos": 90 }
                            },
                            "untimed.exe": { "volume": 0.5, "updated_at": "soon" },
                            "bad-volume.exe": { "volume": "bad" },
                            "loud.exe": { "volume": 1.5 },
                            "no-volume.exe": { "muted": true },
                            "bad-mute.exe": { "volume": 0.5, "muted": "yes" },
                            "bad-lock.exe": { "volume": 0.5, "locked": 1 },
                            "broken.exe": null
                        }
                    },
                    "not-a-device": 4
                },
                "store": true
            }"#,
        )
        .unwrap();
        assert_eq!(
            imported.schema_version,
            ProfileStore::default().schema_version
        );
        assert_eq!(imported.settings, sample_store().settings);
        assert_eq!(imported.endpoints.len(), 1);
        let endpoint = &imported.endpoints["speakers"];
        assert_eq!(endpoint.friendly_name, "");
        assert_eq!(endpoint.last_seen, UNIX_EPOCH);
        assert_eq!(
            endpoint.sessions["music.exe"],
            SessionEntry {
                volume: 0.25,
                muted: true,
                updated_at: UNIX_EPOCH + Duration::new(12, 90),
                locked: false,
            }
        );
        assert_eq!(endpoint.sessions["untimed.exe"], session(0.5, 0));
        assert_eq!(endpoint.sessions.len(), 2, "damaged records are skipped");
    }

    /// A damaged record never stands in for a saved level: merging it leaves
    /// the current, locked, quiet entry alone.
    #[test]
    fn a_null_record_does_not_overwrite_a_saved_level() {
        let mut current = sample_store();
        current
            .endpoints
            .get_mut("speakers")
            .unwrap()
            .sessions
            .get_mut("music.exe")
            .unwrap()
            .locked = true;
        let imported = parse_import(
            r#"{"endpoints":{"speakers":{"sessions":{"music.exe":null,"other.exe":{"volume":0.3}}}}}"#,
        )
        .unwrap();
        let (merged, preview) = apply_import(&current, &imported, MergeMode::Merge, false);
        assert_eq!(
            merged.endpoints["speakers"].sessions["music.exe"],
            current.endpoints["speakers"].sessions["music.exe"]
        );
        assert_eq!(preview.entries, 1);
        assert_eq!(preview.replaced_entries, 0);
    }

    /// Validity is judged after the lenient reading: a file whose only
    /// records are unusable is empty, so Replace can never erase everything
    /// for nothing.
    #[test]
    fn a_document_with_no_usable_record_is_empty() {
        for document in [
            r#"{"apps":{"x.exe":{"preferred_endpoint":5}}}"#,
            r#"{"apps":{"pid:4":{"preferred_endpoint":"a"}}}"#,
            r#"{"endpoints":{"speakers":{"sessions":{"a.exe":null}}}}"#,
            r#"{"endpoints":{"speakers":{"sessions":{"pid:9":{"volume":0.5}}}}}"#,
            r#"{"endpoints":{"speakers":{}}}"#,
            r#"{"settings":null}"#,
            r#"{"settings":[1,2]}"#,
            r#"{"format":"resonance-profiles","version":1,"store":{"endpoints":{"s":3}}}"#,
        ] {
            assert_eq!(
                parse_import(document),
                Err(ImportError::Empty),
                "{document}"
            );
        }
    }

    #[test]
    fn documents_past_the_limits_are_refused_before_expansion() {
        let padded = format!(
            "{{\"endpoints\":{{}},\"pad\":\"{}\"}}",
            "x".repeat(MAX_DOCUMENT_BYTES)
        );
        assert_eq!(parse_import(&padded), Err(ImportError::TooLarge));

        let sessions: Vec<String> = (0..=MAX_IMPORT_ENTRIES)
            .map(|i| format!("\"app{i}.exe\":{{}}"))
            .collect();
        let entries = format!(
            "{{\"endpoints\":{{\"s\":{{\"sessions\":{{{}}}}}}}}}",
            sessions.join(",")
        );
        assert_eq!(parse_import(&entries), Err(ImportError::TooLarge));

        let devices: Vec<String> = (0..=MAX_IMPORT_ENDPOINTS)
            .map(|i| format!("\"d{i}\":{{}}"))
            .collect();
        let endpoints = format!("{{\"endpoints\":{{{}}}}}", devices.join(","));
        assert_eq!(parse_import(&endpoints), Err(ImportError::TooLarge));

        let rules: Vec<String> = (0..=MAX_IMPORT_APPS)
            .map(|i| format!("\"a{i}\":{{}}"))
            .collect();
        let apps = format!("{{\"apps\":{{{}}}}}", rules.join(","));
        assert_eq!(parse_import(&apps), Err(ImportError::TooLarge));

        let bindings = vec!["{}"; MAX_IMPORT_ENDPOINTS + 1].join(",");
        let hotkeys = format!("{{\"settings\":{{\"device_hotkeys\":[{bindings}]}}}}");
        assert_eq!(parse_import(&hotkeys), Err(ImportError::TooLarge));

        assert!(fits_import_limits(&sample_store(), true));
    }

    /// The limits are counted while the document is read: one past them is
    /// refused at the record that crosses them, before the rest of the file
    /// is even looked at, so a broken tail does not change the answer.
    #[test]
    fn limits_are_enforced_while_reading() {
        let rules: Vec<String> = (0..=MAX_IMPORT_APPS)
            .map(|i| format!("\"a{i}.exe\":{{}}"))
            .collect();
        let cut_short = format!("{{\"apps\":{{{}, \"tail\": [", rules.join(","));
        assert_eq!(parse_import(&cut_short), Err(ImportError::TooLarge));

        let sessions: Vec<String> = (0..=MAX_IMPORT_ENTRIES)
            .map(|i| format!("\"app{i}.exe\":{{}}"))
            .collect();
        let spread = format!(
            "{{\"store\":{{\"endpoints\":{{\"a\":{{\"sessions\":{{{}}}}},\"b\":{{\"sessions\":{{{}}}}}}}}},\"tail\": [",
            sessions[..MAX_IMPORT_ENTRIES / 2].join(","),
            sessions[MAX_IMPORT_ENTRIES / 2..].join(","),
        );
        assert_eq!(parse_import(&spread), Err(ImportError::TooLarge));
    }

    /// A compact file under the byte cap can still hold millions of tiny
    /// values; it is refused by their count instead of being built first.
    #[test]
    fn a_file_of_many_small_values_is_refused_before_it_is_built() {
        let zeros = vec!["0"; 2_000_000].join(",");
        let padded = format!("{{\"apps\":{{\"music.exe\":{{}}}},\"pad\":[{zeros}]}}");
        assert!(padded.len() < MAX_DOCUMENT_BYTES);
        assert_eq!(parse_import(&padded), Err(ImportError::TooLarge));
    }

    /// A file that is plainly not a profile document is reported as such,
    /// not as too large, when the reading can tell before the limit: a root
    /// that is not an object, or a `format` that is not ours read first.
    #[test]
    fn a_foreign_file_past_the_limits_is_not_a_profile_file() {
        let zeros = vec!["0"; 300_000].join(",");
        assert_eq!(
            parse_import(&format!("[{zeros}]")),
            Err(ImportError::WrongFormat)
        );
        assert_eq!(
            parse_import(&format!("{{\"format\":\"other\",\"pad\":[{zeros}]}}")),
            Err(ImportError::WrongFormat)
        );
        assert_eq!(
            parse_import(&format!(
                "{{\"format\":\"{EXPORT_FORMAT}\",\"version\":1,\"pad\":[{zeros}]}}"
            )),
            Err(ImportError::TooLarge)
        );
    }

    /// A key given twice is counted once, as the reader keeps only the last.
    #[test]
    fn a_repeated_key_counts_once() {
        let rules: Vec<String> = (0..MAX_IMPORT_APPS)
            .map(|i| format!("\"a{i}.exe\":{{\"clear_pending\":true}}"))
            .collect();
        let rules = rules.join(",");
        let twice = format!("{{\"apps\":{{{rules},{rules}}}}}");
        assert!(parse_import(&twice).is_ok());
    }

    /// A store at every limit at once, with every field filled in, still
    /// fits the count of values an import reads.
    #[test]
    fn a_document_at_every_limit_is_still_read() {
        let mut store = sample_store();
        store.endpoints.clear();
        let per_device = MAX_IMPORT_ENTRIES / MAX_IMPORT_ENDPOINTS;
        for device in 0..MAX_IMPORT_ENDPOINTS {
            let sessions: Vec<(String, SessionEntry)> = (0..per_device)
                .map(|i| (format!("app{i}.exe"), session(0.5, 1_700_000_000)))
                .collect();
            let refs: Vec<(&str, SessionEntry)> =
                sessions.iter().map(|(p, e)| (p.as_str(), *e)).collect();
            store
                .endpoints
                .insert(EndpointId::from(format!("device{device}")), endpoint(&refs));
        }
        for app in 0..MAX_IMPORT_APPS {
            store.apps.insert(
                ProcessKey::from(format!("app{app}.exe")),
                AppRules {
                    preferred_endpoint: Some(EndpointId::from("device0")),
                    clear_pending: true,
                },
            );
        }
        assert!(fits_import_limits(&store, true));
        let export = export_document(&store, true, 1);
        assert!(scan(&export).is_ok(), "an export at the limits is read");
    }

    #[test]
    fn merge_and_replace_count_endpoint_process_overlaps() {
        let mut current = sample_store();
        current
            .endpoints
            .get_mut("speakers")
            .unwrap()
            .sessions
            .insert(ProcessKey::from("retained.exe"), session(0.3, 12));
        current
            .endpoints
            .insert(EndpointId::from("old-device"), endpoint(&[]));
        let mut imported = ProfileStore {
            endpoints: HashMap::from([
                (
                    EndpointId::from("speakers"),
                    endpoint(&[("music.exe", session(0.8, 42))]),
                ),
                (
                    EndpointId::from("other-device"),
                    endpoint(&[("music.exe", session(0.1, 42))]),
                ),
            ]),
            ..ProfileStore::default()
        };
        let imported_endpoint = imported.endpoints.get_mut("speakers").unwrap();
        imported_endpoint.friendly_name = "Other speakers".into();
        imported_endpoint.last_seen = UNIX_EPOCH + Duration::from_secs(42);
        let (merged, merge_preview) = apply_import(&current, &imported, MergeMode::Merge, false);
        let (replaced, replace_preview) =
            apply_import(&current, &imported, MergeMode::Replace, false);

        assert_eq!(
            merge_preview,
            ImportPreview {
                endpoints: 2,
                entries: 2,
                has_settings: true,
                new_entries: 1,
                replaced_entries: 1,
            }
        );
        assert_eq!(replace_preview, merge_preview);
        assert_eq!(
            merged.endpoints["speakers"].sessions["music.exe"],
            session(0.8, 42)
        );
        assert_eq!(
            merged.endpoints["speakers"].sessions["retained.exe"],
            session(0.3, 12)
        );
        assert_eq!(
            merged.endpoints["speakers"].friendly_name,
            current.endpoints["speakers"].friendly_name
        );
        assert_eq!(
            merged.endpoints["speakers"].last_seen,
            current.endpoints["speakers"].last_seen
        );
        assert!(merged.endpoints.contains_key("old-device"));
        assert_eq!(
            merged.endpoints["other-device"],
            imported.endpoints["other-device"]
        );
        assert_eq!(replaced.endpoints, imported.endpoints);
    }

    #[test]
    fn pid_entries_are_never_imported_or_counted() {
        let current = ProfileStore::default();
        let mut imported = sample_store();
        imported
            .endpoints
            .get_mut("speakers")
            .unwrap()
            .sessions
            .insert(ProcessKey::from("pid:42"), session(0.2, 12));
        let parsed = parse_import(&export_document(&imported, true, 1)).unwrap();
        assert!(!parsed.endpoints["speakers"].sessions.contains_key("pid:42"));

        for mode in [MergeMode::Merge, MergeMode::Replace] {
            let (applied, preview) = apply_import(&current, &imported, mode, false);
            assert_eq!(applied.endpoints, parsed.endpoints);
            assert_eq!(preview.entries, 1);
            assert_eq!(preview.new_entries, 1);
            assert_eq!(preview.replaced_entries, 0);
        }
    }

    fn with_priority_lists() -> ProfileStore {
        let mut store = sample_store();
        store.settings.device_priority.outputs = PriorityList {
            enabled: true,
            devices: vec![
                PriorityEntry {
                    id: EndpointId::from("headphones"),
                    name: "Headphones".into(),
                },
                PriorityEntry {
                    id: EndpointId::from("speakers"),
                    name: "Speakers".into(),
                },
            ],
        };
        store.settings.device_priority.inputs.devices = vec![PriorityEntry {
            id: EndpointId::from("mic"),
            name: "Microphone".into(),
        }];
        store
    }

    /// The priority lists are part of the settings, so they go wherever the
    /// settings go: into an export with settings, and back out of it.
    #[test]
    fn priority_lists_travel_with_the_settings() {
        let store = with_priority_lists();
        let export = export_document(&store, true, 1);
        let value: Value = serde_json::from_str(&export).unwrap();
        let outputs = &value["store"]["settings"]["device_priority"]["outputs"];
        assert_eq!(outputs["enabled"], true);
        assert_eq!(outputs["devices"][0]["id"], "headphones");
        assert_eq!(outputs["devices"][0]["name"], "Headphones");

        let imported = parse_import(&export).unwrap();
        assert_eq!(
            imported.settings.device_priority,
            store.settings.device_priority
        );
        let (applied, _) = apply_import(&sample_store(), &imported, MergeMode::Merge, true);
        assert_eq!(
            applied.settings.device_priority,
            store.settings.device_priority
        );
        // Imported without its settings, the file leaves the lists here
        // alone.
        let (kept, _) = apply_import(&store, &sample_store(), MergeMode::Replace, false);
        assert_eq!(
            kept.settings.device_priority,
            store.settings.device_priority
        );
        // And an export without settings carries none of it.
        assert!(!export_document(&store, false, 1).contains("device_priority"));
    }

    /// A file exported before the lists existed still imports. Its settings
    /// replace these whole, as every import of settings does, so both rules
    /// come out off and empty; its profiles are unaffected.
    #[test]
    fn an_export_from_before_the_priority_lists_still_imports() {
        let old = r#"{
            "format": "resonance-profiles",
            "version": 1,
            "exported_at": 1726000000,
            "store": {
                "schema_version": 2,
                "endpoints": {
                    "speakers": {
                        "friendly_name": "Speakers",
                        "last_seen": { "secs": 1726000000, "nanos": 0 },
                        "sessions": { "a.exe": { "volume": 0.5, "muted": false } }
                    }
                },
                "settings": { "autostart": true, "theme_id": "ember" },
                "apps": {}
            }
        }"#;
        let imported = parse_import(old).unwrap();
        assert_eq!(imported.settings.device_priority, DevicePriority::default());

        let current = with_priority_lists();
        let (applied, preview) = apply_import(&current, &imported, MergeMode::Merge, true);
        assert!(preview.has_settings);
        assert_eq!(preview.entries, 1);
        assert_eq!(applied.settings.device_priority, DevicePriority::default());
        let (kept, _) = apply_import(&current, &imported, MergeMode::Merge, false);
        assert_eq!(
            kept.settings.device_priority,
            current.settings.device_priority
        );
    }

    #[test]
    fn settings_flag_distinguishes_omitted_settings_from_explicit_defaults() {
        let current = sample_store();
        let omitted =
            parse_import(r#"{"endpoints":{"speakers":{"sessions":{"a.exe":{"volume":0.5}}}}}"#)
                .unwrap();
        let explicit = parse_import(r#"{"settings":{}}"#).unwrap();
        let malformed = parse_import(
            r#"{"settings":null,"endpoints":{"speakers":{"sessions":{"a.exe":{"volume":0.5}}}}}"#,
        )
        .unwrap();

        for mode in [MergeMode::Merge, MergeMode::Replace] {
            let (kept, preview) = apply_import(&current, &explicit, mode, false);
            assert!(preview.has_settings);
            assert_eq!(kept.settings, current.settings);

            // Settings that are not an object are no settings at all.
            for imported in [&omitted, &malformed] {
                let (kept, preview) = apply_import(&current, imported, mode, true);
                assert!(!preview.has_settings);
                assert_eq!(kept.settings, current.settings);
            }

            let (reset, preview) = apply_import(&current, &explicit, mode, true);
            assert!(preview.has_settings);
            assert_eq!(reset.settings, Settings::default());
        }
    }

    #[test]
    fn prune_uses_session_timestamps_and_preserves_the_boundary() {
        let mut store = sample_store();
        let cutoff = SECONDS_PER_DAY;
        store.endpoints.insert(
            EndpointId::from("speakers"),
            endpoint(&[
                ("old.exe", session(0.4, cutoff - 1)),
                ("boundary.exe", session(0.4, cutoff)),
                ("recent.exe", session(0.4, cutoff + 1)),
                ("future.exe", session(0.4, 3 * SECONDS_PER_DAY)),
            ]),
        );
        let (pruned, removed) = prune_stale(&store, 2 * SECONDS_PER_DAY, 1);
        assert_eq!(removed, 1);
        let mut expected = store.clone();
        expected
            .endpoints
            .get_mut("speakers")
            .unwrap()
            .sessions
            .remove("old.exe");
        assert_eq!(pruned, expected);
    }

    fn rules(endpoint: Option<&str>, clear_pending: bool) -> AppRules {
        AppRules {
            preferred_endpoint: endpoint.map(EndpointId::from),
            clear_pending,
        }
    }

    #[test]
    fn locks_and_preferred_outputs_round_trip() {
        let mut store = sample_store();
        store
            .endpoints
            .get_mut("speakers")
            .unwrap()
            .sessions
            .get_mut("music.exe")
            .unwrap()
            .locked = true;
        store.apps.insert(
            ProcessKey::from("music.exe"),
            rules(Some("speakers"), false),
        );
        let export = export_document(&store, true, 1);
        assert_eq!(parse_import(&export).unwrap(), store);

        let apps_only = parse_import(r#"{"apps":{"music.exe":{"preferred_endpoint":"x"}}}"#);
        assert_eq!(
            apps_only.unwrap().apps[&ProcessKey::from("music.exe")],
            rules(Some("x"), false)
        );
    }

    #[test]
    fn imported_preferences_follow_the_mode_and_keep_releases() {
        let mut current = sample_store();
        current.apps = HashMap::from([
            (ProcessKey::from("kept.exe"), rules(Some("speakers"), false)),
            (ProcessKey::from("pending.exe"), rules(None, true)),
            (
                ProcessKey::from("moved.exe"),
                rules(Some("speakers"), false),
            ),
        ]);
        let mut imported = sample_store();
        imported.apps = HashMap::from([
            (ProcessKey::from("moved.exe"), rules(Some("headset"), true)),
            (ProcessKey::from("new.exe"), rules(Some("headset"), false)),
            (ProcessKey::from("released.exe"), rules(None, true)),
        ]);

        let (merged, _) = apply_import(&current, &imported, MergeMode::Merge, false);
        assert_eq!(
            merged.apps,
            HashMap::from([
                (ProcessKey::from("kept.exe"), rules(Some("speakers"), false)),
                (ProcessKey::from("pending.exe"), rules(None, true)),
                (ProcessKey::from("moved.exe"), rules(Some("headset"), false)),
                (ProcessKey::from("new.exe"), rules(Some("headset"), false)),
            ]),
            "a release Resonance knows nothing of here is not merged"
        );

        let (replaced, _) = apply_import(&current, &imported, MergeMode::Replace, false);
        assert_eq!(
            replaced.apps,
            HashMap::from([
                (ProcessKey::from("kept.exe"), rules(None, true)),
                (ProcessKey::from("pending.exe"), rules(None, true)),
                (ProcessKey::from("moved.exe"), rules(Some("headset"), false)),
                (ProcessKey::from("new.exe"), rules(Some("headset"), false)),
                (ProcessKey::from("released.exe"), rules(None, true)),
            ])
        );

        // A release pending in the file does not undo a preference kept here.
        let mut release = sample_store();
        release.apps = HashMap::from([(ProcessKey::from("kept.exe"), rules(None, true))]);
        let (merged, _) = apply_import(&current, &release, MergeMode::Merge, false);
        assert_eq!(
            merged.apps[&ProcessKey::from("kept.exe")],
            rules(Some("speakers"), false)
        );
    }

    /// A release from another machine must not clear an output chosen in
    /// Windows for an application Resonance does not route here; restoring
    /// with Replace after the local profiles were lost still carries it.
    #[test]
    fn a_foreign_release_never_clears_a_local_windows_route() {
        let current = sample_store();
        let mut imported = sample_store();
        imported.apps = HashMap::from([(ProcessKey::from("game.exe"), rules(None, true))]);

        let (merged, _) = apply_import(&current, &imported, MergeMode::Merge, false);
        assert!(merged.apps.is_empty());

        let (restored, _) = apply_import(&current, &imported, MergeMode::Replace, false);
        assert_eq!(
            restored.apps,
            HashMap::from([(ProcessKey::from("game.exe"), rules(None, true))])
        );

        // A release for an application Resonance routes here is merged.
        let mut routed = sample_store();
        routed.apps = HashMap::from([(ProcessKey::from("game.exe"), rules(None, true))]);
        let (merged, _) = apply_import(&routed, &imported, MergeMode::Merge, false);
        assert_eq!(
            merged.apps[&ProcessKey::from("game.exe")],
            rules(None, true)
        );
    }

    #[test]
    fn blank_keys_are_neither_kept_nor_content() {
        for document in [
            r#"{"endpoints":{"s":{"sessions":{"":{"volume":0.5}}}}}"#,
            r#"{"endpoints":{"s":{"sessions":{"   ":{"volume":0.5}}}}}"#,
            r#"{"apps":{"  ":{"preferred_endpoint":"s"}}}"#,
        ] {
            assert_eq!(
                parse_import(document),
                Err(ImportError::Empty),
                "{document}"
            );
        }
        let kept = parse_import(
            r#"{"endpoints":{"s":{"sessions":{" ":{"volume":0.5},"a.exe":{"volume":0.5}}}}}"#,
        )
        .unwrap();
        assert_eq!(kept.endpoints["s"].sessions.len(), 1);
    }

    /// Export and import agree on what counts as content, and the device
    /// shortcut limit only applies when the settings are exported.
    #[test]
    fn export_and_import_agree_on_content_and_limits() {
        let mut devices_only = ProfileStore::default();
        devices_only
            .endpoints
            .insert(EndpointId::from("speakers"), endpoint(&[]));
        assert!(!has_content(&devices_only, false));
        assert!(has_content(&devices_only, true));
        assert_eq!(
            parse_import(&export_document(&devices_only, false, 1)),
            Err(ImportError::Empty)
        );
        assert!(parse_import(&export_document(&devices_only, true, 1)).is_ok());

        let mut bound = sample_store();
        bound.settings.device_hotkeys = (0..=MAX_IMPORT_ENDPOINTS)
            .map(|i| resonance_core::messages::DeviceHotkey {
                endpoint_id: EndpointId::from(format!("d{i}")),
                hotkey: resonance_core::messages::HotkeyConfig::default(),
            })
            .collect();
        assert!(fits_import_limits(&bound, false));
        assert!(!fits_import_limits(&bound, true));
    }

    /// A store with a remembered microphone beside the speakers.
    fn store_with_microphone() -> ProfileStore {
        let mut store = sample_store();
        let mut microphone = endpoint(&[]);
        microphone.friendly_name = "Microphone".into();
        microphone.flow = DataFlow::Capture;
        store
            .endpoints
            .insert(EndpointId::from("microphone"), microphone);
        store
    }

    /// An export holds the playback devices only, so the release before
    /// recording devices reads it the same; a microphone stays on this
    /// machine.
    #[test]
    fn an_export_leaves_recording_devices_out() {
        let store = store_with_microphone();
        let export = export_document(&store, true, 1);
        let value: Value = serde_json::from_str(&export).unwrap();
        assert_eq!(value["version"], 1);
        let endpoints = value["store"]["endpoints"].as_object().unwrap();
        assert_eq!(endpoints.len(), 1);
        assert_eq!(endpoints["speakers"]["flow"], "render");
        assert!(value["store"].get("capture_endpoints").is_none());

        let imported = parse_import(&export).unwrap();
        assert_eq!(imported.endpoints, sample_store().endpoints);
    }

    /// Whatever a document says of a device under `endpoints`, it is read
    /// as a playback device; the recording devices of a backup are left out.
    #[test]
    fn every_imported_device_is_a_playback_device() {
        for document in [
            r#"{"endpoints":{"mic":{"flow":"capture","sessions":{"a.exe":{"volume":0.5}}}}}"#,
            r#"{"schema_version":3,"endpoints":{"mic":{"flow":"capture","sessions":{"a.exe":{"volume":0.5}}}}}"#,
            r#"{"schema_version":2,"endpoints":{"mic":{"flow":7,"sessions":{"a.exe":{"volume":0.5}}}}}"#,
        ] {
            let imported = parse_import(document).unwrap();
            assert_eq!(
                imported.endpoints["mic"].flow,
                DataFlow::Render,
                "{document}"
            );
        }

        let backup = serde_json::to_string(&store_with_microphone()).unwrap();
        assert!(backup.contains("capture_endpoints"));
        let imported = parse_import(&backup).unwrap();
        assert!(!imported.endpoints.contains_key("microphone"));
        assert_eq!(imported.endpoints, sample_store().endpoints);
    }

    /// A store of a newer schema than this build knows is refused before a
    /// Replace could take what little of it was understood for the whole.
    #[test]
    fn a_backup_of_a_newer_schema_is_refused() {
        let newer = format!(
            r#"{{"schema_version":{},"settings":{{"autostart":true}},"endpoints":{{"s":{{"levels":[0.5]}}}}}}"#,
            SCHEMA_VERSION + 1
        );
        assert_eq!(
            parse_import(&newer),
            Err(ImportError::UnsupportedVersion(SCHEMA_VERSION + 1))
        );
        let wrapped = format!(r#"{{"format":"resonance-profiles","version":1,"store":{newer}}}"#);
        assert_eq!(
            parse_import(&wrapped),
            Err(ImportError::UnsupportedVersion(SCHEMA_VERSION + 1))
        );
        let current =
            format!(r#"{{"schema_version":{SCHEMA_VERSION},"settings":{{"autostart":true}}}}"#);
        assert!(parse_import(&current).is_ok());
    }

    /// A version or schema that is there but cannot be read (a fraction, a
    /// sign, a number past what a version can be, text, a flag) is a
    /// version this build does not know, never one that is absent: a
    /// Replace with whatever else could be read would erase the levels here.
    #[test]
    fn an_unreadable_version_or_schema_is_refused() {
        let unreadable = Err(ImportError::UnsupportedVersion(UNREADABLE_VERSION));
        for bad in ["4294967296", "-1", "2.5", r#""3""#, "false", "[]", "{}"] {
            let bare = format!(
                r#"{{"schema_version":{bad},"settings":{{"autostart":true}},"endpoints":{{}}}}"#
            );
            assert_eq!(parse_import(&bare), unreadable, "schema {bad}");
            let export = format!(
                r#"{{"format":"resonance-profiles","version":{bad},"store":{{"settings":{{}}}}}}"#
            );
            assert_eq!(parse_import(&export), unreadable, "version {bad}");
        }
        // Absent or null is no version at all: a bare backup still reads.
        for absent in ["", r#""schema_version":null,"#] {
            let bare = format!(r#"{{{absent}"settings":{{"autostart":true}}}}"#);
            assert!(parse_import(&bare).is_ok(), "{bare}");
        }
        assert_eq!(
            parse_import(r#"{"format":"resonance-profiles","version":null,"store":{}}"#),
            Err(ImportError::WrongFormat)
        );
    }

    /// The export limits count what an export carries: a remembered
    /// microphone does not push a full set of outputs over them.
    #[test]
    fn microphones_do_not_count_against_the_export_limits() {
        let mut store = ProfileStore::default();
        for i in 0..MAX_IMPORT_ENDPOINTS {
            store
                .endpoints
                .insert(EndpointId::from(format!("out{i}")), endpoint(&[]));
        }
        assert!(fits_import_limits(&store, false));
        let mut microphone = endpoint(&[]);
        microphone.flow = DataFlow::Capture;
        store
            .endpoints
            .insert(EndpointId::from("microphone"), microphone);
        assert!(fits_import_limits(&store, false));
        store
            .endpoints
            .insert(EndpointId::from("one-more"), endpoint(&[]));
        assert!(!fits_import_limits(&store, false));
    }

    /// A device this machine knows only live as a recording device (no
    /// profile here yet) gets no level from a file and is not stored as an
    /// output; the levels of other devices still are.
    #[test]
    fn a_live_microphone_gets_no_level_from_an_import() {
        let imported = parse_import(
            r#"{"endpoints":{"mic":{"sessions":{"obs64.exe":{"volume":0.2}}},"speakers":{"sessions":{"b.exe":{"volume":0.6}}}}}"#,
        )
        .unwrap();
        let recording: HashSet<EndpointId> = [EndpointId::from("mic")].into_iter().collect();
        for mode in [MergeMode::Merge, MergeMode::Replace] {
            let (result, preview) =
                apply_import_with(&sample_store(), &imported, mode, false, &recording);
            assert!(!result.endpoints.contains_key("mic"), "{mode:?}");
            assert_eq!(preview.endpoints, 1, "{mode:?}");
            assert_eq!(preview.entries, 1, "{mode:?}");
            assert!(brings_content(&preview, &imported));
        }

        // A file whose only level is a microphone's brings nothing.
        let only_mic =
            parse_import(r#"{"endpoints":{"mic":{"sessions":{"obs64.exe":{"volume":0.2}}}}}"#)
                .unwrap();
        let (_, preview) = apply_import_with(
            &sample_store(),
            &only_mic,
            MergeMode::Replace,
            false,
            &recording,
        );
        assert!(!brings_content(&preview, &only_mic));
    }

    /// A Replace keeps the microphones remembered here, and no import puts
    /// a level on one, even under the same id.
    #[test]
    fn an_import_never_puts_a_level_on_a_microphone() {
        let current = store_with_microphone();
        let imported = parse_import(
            r#"{"endpoints":{"microphone":{"sessions":{"a.exe":{"volume":0.3}}},"speakers":{"sessions":{"b.exe":{"volume":0.6}}}}}"#,
        )
        .unwrap();
        for mode in [MergeMode::Merge, MergeMode::Replace] {
            let (result, preview) = apply_import(&current, &imported, mode, false);
            let microphone = &result.endpoints["microphone"];
            assert_eq!(microphone.flow, DataFlow::Capture, "{mode:?}");
            assert!(microphone.sessions.is_empty(), "{mode:?}");
            assert_eq!(preview.entries, 1, "{mode:?}");
            assert!(result.endpoints["speakers"].sessions.contains_key("b.exe"));
        }
    }

    #[test]
    fn prune_keeps_entries_without_timestamps() {
        let store =
            parse_import(r#"{"endpoints":{"speakers":{"sessions":{"music.exe":{"volume":0.4}}}}}"#)
                .unwrap();
        assert_eq!(prune_stale(&store, u64::MAX, 1), (store, 0));
    }
}
