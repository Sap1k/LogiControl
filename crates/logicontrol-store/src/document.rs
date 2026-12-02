// SPDX-License-Identifier: GPL-3.0-or-later

//! `profiles.v2.json`: the store document, its schema and its load-time
//! validation.
//!
//! The schema is the serde form of [`Document`] (camelCase names, RFC 3339
//! timestamps, hyphenated UUIDs). A file that does not parse, has a
//! `schemaVersion` other than [`SCHEMA_VERSION`], or breaks a rule in
//! [`validate`] is rejected as a whole; the store then quarantines it.

use crate::alias::is_alias_hash;
use crate::fields::{ExecutablePath, Name, Text, field};
use crate::path::executable_key;
use logicontrol_common::ConfigurationId;
use logicontrol_protocol::catalog::definition;
use logicontrol_protocol::control::{
    RecentApplicationInfo, TuningValidationError, WheelTuningSettings, validate_tuning,
};
use logicontrol_protocol::ipc::ErrorKind;
use logicontrol_protocol::model::WheelModel;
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

/// Why a file could not be loaded. The text names the reason in the
/// store warning.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    /// The file exists but could not be read.
    #[error("the file could not be read ({0})")]
    Unreadable(std::io::Error),
    /// Larger than [`MAX_STORE_BYTES`].
    #[error("the file is {0} bytes, larger than the {max}-byte limit", max = MAX_STORE_BYTES)]
    TooLarge(u64),
    /// Not JSON, or not the v2 shape.
    #[error("the file is not a valid profile store ({0})")]
    Corrupt(serde_json::Error),
    /// JSON without a numeric `schemaVersion`.
    #[error("the file is not a valid profile store (schemaVersion is missing)")]
    MissingSchemaVersion,
    /// `schemaVersion` is not [`SCHEMA_VERSION`].
    #[error("profile schema {0} is not supported")]
    UnsupportedSchema(u64),
    /// Well-formed but breaks a validation rule.
    #[error("the file failed validation ({0})")]
    Invalid(InvalidDocument),
}

impl LoadError {
    /// The kind reported for the unreadable file.
    pub fn error_kind(&self) -> ErrorKind {
        match self {
            LoadError::UnsupportedSchema(_) => ErrorKind::StoreSchemaUnsupported,
            _ => ErrorKind::StoreCorrupt,
        }
    }
}

/// Position of a profile in the document: wheel index, profile index.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ProfileAt(usize, usize);

impl std::fmt::Display for ProfileAt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "wheel {} profile {}", self.0, self.1)
    }
}

/// The first rule a well-formed document breaks (see [`validate`]). Wheels,
/// profiles and recent applications are identified by their index.
#[derive(Copy, Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum InvalidDocument {
    #[error("more than {max} wheels", max = MAX_WHEELS)]
    TooManyWheels,
    #[error("more than {max} recent applications", max = MAX_RECENT_APPLICATIONS)]
    TooManyRecentApplications,
    #[error("wheel {0} has an empty or duplicate id")]
    WheelId(usize),
    #[error("wheel {0} has an invalid display name")]
    DisplayName(usize),
    #[error("wheel {0} has invalid alias hashes")]
    AliasHashes(usize),
    #[error("wheel {0} has more than {max} profiles", max = MAX_PROFILES_PER_WHEEL)]
    TooManyProfiles(usize),
    #[error("wheel {0} default settings: {1}")]
    DefaultSettings(usize, TuningValidationError),
    #[error("{0} has an empty or duplicate id")]
    ProfileId(ProfileAt),
    #[error("{0} has an invalid name")]
    ProfileName(ProfileAt),
    #[error("{0} has an invalid executable path")]
    ProfilePath(ProfileAt),
    #[error("{0} duplicates another profile's executable")]
    DuplicateExecutable(ProfileAt),
    #[error("{0} has over-long text")]
    ProfileText(ProfileAt),
    #[error("{0} settings: {1}")]
    ProfileSettings(ProfileAt, TuningValidationError),
    #[error("recent application {0} is invalid")]
    RecentApplication(usize),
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
    let root: Value = serde_json::from_slice(bytes).map_err(LoadError::Corrupt)?;
    // The version is checked before the shape, so a newer layout is reported
    // as unsupported rather than corrupt.
    let version = root
        .get("schemaVersion")
        .and_then(Value::as_u64)
        .ok_or(LoadError::MissingSchemaVersion)?;
    if version != u64::from(SCHEMA_VERSION) {
        return Err(LoadError::UnsupportedSchema(version));
    }
    let document: Document = serde_json::from_value(root).map_err(LoadError::Corrupt)?;
    validate(&document).map_err(LoadError::Invalid)?;
    Ok(document)
}

