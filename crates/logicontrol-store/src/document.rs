// SPDX-License-Identifier: GPL-3.0-or-later

//! `profiles.v1.json`: the in-memory document, its tolerant reader, the
//! legacy load-time validation and the byte-compatible writer.
//!
//! The reader mirrors what the legacy broker's System.Text.Json "Web"
//! deserialisation of its private `ProfileDocument` classes accepted:
//! case-insensitive names, unknown properties ignored, numbers also from
//! strings, and for an absent property the value the C# class initialiser
//! set (`schemaVersion` 1, collections empty, settings
//! `WheelTuningSettings.Default`, strings empty, other value types zero). An
//! absent field *inside* a settings object is zero/false, because that record
//! struct is built through its constructor.

use crate::json::{
    self, IndentedWriter, ReadError, ReadResult, property, read_bool, read_guid, read_i32,
    read_optional_timestamp, read_string_or_null, read_timestamp, read_u16,
};
use crate::path::{MAX_EXECUTABLE_PATH_UNITS, normalize_executable_path};
use crate::text::{dotnet_trim, eq_ordinal_ignore_case, is_blank, utf16_len};
use logicontrol_protocol::catalog::{definition, validate_tuning};
use logicontrol_protocol::control::WheelTuningSettings;
use logicontrol_protocol::model::WheelModel;
use serde_json::{Map, Value};
use time::OffsetDateTime;
use uuid::Uuid;

/// The only schema version this store reads and writes.
pub const SCHEMA_VERSION: i32 = 1;
/// Most wheel configurations in one store.
pub const MAX_WHEELS: usize = 64;
/// Most game profiles per wheel configuration.
pub const MAX_PROFILES_PER_WHEEL: usize = 256;
/// Most remembered recent applications.
pub const MAX_RECENT_APPLICATIONS: usize = 50;
/// Most alias hashes remembered per wheel configuration.
pub const MAX_ALIAS_HASHES: usize = 64;
/// Largest store file accepted, in bytes.
pub const MAX_STORE_BYTES: u64 = 4 * 1024 * 1024;
/// Longest profile or wheel name, in UTF-16 code units (after trimming).
pub const MAX_NAME_UNITS: usize = 128;
/// Longest product name or publisher, in UTF-16 code units (after trimming).
pub const MAX_PRODUCT_UNITS: usize = 256;
/// Length of one alias hash (upper-case hex SHA-256).
pub const ALIAS_HASH_LEN: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Document {
    pub wheels: Vec<WheelRecord>,
    pub recent_applications: Vec<RecentRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WheelRecord {
    pub configuration_id: Uuid,
    pub model: WheelModel,
    pub version_number: u16,
    pub display_name: String,
    pub alias_hashes: Vec<String>,
    pub default_settings: WheelTuningSettings,
    pub profiles: Vec<ProfileRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileRecord {
    pub id: Uuid,
    pub name: String,
    pub executable_path: String,
    pub product_name: String,
    pub publisher: String,
    pub settings: WheelTuningSettings,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
    pub last_used_at: Option<OffsetDateTime>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentRecord {
    pub executable_path: String,
    pub product_name: String,
    pub publisher: String,
    pub last_seen_at: OffsetDateTime,
}

/// Why a file could not be loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadError {
    /// Not JSON, wrong shape, or a value of the wrong type.
    Corrupt(String),
    /// Larger than [`MAX_STORE_BYTES`].
    TooLarge(u64),
    /// `schemaVersion` is not 1.
    UnsupportedSchema(i64),
    /// Well-formed but rejected by the legacy load-time validation.
    Invalid(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::Corrupt(detail) => {
                write!(f, "the file is not a valid profile store ({detail})")
            }
            LoadError::TooLarge(size) => write!(
                f,
                "the file is {size} bytes, larger than the {MAX_STORE_BYTES}-byte limit"
            ),
            LoadError::UnsupportedSchema(version) => {
                write!(f, "profile schema {version} is not supported")
            }
            LoadError::Invalid(detail) => write!(f, "the file failed validation ({detail})"),
        }
    }
}

impl From<ReadError> for LoadError {
    fn from(error: ReadError) -> Self {
        LoadError::Corrupt(error.0)
    }
}

/// Parses and validates file bytes.
pub fn load_bytes(bytes: &[u8]) -> Result<Document, LoadError> {
    if bytes.len() as u64 > MAX_STORE_BYTES {
        return Err(LoadError::TooLarge(bytes.len() as u64));
    }
    let root = json::parse_bytes(bytes)?;
    let Value::Object(root) = root else {
        // `null` deserialised to a null document, which the legacy loader
        // treated like an unreadable file; any other token was a JsonException.
        return Err(LoadError::Corrupt("the root is not an object".into()));
    };
    // Checked before the rest of the shape so that a newer schema with a
    // different layout is reported as unsupported rather than corrupt.
    if let Some(version) = property(&root, "schemaVersion")
        && let Ok(version) = json::read_i64_value(version, "schemaVersion")
        && version != i64::from(SCHEMA_VERSION)
    {
        return Err(LoadError::UnsupportedSchema(version));
    }
    let document = read_document(&root)?;
    validate(&document)?;
    Ok(document.into_document())
}

/// The document as read, before validation; `None` marks an explicit JSON
/// `null` that the legacy validation rejects.
struct RawDocument {
    wheels: Option<Vec<Option<RawWheel>>>,
    recent: Option<Vec<Option<RawRecent>>>,
}

struct RawWheel {
    configuration_id: Uuid,
    model: i32,
    version_number: u16,
    display_name: Option<String>,
    alias_hashes: Option<Vec<Option<String>>>,
    default_settings: WheelTuningSettings,
    profiles: Option<Vec<Option<RawProfile>>>,
}

struct RawProfile {
    id: Uuid,
    name: Option<String>,
    executable_path: Option<String>,
    product_name: Option<String>,
    publisher: Option<String>,
    settings: WheelTuningSettings,
    created_at: OffsetDateTime,
    updated_at: OffsetDateTime,
    last_used_at: Option<OffsetDateTime>,
}

struct RawRecent {
    executable_path: Option<String>,
    product_name: Option<String>,
    publisher: Option<String>,
    last_seen_at: OffsetDateTime,
}

fn object<'a>(value: &'a Value, what: &str) -> ReadResult<&'a Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| ReadError::new(format!("{what} is not an object")))
}

