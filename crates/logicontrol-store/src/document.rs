// SPDX-License-Identifier: GPL-3.0-or-later

//! `profiles.v2.json`: the store document, its schema and its load-time
//! validation.
//!
//! The schema is the serde form of [`Document`] (camelCase names, RFC 3339
//! timestamps, hyphenated UUIDs). A file that does not parse, has a
//! `schemaVersion` other than [`SCHEMA_VERSION`], or breaks a rule in
//! [`validate`] is rejected as a whole; the store then quarantines it.

use crate::alias::is_alias_hash;
use crate::path::{executable_key, normalize_executable_path};
use crate::text::char_len;
use logicontrol_common::ConfigurationId;
use logicontrol_protocol::control::{RecentApplicationInfo, WheelTuningSettings};
use logicontrol_protocol::model::WheelModel;
use logicontrol_protocol::{catalog::definition, control::validate_tuning};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use time::OffsetDateTime;
use uuid::Uuid;

/// The schema version this store reads and writes.
pub const SCHEMA_VERSION: u32 = 2;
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
/// Longest profile or wheel name, in characters (after trimming).
pub const MAX_NAME_CHARS: usize = 128;
/// Longest product name or publisher, in characters (after trimming).
pub const MAX_PRODUCT_CHARS: usize = 256;

/// The whole store file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Document {
    pub schema_version: u32,
    #[serde(default)]
    pub wheels: Vec<WheelRecord>,
    /// Newest first.
    #[serde(default)]
    pub recent_applications: Vec<RecentApplicationInfo>,
}

impl Default for Document {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            wheels: Vec::new(),
            recent_applications: Vec::new(),
        }
    }
}

/// One saved wheel configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WheelRecord {
    pub configuration_id: ConfigurationId,
    pub model: WheelModel,
    /// USB `bcdDevice` the configuration was created for.
    pub version_number: u16,
    pub display_name: String,
    /// See [`crate::alias`].
    #[serde(default)]
    pub alias_hashes: Vec<String>,
    pub default_settings: WheelTuningSettings,
    #[serde(default)]
    pub profiles: Vec<ProfileRecord>,
}

/// One game profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileRecord {
    pub id: Uuid,
    pub name: String,
    /// Normalised (see [`crate::path`]).
    pub executable_path: String,
    #[serde(default)]
    pub product_name: String,
    #[serde(default)]
    pub publisher: String,
    pub settings: WheelTuningSettings,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub last_used_at: Option<OffsetDateTime>,
}

/// Why a file could not be loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadError {
    /// Not JSON, or not the v2 shape.
    Corrupt(String),
    /// Larger than [`MAX_STORE_BYTES`].
    TooLarge(u64),
    /// `schemaVersion` is not [`SCHEMA_VERSION`].
    UnsupportedSchema(u64),
    /// Well-formed but breaks a validation rule.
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

/// Truncates a timestamp to whole microseconds, so stored values do not
/// depend on the clock's resolution.
pub fn to_stored_precision(value: OffsetDateTime) -> OffsetDateTime {
    let nanos = value.nanosecond();
    value
        .replace_nanosecond(nanos - nanos % 1_000)
        .unwrap_or(value)
}

/// Parses and validates file bytes.
pub fn load_bytes(bytes: &[u8]) -> Result<Document, LoadError> {
    if bytes.len() as u64 > MAX_STORE_BYTES {
        return Err(LoadError::TooLarge(bytes.len() as u64));
    }
    let root: Value =
        serde_json::from_slice(bytes).map_err(|error| LoadError::Corrupt(error.to_string()))?;
    // The version is checked before the shape, so a newer layout is reported
    // as unsupported rather than corrupt.
    let version = root
        .get("schemaVersion")
        .and_then(Value::as_u64)
        .ok_or_else(|| LoadError::Corrupt("schemaVersion is missing".into()))?;
    if version != u64::from(SCHEMA_VERSION) {
        return Err(LoadError::UnsupportedSchema(version));
    }
    let document: Document =
        serde_json::from_value(root).map_err(|error| LoadError::Corrupt(error.to_string()))?;
    validate(&document).map_err(LoadError::Invalid)?;
    Ok(document)
}

/// Serialises the document with `serde_json`'s pretty printer.
pub fn to_bytes(document: &Document) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec_pretty(document)
}

fn name_ok(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty() && char_len(trimmed) <= MAX_NAME_CHARS
}

/// The rules every loaded file must satisfy: the limits, unique wheel and
/// profile IDs, well-formed alias hashes, names, normalised unique executable
/// paths, text lengths, and settings valid for the wheel's model.
pub fn validate(document: &Document) -> Result<(), String> {
    if document.wheels.len() > MAX_WHEELS {
        return Err(format!("more than {MAX_WHEELS} wheels"));
    }
    if document.recent_applications.len() > MAX_RECENT_APPLICATIONS {
        return Err(format!(
            "more than {MAX_RECENT_APPLICATIONS} recent applications"
        ));
    }
    let mut wheel_ids = HashSet::new();
    for (w, wheel) in document.wheels.iter().enumerate() {
        if wheel.configuration_id.0.is_nil() || !wheel_ids.insert(wheel.configuration_id) {
            return Err(format!("wheel {w} has an empty or duplicate id"));
        }
        if !name_ok(&wheel.display_name) {
            return Err(format!("wheel {w} has an invalid display name"));
        }
        if wheel.alias_hashes.len() > MAX_ALIAS_HASHES
            || !wheel.alias_hashes.iter().all(|hash| is_alias_hash(hash))
        {
            return Err(format!("wheel {w} has invalid alias hashes"));
        }
        if wheel.profiles.len() > MAX_PROFILES_PER_WHEEL {
            return Err(format!(
                "wheel {w} has more than {MAX_PROFILES_PER_WHEEL} profiles"
            ));
        }
        let model = definition(wheel.model);
        validate_tuning(&wheel.default_settings, model)
            .map_err(|error| format!("wheel {w} default settings: {error}"))?;
        let mut profile_ids = HashSet::new();
        let mut paths = HashSet::new();
        for (p, profile) in wheel.profiles.iter().enumerate() {
            let at = format!("wheel {w} profile {p}");
            if profile.id.is_nil() || !profile_ids.insert(profile.id) {
                return Err(format!("{at} has an empty or duplicate id"));
            }
            if !name_ok(&profile.name) {
                return Err(format!("{at} has an invalid name"));
            }
            match normalize_executable_path(&profile.executable_path) {
                Ok(normalized) if normalized == profile.executable_path => {}
                _ => return Err(format!("{at} has an invalid executable path")),
            }
            if !paths.insert(executable_key(&profile.executable_path)) {
                return Err(format!("{at} duplicates another profile's executable"));
            }
            if char_len(&profile.product_name) > MAX_PRODUCT_CHARS
                || char_len(&profile.publisher) > MAX_PRODUCT_CHARS
            {
                return Err(format!("{at} has over-long text"));
            }
            validate_tuning(&profile.settings, model)
                .map_err(|error| format!("{at} settings: {error}"))?;
        }
    }
    let mut recent = HashSet::new();
    for (index, app) in document.recent_applications.iter().enumerate() {
        let valid_path = matches!(normalize_executable_path(&app.executable_path),
            Ok(normalized) if normalized == app.executable_path);
        if !valid_path
            || !recent.insert(executable_key(&app.executable_path))
            || char_len(&app.product_name) > MAX_PRODUCT_CHARS
            || char_len(&app.publisher) > MAX_PRODUCT_CHARS
        {
            return Err(format!("recent application {index} is invalid"));
        }
    }
    Ok(())
}
