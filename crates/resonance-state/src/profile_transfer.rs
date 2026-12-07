//! Profile export, import, and pruning without I/O.

use crate::store::{AppRules, EndpointProfile, ProfileStore, Settings};
use resonance_core::messages::{EndpointId, ProcessKey, MAX_DOCUMENT_BYTES};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, UNIX_EPOCH};

pub const EXPORT_FORMAT: &str = "resonance-profiles";
/// The export version this build writes.
///
/// 2: each device carries its flow, since recording devices have levels
/// too. A version 1 document only ever held playback devices; it is still
/// read, each of its devices as one. A build that only knows version 1
/// refuses a version 2 document rather than take its microphones for
/// outputs.
pub const EXPORT_VERSION: u32 = 2;
/// The oldest export version this build reads.
pub const OLDEST_EXPORT_VERSION: u32 = 1;
/// The first export version, and the first store schema version, whose
/// devices carry their flow.
const FLOW_EXPORT_VERSION: u32 = 2;
const FLOW_SCHEMA_VERSION: u32 = 3;

/// Most devices a document may hold; also bounds its device shortcuts.
pub const MAX_IMPORT_ENDPOINTS: usize = 1_000;
/// Most saved entries, over all devices, a document may hold.
pub const MAX_IMPORT_ENTRIES: usize = 10_000;
/// Most application rules a document may hold.
pub const MAX_IMPORT_APPS: usize = 10_000;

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
    endpoints: &'a HashMap<EndpointId, EndpointProfile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    settings: Option<&'a Settings>,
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
            endpoints: &store.endpoints,
            settings: include_settings.then_some(&store.settings),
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
/// A device's flow is read from a document that writes it (an export of
/// version 2 or later, a backup of schema 3 or later, or a backup that does
/// not say); in an older one every device is a playback device, which is all
/// those versions ever stored.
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
    let value: Value = serde_json::from_str(text).map_err(|_| ImportError::NotJson)?;
    let root = value.as_object().ok_or(ImportError::WrongFormat)?;
    let (document, playback_only) = if root.contains_key("format")
        || (root.contains_key("version") && root.contains_key("store"))
    {
        if root.get("format").and_then(Value::as_str) != Some(EXPORT_FORMAT) {
            return Err(ImportError::WrongFormat);
        }
        let version = root
            .get("version")
            .and_then(read_u32)
            .ok_or(ImportError::WrongFormat)?;
        if !(OLDEST_EXPORT_VERSION..=EXPORT_VERSION).contains(&version) {
            return Err(ImportError::UnsupportedVersion(version));
        }
        let store = root
            .get("store")
            .and_then(Value::as_object)
            .ok_or(ImportError::WrongFormat)?;
        (store, version < FLOW_EXPORT_VERSION)
    } else {
        let schema = root.get("schema_version").and_then(read_u32);
        (
            root,
            schema.is_some_and(|schema| schema < FLOW_SCHEMA_VERSION),
        )
    };

    check_limits(document)?;
    let endpoints: Map<String, Value> = document
        .get("endpoints")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(id, endpoint)| {
            Some((id.clone(), normalize_endpoint(endpoint, playback_only)?))
        })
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
        let version = document.get("schema_version").and_then(read_u32);
        persisted_schema_version(version.unwrap_or(WITHOUT_SETTINGS))
    } else {
        WITHOUT_SETTINGS
    };
    let store: ProfileStore = serde_json::from_value(json!({
        "schema_version": schema_version,
        "endpoints": endpoints,
        "settings": settings,
        "apps": apps,
    }))
    .map_err(|_| ImportError::WrongFormat)?;
    // Judged after the lenient reading, so a record it dropped is no reason
    // to accept the document.
    if !has_content(&store, settings.is_some()) {
        return Err(ImportError::Empty);
    }
    Ok(store)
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