/// Reads an array property: absent → `Some(empty)`, `null` → `None`.
fn read_list<T>(
    parent: &Map<String, Value>,
    name: &str,
    mut item: impl FnMut(&Value) -> ReadResult<T>,
) -> ReadResult<Option<Vec<Option<T>>>> {
    match property(parent, name) {
        None => Ok(Some(Vec::new())),
        Some(Value::Null) => Ok(None),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| match value {
                Value::Null => Ok(None),
                other => item(other).map(Some),
            })
            .collect::<ReadResult<Vec<_>>>()
            .map(Some),
        Some(_) => Err(ReadError::new(format!("{name} is not an array"))),
    }
}

fn read_with<T>(
    parent: &Map<String, Value>,
    name: &str,
    absent: T,
    read: impl FnOnce(&Value, &str) -> ReadResult<T>,
) -> ReadResult<T> {
    match property(parent, name) {
        None => Ok(absent),
        Some(value) => read(value, name),
    }
}

fn read_document(root: &Map<String, Value>) -> ReadResult<RawDocument> {
    Ok(RawDocument {
        wheels: read_list(root, "wheels", read_wheel)?,
        recent: read_list(root, "recentApplications", read_recent)?,
    })
}

fn read_settings(value: &Value, what: &str) -> ReadResult<WheelTuningSettings> {
    let settings = object(value, what)?;
    let int = |name: &str| read_with(settings, name, 0, read_i32);
    Ok(WheelTuningSettings {
        range_degrees: int("rangeDegrees")?,
        master_percent: int("masterPercent")?,
        periodic_percent: int("periodicPercent")?,
        spring_percent: int("springPercent")?,
        damper_percent: int("damperPercent")?,
        friction_percent: int("frictionPercent")?,
        idle_autocenter_percent: int("idleAutocenterPercent")?,
        soft_stop_enabled: read_with(settings, "softStopEnabled", false, read_bool)?,
        soft_stop_percent: int("softStopPercent")?,
    })
}