/// Serialises the document with `serde_json`'s pretty printer.
pub fn to_bytes(document: &Document) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec_pretty(document)
}

/// Whether stored product text (a product name or publisher) is within its
/// limit, by the rule a request's text must meet.
fn text_ok(text: &str) -> bool {
    Text::new(field::PRODUCT_NAME, text).is_ok()
}

/// The rules every loaded file must satisfy: the limits, unique wheel and
/// profile IDs, well-formed alias hashes, names, normalised unique executable
/// paths, text lengths, and settings valid for the wheel's model. Names,
/// paths and text are checked by the constructors requests go through.
pub fn validate(document: &Document) -> Result<(), InvalidDocument> {
    use InvalidDocument as E;
    if document.wheels.len() > MAX_WHEELS {
        return Err(E::TooManyWheels);
    }
    if document.recent_applications.len() > MAX_RECENT_APPLICATIONS {
        return Err(E::TooManyRecentApplications);
    }
    let mut wheel_ids = HashSet::new();
    for (w, wheel) in document.wheels.iter().enumerate() {
        if wheel.configuration_id.0.is_nil() || !wheel_ids.insert(wheel.configuration_id) {
            return Err(E::WheelId(w));
        }
        if Name::display(&wheel.display_name).is_err() {
            return Err(E::DisplayName(w));
        }
        if wheel.alias_hashes.len() > MAX_ALIAS_HASHES
            || !wheel.alias_hashes.iter().all(|hash| is_alias_hash(hash))
        {
            return Err(E::AliasHashes(w));
        }
        if wheel.profiles.len() > MAX_PROFILES_PER_WHEEL {
            return Err(E::TooManyProfiles(w));
        }
        let model = definition(wheel.model);
        validate_tuning(&wheel.default_settings, model)
            .map_err(|error| E::DefaultSettings(w, error))?;
        let mut profile_ids = HashSet::new();
        let mut paths = HashSet::new();
        for (p, profile) in wheel.profiles.iter().enumerate() {
            let at = ProfileAt(w, p);
            if profile.id.is_nil() || !profile_ids.insert(profile.id) {
                return Err(E::ProfileId(at));
            }
            if Name::profile(&profile.name).is_err() {
                return Err(E::ProfileName(at));
            }
            if !ExecutablePath::is_normalized(&profile.executable_path) {
                return Err(E::ProfilePath(at));
            }
            if !paths.insert(executable_key(&profile.executable_path)) {
                return Err(E::DuplicateExecutable(at));
            }
            if !text_ok(&profile.product_name) || !text_ok(&profile.publisher) {
                return Err(E::ProfileText(at));
            }
            validate_tuning(&profile.settings, model)
                .map_err(|error| E::ProfileSettings(at, error))?;
        }
    }
    let mut recent = HashSet::new();
    for (index, app) in document.recent_applications.iter().enumerate() {
        if !ExecutablePath::is_normalized(&app.executable_path)
            || !recent.insert(executable_key(&app.executable_path))
            || !text_ok(&app.product_name)
            || !text_ok(&app.publisher)
        {
            return Err(E::RecentApplication(index));
        }
    }
    Ok(())
}