// Bounds what a document may hold before any of it is expanded.
fn check_limits(document: &Map<String, Value>) -> Result<(), ImportError> {
    let endpoints = document.get("endpoints").and_then(Value::as_object);
    let entries: usize = endpoints
        .into_iter()
        .flat_map(|endpoints| endpoints.values())
        .filter_map(|endpoint| endpoint.get("sessions").and_then(Value::as_object))
        .map(Map::len)
        .sum();
    let apps = document
        .get("apps")
        .and_then(Value::as_object)
        .map_or(0, Map::len);
    let device_hotkeys = document
        .get("settings")
        .and_then(|settings| settings.get("device_hotkeys"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let too_large = endpoints.map_or(0, Map::len) > MAX_IMPORT_ENDPOINTS
        || entries > MAX_IMPORT_ENTRIES
        || apps > MAX_IMPORT_APPS
        || device_hotkeys > MAX_IMPORT_ENDPOINTS;
    if too_large {
        Err(ImportError::TooLarge)
    } else {
        Ok(())
    }
}

/// Whether `store` fits the limits [`parse_import`] enforces, so an export of
/// it can be imported again. Device shortcuts count only when the settings
/// are exported with it.
pub fn fits_import_limits(store: &ProfileStore, with_settings: bool) -> bool {
    let entries: usize = store
        .endpoints
        .values()
        .map(|profile| profile.sessions.len())
        .sum();
    store.endpoints.len() <= MAX_IMPORT_ENDPOINTS
        && entries <= MAX_IMPORT_ENTRIES
        && store.apps.len() <= MAX_IMPORT_APPS
        && (!with_settings || store.settings.device_hotkeys.len() <= MAX_IMPORT_ENDPOINTS)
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

// Fill fields required by the store's deserializer while keeping valid
// siblings. An endpoint that is not an object is skipped. Its flow is kept
// unless the document predates flows; the store reads anything but
// "capture" as playback.
fn normalize_endpoint(endpoint: &Value, playback_only: bool) -> Option<Value> {
    let endpoint = endpoint.as_object()?;
    let sessions: Map<String, Value> = endpoint
        .get("sessions")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(process, _)| is_program(process))
        .filter_map(|(process, entry)| Some((process.clone(), normalize_session(entry)?)))
        .collect();
    let flow = if playback_only {
        &Value::Null
    } else {
        endpoint.get("flow").unwrap_or(&Value::Null)
    };
    Some(json!({
        "friendly_name": endpoint.get("friendly_name").and_then(Value::as_str).unwrap_or_default(),
        "flow": flow,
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
    let has_settings = imported.schema_version != WITHOUT_SETTINGS;
    let mut result = ProfileStore {
        schema_version: persisted_schema_version(current.schema_version),
        endpoints: match mode {
            MergeMode::Merge => current.endpoints.clone(),
            MergeMode::Replace => HashMap::new(),
        },
        settings: if import_settings && has_settings {
            imported.settings.clone()
        } else {
            current.settings.clone()
        },
        apps: import_apps(&current.apps, &imported.apps, mode),
    };
    let mut preview = ImportPreview {
        endpoints: imported.endpoints.len(),
        entries: 0,
        has_settings,
        new_entries: 0,
        replaced_entries: 0,
    };

    for (id, source) in &imported.endpoints {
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
    use crate::store::SessionEntry;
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
            parse_import(r#"{"format":"resonance-profiles","version":3,"store":{}}"#),
            Err(ImportError::UnsupportedVersion(3))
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
                "schema_version": false,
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

    /// A store with a microphone beside the speakers.
    fn store_with_microphone() -> ProfileStore {
        let mut store = sample_store();
        let mut microphone = endpoint(&[("discord.exe", session(0.6, 30))]);
        microphone.friendly_name = "Microphone".into();
        microphone.flow = DataFlow::Capture;
        store
            .endpoints
            .insert(EndpointId::from("microphone"), microphone);
        store
    }

    /// An export says which devices record, and reads back the same.
    #[test]
    fn an_export_carries_each_devices_flow() {
        let store = store_with_microphone();
        let export = export_document(&store, true, 1);
        let value: Value = serde_json::from_str(&export).unwrap();
        assert_eq!(value["version"], 2);
        assert_eq!(value["store"]["endpoints"]["microphone"]["flow"], "capture");
        assert_eq!(value["store"]["endpoints"]["speakers"]["flow"], "render");

        let imported = parse_import(&export).unwrap();
        assert_eq!(imported, store);
        assert_eq!(imported.endpoints["microphone"].flow, DataFlow::Capture);
    }

    /// A version 1 export (and a backup older than schema 3) is still
    /// read; it only ever held playback devices, so a flow found in one is
    /// not trusted.
    #[test]
    fn an_older_document_is_read_as_playback_devices() {
        let version_1 = r#"{
            "format": "resonance-profiles",
            "version": 1,
            "exported_at": 1726000000,
            "store": {
                "schema_version": 2,
                "endpoints": {
                    "speakers": {
                        "friendly_name": "Speakers",
                        "last_seen": { "secs": 1, "nanos": 0 },
                        "sessions": { "music.exe": { "volume": 0.4, "muted": false,
                            "updated_at": { "secs": 12, "nanos": 0 }, "locked": false } }
                    },
                    "odd": {
                        "friendly_name": "Odd",
                        "flow": "capture",
                        "last_seen": { "secs": 1, "nanos": 0 },
                        "sessions": { "a.exe": { "volume": 0.5 } }
                    }
                },
                "apps": {}
            }
        }"#;
        let imported = parse_import(version_1).unwrap();
        assert_eq!(imported.endpoints.len(), 2);
        assert!(imported
            .endpoints
            .values()
            .all(|profile| profile.flow == DataFlow::Render));
        assert_eq!(
            imported.endpoints["speakers"].sessions["music.exe"],
            session(0.4, 12)
        );

        let backup = |schema: u32| {
            format!(
                r#"{{ "schema_version": {schema}, "endpoints": {{ "mic": {{ "flow": "capture",
                    "sessions": {{ "a.exe": {{ "volume": 0.5 }} }} }} }} }}"#
            )
        };
        let old = parse_import(&backup(2)).unwrap();
        assert_eq!(old.endpoints["mic"].flow, DataFlow::Render);
        let current = parse_import(&backup(3)).unwrap();
        assert_eq!(current.endpoints["mic"].flow, DataFlow::Capture);
        let unversioned = parse_import(
            r#"{"endpoints":{"mic":{"flow":"capture","sessions":{"a.exe":{"volume":0.5}}}}}"#,
        )
        .unwrap();
        assert_eq!(unversioned.endpoints["mic"].flow, DataFlow::Capture);
        let damaged =
            parse_import(r#"{"endpoints":{"mic":{"flow":7,"sessions":{"a.exe":{"volume":0.5}}}}}"#)
                .unwrap();
        assert_eq!(damaged.endpoints["mic"].flow, DataFlow::Render);
    }

    /// A device new to this machine takes the file's flow; one it already
    /// knows keeps its own, with the rest of its metadata.
    #[test]
    fn an_import_keeps_the_flow_of_known_devices() {
        let imported = store_with_microphone();
        let (merged, preview) = apply_import(&sample_store(), &imported, MergeMode::Merge, false);
        assert_eq!(merged.endpoints["microphone"].flow, DataFlow::Capture);
        assert_eq!(merged.endpoints["speakers"].flow, DataFlow::Render);
        assert_eq!(preview.endpoints, 2);
        assert_eq!(preview.new_entries, 1);

        let (replaced, _) = apply_import(&sample_store(), &imported, MergeMode::Replace, false);
        assert_eq!(replaced.endpoints["microphone"].flow, DataFlow::Capture);

        // A microphone level never lands on the output of the same name.
        assert_eq!(merged.endpoints["speakers"].sessions.len(), 1);
        assert!(!merged.endpoints["speakers"]
            .sessions
            .contains_key("discord.exe"));
    }

    #[test]
    fn prune_keeps_entries_without_timestamps() {
        let store =
            parse_import(r#"{"endpoints":{"speakers":{"sessions":{"music.exe":{"volume":0.4}}}}}"#)
                .unwrap();
        assert_eq!(prune_stale(&store, u64::MAX, 1), (store, 0));
    }
}