fn read_wheel(value: &Value) -> ReadResult<RawWheel> {
    let wheel = object(value, "wheel")?;
    Ok(RawWheel {
        configuration_id: read_with(wheel, "configurationId", Uuid::nil(), read_guid)?,
        model: read_with(wheel, "model", 0, read_i32)?,
        version_number: read_with(wheel, "versionNumber", 0, read_u16)?,
        display_name: read_with(
            wheel,
            "displayName",
            Some(String::new()),
            read_string_or_null,
        )?,
        // `read_list` maps a JSON null element to `None` before calling this.
        alias_hashes: read_list(wheel, "aliasHashes", |v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| ReadError::new("aliasHashes element is not a string"))
        })?,
        default_settings: read_with(
            wheel,
            "defaultSettings",
            WheelTuningSettings::DEFAULT,
            read_settings,
        )?,
        profiles: read_list(wheel, "profiles", read_profile)?,
    })
}

fn read_profile(value: &Value) -> ReadResult<RawProfile> {
    let profile = object(value, "profile")?;
    let text = |name: &str| read_with(profile, name, Some(String::new()), read_string_or_null);
    Ok(RawProfile {
        id: read_with(profile, "id", Uuid::nil(), read_guid)?,
        name: text("name")?,
        executable_path: text("executablePath")?,
        product_name: text("productName")?,
        publisher: text("publisher")?,
        settings: read_with(
            profile,
            "settings",
            WheelTuningSettings::DEFAULT,
            read_settings,
        )?,
        created_at: read_with(
            profile,
            "createdAt",
            json::dotnet_min_timestamp(),
            read_timestamp,
        )?,
        updated_at: read_with(
            profile,
            "updatedAt",
            json::dotnet_min_timestamp(),
            read_timestamp,
        )?,
        last_used_at: read_with(profile, "lastUsedAt", None, read_optional_timestamp)?,
    })
}

fn read_recent(value: &Value) -> ReadResult<RawRecent> {
    let recent = object(value, "recentApplication")?;
    let text = |name: &str| read_with(recent, name, Some(String::new()), read_string_or_null);
    Ok(RawRecent {
        executable_path: text("executablePath")?,
        product_name: text("productName")?,
        publisher: text("publisher")?,
        last_seen_at: read_with(
            recent,
            "lastSeenAt",
            json::dotnet_min_timestamp(),
            read_timestamp,
        )?,
    })
}

fn invalid(detail: impl Into<String>) -> LoadError {
    LoadError::Invalid(detail.into())
}

/// Text that legacy `RequiredBounded` accepts: present, not blank, trimmed
/// length within `max_units`.
fn required_bounded(value: Option<&str>, max_units: usize) -> bool {
    matches!(value, Some(text) if !is_blank(text) && utf16_len(dotnet_trim(text)) <= max_units)
}

/// Text that legacy `Bounded` accepts: absent, or trimmed length within `max_units`.
fn bounded(value: Option<&str>, max_units: usize) -> bool {
    value.is_none_or(|text| utf16_len(dotnet_trim(text)) <= max_units)
}

/// The legacy `IsValidDocument` rules. Every violation rejects the whole file;
/// the legacy store never dropped individual entries at load time.
fn validate(document: &RawDocument) -> Result<(), LoadError> {
    let wheels = document
        .wheels
        .as_ref()
        .ok_or_else(|| invalid("wheels is null"))?;
    let recent = document
        .recent
        .as_ref()
        .ok_or_else(|| invalid("recentApplications is null"))?;
    if wheels.len() > MAX_WHEELS {
        return Err(invalid(format!("more than {MAX_WHEELS} wheels")));
    }
    if recent.len() > MAX_RECENT_APPLICATIONS {
        return Err(invalid(format!(
            "more than {MAX_RECENT_APPLICATIONS} recent applications"
        )));
    }
    for (wheel_index, wheel) in wheels.iter().enumerate() {
        // A null element made the legacy validator throw NullReferenceException.
        let wheel = wheel
            .as_ref()
            .ok_or_else(|| invalid(format!("wheel {wheel_index} is null")))?;
        let model = u8::try_from(wheel.model)
            .ok()
            .and_then(WheelModel::from_u8)
            .ok_or_else(|| {
                invalid(format!(
                    "wheel {wheel_index} has unknown model {}",
                    wheel.model
                ))
            })?;
        if wheel.configuration_id.is_nil() {
            return Err(invalid(format!(
                "wheel {wheel_index} has an empty configuration id"
            )));
        }
        let profiles = wheel
            .profiles
            .as_ref()
            .ok_or_else(|| invalid(format!("wheel {wheel_index} profiles is null")))?;
        if profiles.len() > MAX_PROFILES_PER_WHEEL {
            return Err(invalid(format!(
                "wheel {wheel_index} has more than {MAX_PROFILES_PER_WHEEL} profiles"
            )));
        }
        let aliases = wheel
            .alias_hashes
            .as_ref()
            .ok_or_else(|| invalid(format!("wheel {wheel_index} aliasHashes is null")))?;
        if aliases.len() > MAX_ALIAS_HASHES {
            return Err(invalid(format!(
                "wheel {wheel_index} has more than {MAX_ALIAS_HASHES} alias hashes"
            )));
        }
        if aliases.iter().any(|alias| {
            alias
                .as_deref()
                .is_none_or(|a| is_blank(a) || utf16_len(a) != ALIAS_HASH_LEN)
        }) {
            return Err(invalid(format!(
                "wheel {wheel_index} has a malformed alias hash"
            )));
        }
        let wheel_definition = definition(model);
        validate_tuning(&wheel.default_settings, wheel_definition)
            .map_err(|error| invalid(format!("wheel {wheel_index} default settings: {error}")))?;
        for (profile_index, profile) in profiles.iter().enumerate() {
            let at = || format!("wheel {wheel_index} profile {profile_index}");
            let profile = profile
                .as_ref()
                .ok_or_else(|| invalid(format!("{} is null", at())))?;
            if !required_bounded(profile.name.as_deref(), MAX_NAME_UNITS) {
                return Err(invalid(format!("{} has an invalid name", at())));
            }
            let stored = profile.executable_path.as_deref().unwrap_or("");
            let normalized = normalize_executable_path(stored)
                .map_err(|error| invalid(format!("{} executable path: {error}", at())))?;
            if !eq_ordinal_ignore_case(&normalized, stored) {
                return Err(invalid(format!(
                    "{} executable path is not in normalised form",
                    at()
                )));
            }
            if !bounded(profile.product_name.as_deref(), MAX_PRODUCT_UNITS)
                || !bounded(profile.publisher.as_deref(), MAX_PRODUCT_UNITS)
            {
                return Err(invalid(format!("{} has over-long text", at())));
            }
            validate_tuning(&profile.settings, wheel_definition)
                .map_err(|error| invalid(format!("{} settings: {error}", at())))?;
        }
        for (index, profile) in profiles.iter().enumerate() {
            let path = profile
                .as_ref()
                .and_then(|p| p.executable_path.as_deref())
                .unwrap_or("");
            let duplicate = profiles[..index].iter().any(|other| {
                eq_ordinal_ignore_case(
                    other
                        .as_ref()
                        .and_then(|p| p.executable_path.as_deref())
                        .unwrap_or(""),
                    path,
                )
            });
            if duplicate {
                return Err(invalid(format!(
                    "wheel {wheel_index} has two profiles for one executable"
                )));
            }
        }
    }
    for (index, app) in recent.iter().enumerate() {
        let app = app
            .as_ref()
            .ok_or_else(|| invalid(format!("recent application {index} is null")))?;
        let path_ok = matches!(app.executable_path.as_deref(),
            Some(path) if !is_blank(path) && utf16_len(path) <= MAX_EXECUTABLE_PATH_UNITS);
        let product_ok =
            matches!(app.product_name.as_deref(), Some(t) if utf16_len(t) <= MAX_PRODUCT_UNITS);
        let publisher_ok =
            matches!(app.publisher.as_deref(), Some(t) if utf16_len(t) <= MAX_PRODUCT_UNITS);
        if !(path_ok && product_ok && publisher_ok) {
            return Err(invalid(format!("recent application {index} is invalid")));
        }
    }
    Ok(())
}

impl RawDocument {
    /// Converts a validated raw document. Nulls that validation allowed
    /// (wheel display name, profile product name and publisher) become empty.
    fn into_document(self) -> Document {
        let wheels = self
            .wheels
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .map(|wheel| WheelRecord {
                configuration_id: wheel.configuration_id,
                model: u8::try_from(wheel.model)
                    .ok()
                    .and_then(WheelModel::from_u8)
                    .unwrap_or(WheelModel::DrivingForcePro),
                version_number: wheel.version_number,
                display_name: wheel.display_name.unwrap_or_default(),
                alias_hashes: wheel
                    .alias_hashes
                    .unwrap_or_default()
                    .into_iter()
                    .flatten()
                    .collect(),
                default_settings: wheel.default_settings,
                profiles: wheel
                    .profiles
                    .unwrap_or_default()
                    .into_iter()
                    .flatten()
                    .map(|profile| ProfileRecord {
                        id: profile.id,
                        name: profile.name.unwrap_or_default(),
                        executable_path: profile.executable_path.unwrap_or_default(),
                        product_name: profile.product_name.unwrap_or_default(),
                        publisher: profile.publisher.unwrap_or_default(),
                        settings: profile.settings,
                        created_at: profile.created_at,
                        updated_at: profile.updated_at,
                        last_used_at: profile.last_used_at,
                    })
                    .collect(),
            })
            .collect();
        let recent_applications = self
            .recent
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .map(|app| RecentRecord {
                executable_path: app.executable_path.unwrap_or_default(),
                product_name: app.product_name.unwrap_or_default(),
                publisher: app.publisher.unwrap_or_default(),
                last_seen_at: app.last_seen_at,
            })
            .collect();
        Document {
            wheels,
            recent_applications,
        }
    }
}

/// Serialises the document exactly as the legacy `BrokerProfileStore.Save()`
/// did: System.Text.Json Web naming, `WriteIndented` (two spaces), CRLF line
/// endings, no BOM, no trailing newline, legacy property order.
pub fn to_bytes(document: &Document) -> Vec<u8> {
    let mut w = IndentedWriter::new("\r\n");
    w.start_object();
    w.name("schemaVersion").int(i64::from(SCHEMA_VERSION));
    w.name("wheels").start_array();
    for wheel in &document.wheels {
        w.start_object();
        w.name("configurationId")
            .string(&wheel.configuration_id.hyphenated().to_string());
        w.name("model").int(i64::from(wheel.model.as_u8()));
        w.name("versionNumber").int(i64::from(wheel.version_number));
        w.name("displayName").string(&wheel.display_name);
        w.name("aliasHashes").start_array();
        for alias in &wheel.alias_hashes {
            w.string(alias);
        }
        w.end_array();
        w.name("defaultSettings");
        write_settings(&mut w, &wheel.default_settings);
        w.name("profiles").start_array();
        for profile in &wheel.profiles {
            w.start_object();
            w.name("id").string(&profile.id.hyphenated().to_string());
            w.name("name").string(&profile.name);
            w.name("executablePath").string(&profile.executable_path);
            w.name("productName").string(&profile.product_name);
            w.name("publisher").string(&profile.publisher);
            w.name("settings");
            write_settings(&mut w, &profile.settings);
            w.name("createdAt").timestamp(profile.created_at);
            w.name("updatedAt").timestamp(profile.updated_at);
            match profile.last_used_at {
                Some(value) => w.name("lastUsedAt").timestamp(value),
                None => w.name("lastUsedAt").null(),
            };
            w.end_object();
        }
        w.end_array();
        w.end_object();
    }
    w.end_array();
    w.name("recentApplications").start_array();
    for app in &document.recent_applications {
        w.start_object();
        w.name("executablePath").string(&app.executable_path);
        w.name("productName").string(&app.product_name);
        w.name("publisher").string(&app.publisher);
        w.name("lastSeenAt").timestamp(app.last_seen_at);
        w.end_object();
    }
    w.end_array();
    w.end_object();
    w.finish().into_bytes()
}

fn write_settings(w: &mut IndentedWriter, settings: &WheelTuningSettings) {
    w.start_object();
    w.name("rangeDegrees")
        .int(i64::from(settings.range_degrees));
    w.name("masterPercent")
        .int(i64::from(settings.master_percent));
    w.name("periodicPercent")
        .int(i64::from(settings.periodic_percent));
    w.name("springPercent")
        .int(i64::from(settings.spring_percent));
    w.name("damperPercent")
        .int(i64::from(settings.damper_percent));
    w.name("frictionPercent")
        .int(i64::from(settings.friction_percent));
    w.name("idleAutocenterPercent")
        .int(i64::from(settings.idle_autocenter_percent));
    w.name("softStopEnabled").bool(settings.soft_stop_enabled);
    w.name("softStopPercent")
        .int(i64::from(settings.soft_stop_percent));
    w.end_object();
}
