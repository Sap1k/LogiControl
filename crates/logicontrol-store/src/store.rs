// SPDX-License-Identifier: GPL-3.0-or-later

//! The per-user profile store (`profiles.v1.json`), ported from the legacy
//! `BrokerProfileStore`.
//!
//! # Locking
//!
//! Two locks, always taken in this order:
//!
//! 1. `write_gate` (`Mutex<()>`) serialises every mutation. A mutation clones
//!    the current document, changes the clone, writes it to disk while
//!    holding only this gate, and then publishes it.
//! 2. `state` (`RwLock<Arc<Document>>`) is held only for the instant needed to
//!    clone or swap the `Arc`. Readers take only this lock, so a slow disk
//!    never blocks a reader, and a reader never blocks a save.
//!
//! No lock is held while calling out of the store (diagnostics are recorded
//! after the locks are released), so the store cannot deadlock with a
//! diagnostic sink that itself uses the store.

use crate::alias::alias_hashes;
use crate::document::{
    self, Document, MAX_ALIAS_HASHES, MAX_NAME_UNITS, MAX_PRODUCT_UNITS, MAX_PROFILES_PER_WHEEL,
    MAX_RECENT_APPLICATIONS, MAX_STORE_BYTES, MAX_WHEELS, ProfileRecord, RecentRecord, WheelRecord,
};
use crate::fsio::{self, ReadOutcome};
use crate::json::to_ticks_precision;
use crate::path::{PathError, file_name, normalize_qualified_executable_path};
use crate::text::{compare_ordinal_ignore_case, dotnet_trim, eq_ordinal_ignore_case, utf16_len};
use crate::{IdGenerator, StoreError, WallClock};
use logicontrol_common::{ConfigurationId, DiagnosticSink, Severity};
use logicontrol_protocol::catalog::{TuningValidationError, definition, validate_tuning};
use logicontrol_protocol::control::{
    DeleteProfileRequest, ExportedProfile, GameProfileInfo, ImportAction, ImportConflictPolicy,
    ImportEntry, ImportRequest, ImportSummary, ProfileExportDocument, RecentApplicationInfo,
    SetWheelDefaultRequest, UpsertProfileRequest, ValidationIssue, ValidationReport,
    WheelProfileSet, WheelTuningSettings,
};
use logicontrol_protocol::ipc::{ErrorKind, ResultCode};
use logicontrol_protocol::model::{RuntimeSettings, WheelIdentityStatus, WheelModel};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use time::OffsetDateTime;
use uuid::Uuid;

/// Diagnostic area used by the store.
pub const DIAGNOSTIC_AREA: &str = "profiles";

/// Injected dependencies of a [`ProfileStore`].
#[derive(Clone)]
pub struct StoreOptions {
    /// Wall-clock source for created/updated/used/seen timestamps.
    pub clock: Arc<dyn WallClock>,
    /// Source of new profile and wheel configuration IDs.
    pub ids: Arc<dyn IdGenerator>,
    /// Receives load, recovery and quarantine events.
    pub diagnostics: Arc<dyn DiagnosticSink>,
}

impl StoreOptions {
    /// Production defaults: the system UTC clock and random v4 IDs.
    pub fn system(diagnostics: Arc<dyn DiagnosticSink>) -> Self {
        Self {
            clock: Arc::new(crate::SystemWallClock),
            ids: Arc::new(crate::RandomIds),
            diagnostics,
        }
    }
}

/// A problem found while opening the store. Exposed for `Overview.storeWarning`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreWarning {
    /// `StoreCorrupt` or `StoreSchemaUnsupported`.
    pub kind: ErrorKind,
    /// English, user-facing text naming where the unreadable data was preserved.
    pub message: String,
    /// Files the unreadable content was moved (or copied) to.
    pub preserved: Vec<PathBuf>,
}

/// The result of [`ProfileStore::resolve_wheel`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Resolution {
    pub configuration_id: ConfigurationId,
    /// `Conflicting` when the aliases match more than one saved wheel; the
    /// lowest configuration ID (in .NET `Guid` order) is returned and nothing
    /// is changed. Callers must treat a conflicting wheel as read-only.
    pub identity_status: WheelIdentityStatus,
    pub default_settings: WheelTuningSettings,
    /// True when a new configuration was created.
    pub created: bool,
}

/// One saved wheel configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WheelConfigurationInfo {
    pub configuration_id: ConfigurationId,
    pub model: WheelModel,
    /// USB `bcdDevice` the configuration was created for.
    pub version_number: u16,
    pub display_name: String,
    /// True when another configuration of the same model and revision shares
    /// an alias hash with this one.
    pub has_identity_conflict: bool,
}

enum Commit {
    /// Nothing changed.
    None,
    /// Publish in memory without writing (legacy display-name refresh).
    MemoryOnly,
    /// Write to disk, then publish.
    Save,
}

/// The persistent profile store. `Send + Sync`; see the module docs for locking.
pub struct ProfileStore {
    path: PathBuf,
    options: StoreOptions,
    write_gate: Mutex<()>,
    state: RwLock<Arc<Document>>,
    warning: Option<StoreWarning>,
}

impl std::fmt::Debug for ProfileStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProfileStore")
            .field("path", &self.path)
            .field("warning", &self.warning)
            .finish_non_exhaustive()
    }
}

// Field paths used in validation issues and errors.
const F_WHEEL: &str = "wheelConfigurationId";
const F_ID: &str = "id";
const F_PROFILE_ID: &str = "profileId";
const F_NAME: &str = "name";
const F_DISPLAY_NAME: &str = "displayName";
const F_PATH: &str = "executablePath";
const F_PRODUCT: &str = "productName";
const F_PUBLISHER: &str = "publisher";
const F_RANGE: &str = "settings.rangeDegrees";

fn issue(field: &str, kind: ErrorKind, message: impl Into<String>) -> ValidationIssue {
    ValidationIssue {
        field: field.to_owned(),
        kind,
        message: message.into(),
    }
}

fn code_for(kind: ErrorKind) -> ResultCode {
    match kind {
        ErrorKind::WheelNotFound | ErrorKind::ProfileNotFound => ResultCode::NotFound,
        ErrorKind::DuplicateExecutable | ErrorKind::ProfileLimit | ErrorKind::WheelLimit => {
            ResultCode::Conflict
        }
        ErrorKind::StoreWriteFailed
        | ErrorKind::StoreCorrupt
        | ErrorKind::StoreSchemaUnsupported => ResultCode::StorageError,
        _ => ResultCode::InvalidArgument,
    }
}

fn static_field(field: &str) -> Option<&'static str> {
    const ALL: [&str; 18] = [
        F_WHEEL,
        F_ID,
        F_PROFILE_ID,
        F_NAME,
        F_DISPLAY_NAME,
        F_PATH,
        F_PRODUCT,
        F_PUBLISHER,
        F_RANGE,
        "settings.masterPercent",
        "settings.periodicPercent",
        "settings.springPercent",
        "settings.damperPercent",
        "settings.frictionPercent",
        "settings.idleAutocenterPercent",
        "settings.softStopPercent",
        "document.model",
        "document.schemaVersion",
    ];
    ALL.into_iter().find(|candidate| *candidate == field)
}

impl From<ValidationIssue> for StoreError {
    fn from(issue: ValidationIssue) -> Self {
        StoreError {
            code: code_for(issue.kind),
            kind: issue.kind,
            field: static_field(&issue.field),
            message: issue.message,
        }
    }
}

fn wheel_not_found() -> StoreError {
    StoreError::new(
        ResultCode::NotFound,
        ErrorKind::WheelNotFound,
        Some(F_WHEEL),
        "The wheel configuration does not exist.",
    )
}

fn write_failed(error: &std::io::Error) -> StoreError {
    StoreError::new(
        ResultCode::StorageError,
        ErrorKind::StoreWriteFailed,
        None,
        format!("Could not save the profile store: {error}"),
    )
}

/// Appends issues for every invalid part of `settings` (range first, then
/// each percentage), as `settings.<field>`.
fn check_settings(
    model: WheelModel,
    settings: &WheelTuningSettings,
    issues: &mut Vec<ValidationIssue>,
) {
    let wheel = definition(model);
    if let Err(error @ TuningValidationError::RangeUnsupported { .. }) =
        validate_tuning(settings, wheel)
    {
        issues.push(issue(F_RANGE, error.error_kind(), error.to_string()));
    }
    let percents = [
        ("settings.masterPercent", settings.master_percent),
        ("settings.periodicPercent", settings.periodic_percent),
        ("settings.springPercent", settings.spring_percent),
        ("settings.damperPercent", settings.damper_percent),
        ("settings.frictionPercent", settings.friction_percent),
        (
            "settings.idleAutocenterPercent",
            settings.idle_autocenter_percent,
        ),
        ("settings.softStopPercent", settings.soft_stop_percent),
    ];
    for (field, value) in percents {
        if !(0..=100).contains(&value) {
            issues.push(issue(
                field,
                ErrorKind::PercentOutOfRange,
                TuningValidationError::PercentOutOfRange.to_string(),
            ));
        }
    }
}

/// Profile text and path after validation.
struct CheckedProfile {
    name: String,
    executable_path: String,
    product_name: String,
    publisher: String,
}

fn text_too_long(field: &str, maximum: usize) -> ValidationIssue {
    issue(
        field,
        ErrorKind::TextTooLong,
        format!("Text cannot exceed {maximum} characters."),
    )
}

fn path_issue(error: &PathError) -> ValidationIssue {
    issue(F_PATH, error.error_kind(), error.message())
}

/// Validates the per-profile fields shared by upsert and import. `model` is
/// `None` when the wheel is unknown (settings are then not checked).
fn check_profile_fields(
    model: Option<WheelModel>,
    name: &str,
    executable_path: &str,
    product_name: &str,
    publisher: &str,
    settings: &WheelTuningSettings,
    issues: &mut Vec<ValidationIssue>,
) -> Option<CheckedProfile> {
    let before = issues.len();
    let name = dotnet_trim(name);
    if name.is_empty() {
        issues.push(issue(
            F_NAME,
            ErrorKind::NameRequired,
            "A profile name is required.",
        ));
    } else if utf16_len(name) > MAX_NAME_UNITS {
        issues.push(text_too_long(F_NAME, MAX_NAME_UNITS));
    }
    let path = normalize_qualified_executable_path(executable_path);
    if let Err(error) = &path {
        issues.push(path_issue(error));
    }
    let product_name = dotnet_trim(product_name);
    if utf16_len(product_name) > MAX_PRODUCT_UNITS {
        issues.push(text_too_long(F_PRODUCT, MAX_PRODUCT_UNITS));
    }
    let publisher = dotnet_trim(publisher);
    if utf16_len(publisher) > MAX_PRODUCT_UNITS {
        issues.push(text_too_long(F_PUBLISHER, MAX_PRODUCT_UNITS));
    }
    if let Some(model) = model {
        check_settings(model, settings, issues);
    }
    match path {
        Ok(executable_path) if issues.len() == before => Some(CheckedProfile {
            name: name.to_owned(),
            executable_path,
            product_name: product_name.to_owned(),
            publisher: publisher.to_owned(),
        }),
        _ => None,
    }
}

fn find_wheel(document: &Document, id: ConfigurationId) -> Option<&WheelRecord> {
    document.wheels.iter().find(|w| w.configuration_id == id.0)
}

fn find_wheel_mut(document: &mut Document, id: ConfigurationId) -> Option<&mut WheelRecord> {
    document
        .wheels
        .iter_mut()
        .find(|w| w.configuration_id == id.0)
}

fn to_profile_info(wheel: Uuid, profile: &ProfileRecord) -> GameProfileInfo {
    GameProfileInfo {
        id: profile.id,
        wheel_configuration_id: ConfigurationId(wheel),
        name: profile.name.clone(),
        executable_path: profile.executable_path.clone(),
        product_name: profile.product_name.clone(),
        publisher: profile.publisher.clone(),
        settings: profile.settings,
        created_at: profile.created_at,
        updated_at: profile.updated_at,
        last_used_at: profile.last_used_at,
    }
}

/// Profiles ordered by name with `StringComparer.OrdinalIgnoreCase` (stable).
fn sorted_profiles(wheel: &WheelRecord) -> Vec<&ProfileRecord> {
    let mut profiles: Vec<&ProfileRecord> = wheel.profiles.iter().collect();
    profiles.sort_by(|a, b| compare_ordinal_ignore_case(&a.name, &b.name));
    profiles
}

fn to_profile_set(wheel: &WheelRecord) -> WheelProfileSet {
    WheelProfileSet {
        wheel_configuration_id: ConfigurationId(wheel.configuration_id),
        model: wheel.model,
        wheel_display_name: wheel.display_name.clone(),
        default_settings: wheel.default_settings,
        profiles: sorted_profiles(wheel)
            .into_iter()
            .map(|profile| to_profile_info(wheel.configuration_id, profile))
            .collect(),
    }
}

fn has_identity_conflict(document: &Document, wheel: &WheelRecord) -> bool {
    document.wheels.iter().any(|other| {
        other.configuration_id != wheel.configuration_id
            && other.model == wheel.model
            && other.version_number == wheel.version_number
            && wheel
                .alias_hashes
                .iter()
                .any(|hash| other.alias_hashes.contains(hash))
    })
}

fn check_display_name(display_name: &str) -> Result<String, StoreError> {
    let trimmed = dotnet_trim(display_name);
    if trimmed.is_empty() {
        return Err(StoreError::new(
            ResultCode::InvalidArgument,
            ErrorKind::NameRequired,
            Some(F_DISPLAY_NAME),
            "A wheel display name is required.",
        ));
    }
    if utf16_len(trimmed) > MAX_NAME_UNITS {
        return Err(StoreError::new(
            ResultCode::InvalidArgument,
            ErrorKind::TextTooLong,
            Some(F_DISPLAY_NAME),
            format!("Text cannot exceed {MAX_NAME_UNITS} characters."),
        ));
    }
    Ok(trimmed.to_owned())
}

fn wheel_limit() -> StoreError {
    StoreError::new(
        ResultCode::Conflict,
        ErrorKind::WheelLimit,
        None,
        "The wheel configuration limit has been reached.",
    )
}

/// `Some(nil)` is treated like `None` (the legacy `Guid.Empty` meant "create").
fn requested_id(request: &UpsertProfileRequest) -> Option<Uuid> {
    request.id.filter(|id| !id.is_nil())
}

/// UTC timestamp for quarantine file names: `yyyyMMddTHHmmssZ`.
fn quarantine_stamp(now: OffsetDateTime) -> String {
    let utc = now.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        utc.year(),
        u8::from(utc.month()),
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second()
    )
}

enum Candidate {
    Missing,
    Loaded(Document),
    Failed(String, ErrorKind),
}

fn load_candidate(path: &Path) -> Candidate {
    match fsio::read_bounded(path, MAX_STORE_BYTES) {
        ReadOutcome::Missing => Candidate::Missing,
        ReadOutcome::TooLarge(size) => Candidate::Failed(
            document::LoadError::TooLarge(size).to_string(),
            ErrorKind::StoreCorrupt,
        ),
        ReadOutcome::Unreadable(error) => Candidate::Failed(
            format!("the file could not be read ({error})"),
            ErrorKind::StoreCorrupt,
        ),
        ReadOutcome::Bytes(bytes) => match document::load_bytes(&bytes) {
            Ok(document) => Candidate::Loaded(document),
            Err(error) => {
                let kind = match error {
                    document::LoadError::UnsupportedSchema(_) => ErrorKind::StoreSchemaUnsupported,
                    _ => ErrorKind::StoreCorrupt,
                };
                Candidate::Failed(error.to_string(), kind)
            }
        },
    }
}

impl ProfileStore {
    /// Name of the store file inside the store directory.
    pub const FILE_NAME: &'static str = "profiles.v1.json";

    /// Opens (or starts) the store in `directory`. The caller resolves the
    /// directory (normally `%LOCALAPPDATA%\LogiControl`); this crate never does.
    ///
    /// Loading follows the legacy order: `profiles.v1.json`, then
    /// `profiles.v1.json.bak` when the primary is missing or unreadable. A
    /// file that exists but cannot be loaded (corrupt JSON, wrong shape,
    /// larger than 4 MiB, unsupported `schemaVersion`, or rejected by the
    /// legacy validation) is moved aside as `<name>.corrupt-<UTC stamp>` and
    /// reported through [`ProfileStore::store_warning`] and the diagnostic
    /// sink; it is never overwritten. When neither file loads, the store
    /// starts empty.
    ///
    /// Fails with `StorageError` only when an unreadable file could not be
    /// preserved (neither moved nor copied aside), because continuing would
    /// risk overwriting it.
    pub fn open(directory: impl Into<PathBuf>, options: StoreOptions) -> Result<Self, StoreError> {
        let path = directory.into().join(Self::FILE_NAME);
        let backup = fsio::with_suffix(&path, ".bak");
        let stamp = quarantine_stamp(options.clock.now());
        let mut problems: Vec<(String, ErrorKind)> = Vec::new();
        let mut preserved: Vec<PathBuf> = Vec::new();
        let mut events: Vec<(Severity, String)> = Vec::new();

        let mut preserve = |file: &Path,
                            reason: String,
                            kind: ErrorKind,
                            problems: &mut Vec<(String, ErrorKind)>|
         -> Result<(), StoreError> {
            match fsio::quarantine(file, &stamp) {
                Ok(target) => {
                    let label = file
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let kept = target
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    problems.push((format!("{label}: {reason}; kept as {kept}"), kind));
                    preserved.push(target);
                    Ok(())
                }
                Err(error) => Err(StoreError::new(
                    ResultCode::StorageError,
                    kind,
                    None,
                    format!(
                        "The profile store file {} could not be loaded ({reason}) and could not be moved aside ({error}); refusing to continue so it is not overwritten.",
                        file.display()
                    ),
                )),
            }
        };

        let result = (|| -> Result<Document, StoreError> {
            match load_candidate(&path) {
                Candidate::Loaded(document) => Ok(document),
                Candidate::Missing => match load_candidate(&backup) {
                    Candidate::Loaded(document) => {
                        events.push((
                            Severity::Warning,
                            "The profile store was missing; loaded the backup copy.".to_owned(),
                        ));
                        Ok(document)
                    }
                    Candidate::Missing => Ok(Document::default()),
                    Candidate::Failed(reason, kind) => {
                        preserve(&backup, reason, kind, &mut problems)?;
                        Ok(Document::default())
                    }
                },
                Candidate::Failed(reason, kind) => {
                    preserve(&path, reason, kind, &mut problems)?;
                    match load_candidate(&backup) {
                        Candidate::Loaded(document) => {
                            events.push((
                                Severity::Warning,
                                "Loaded the backup copy of the profile store.".to_owned(),
                            ));
                            Ok(document)
                        }
                        Candidate::Missing => Ok(Document::default()),
                        Candidate::Failed(reason, kind) => {
                            preserve(&backup, reason, kind, &mut problems)?;
                            Ok(Document::default())
                        }
                    }
                }
            }
        })();

        let document = match result {
            Ok(document) => document,
            Err(error) => {
                options
                    .diagnostics
                    .record(Severity::Error, DIAGNOSTIC_AREA, error.message.clone());
                return Err(error);
            }
        };

        let warning = if problems.is_empty() {
            None
        } else {
            let kind = if problems
                .iter()
                .any(|(_, k)| *k == ErrorKind::StoreSchemaUnsupported)
            {
                ErrorKind::StoreSchemaUnsupported
            } else {
                ErrorKind::StoreCorrupt
            };
            let outcome = if document == Document::default() {
                "Started with an empty profile store."
            } else {
                "Loaded the backup copy instead."
            };
            let details: Vec<&str> = problems.iter().map(|(text, _)| text.as_str()).collect();
            Some(StoreWarning {
                kind,
                message: format!(
                    "The saved profiles could not be loaded ({}). {outcome} The unreadable data was preserved next to the store.",
                    details.join("; ")
                ),
                preserved,
            })
        };
        for (severity, message) in events {
            options
                .diagnostics
                .record(severity, DIAGNOSTIC_AREA, message);
        }
        if let Some(warning) = &warning {
            options
                .diagnostics
                .record(Severity::Error, DIAGNOSTIC_AREA, warning.message.clone());
        }
        Ok(Self {
            path,
            options,
            write_gate: Mutex::new(()),
            state: RwLock::new(Arc::new(document)),
            warning,
        })
    }

    /// Full path of `profiles.v1.json`.
    pub fn storage_path(&self) -> &Path {
        &self.path
    }

    /// The text for `Overview.storeWarning`: set when an unreadable store file
    /// was moved aside while opening.
    pub fn store_warning(&self) -> Option<String> {
        self.warning.as_ref().map(|w| w.message.clone())
    }

    /// The full warning, including its kind and the preserved file names.
    pub fn store_warning_detail(&self) -> Option<StoreWarning> {
        self.warning.clone()
    }

    fn snapshot(&self) -> Arc<Document> {
        self.state.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn gate(&self) -> MutexGuard<'_, ()> {
        self.write_gate.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn now(&self) -> OffsetDateTime {
        to_ticks_precision(self.options.clock.now())
    }

    /// Runs a mutation on a copy of the document. The copy is written (for
    /// [`Commit::Save`]) and only then published, so a failed save leaves
    /// memory and disk unchanged.
    fn mutate<R>(
        &self,
        change: impl FnOnce(&mut Document) -> Result<(R, Commit), StoreError>,
    ) -> Result<R, StoreError> {
        let _gate = self.gate();
        let mut next = (*self.snapshot()).clone();
        let (result, commit) = change(&mut next)?;
        match commit {
            Commit::None => {}
            Commit::MemoryOnly => self.publish(next),
            Commit::Save => {
                fsio::atomic_save(&self.path, &document::to_bytes(&next))
                    .map_err(|error| write_failed(&error))?;
                self.publish(next);
            }
        }
        Ok(result)
    }

    fn publish(&self, document: Document) {
        *self.state.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(document);
    }

    /// Every saved wheel configuration, in file order, with its conflict flag.
    pub fn wheel_configurations(&self) -> Vec<WheelConfigurationInfo> {
        let document = self.snapshot();
        document
            .wheels
            .iter()
            .map(|wheel| WheelConfigurationInfo {
                configuration_id: ConfigurationId(wheel.configuration_id),
                model: wheel.model,
                version_number: wheel.version_number,
                display_name: wheel.display_name.clone(),
                has_identity_conflict: has_identity_conflict(&document, wheel),
            })
            .collect()
    }

    /// One saved wheel configuration.
    pub fn wheel_configuration(&self, wheel: ConfigurationId) -> Option<WheelConfigurationInfo> {
        self.wheel_configurations()
            .into_iter()
            .find(|info| info.configuration_id == wheel)
    }

    /// Finds or creates the configuration for a connected wheel, as the legacy
    /// `ResolveWheelConfiguration`.
    ///
    /// Aliases are filtered (blank dropped, first 32), hashed and
    /// de-duplicated. A saved wheel matches when model and revision are equal
    /// and it shares at least one hash. One match: new hashes are added (up
    /// to 64, saved only when the set grew) and the display name refreshed.
    /// Several matches: the lowest ID is returned as `Conflicting` and
    /// nothing changes. No match (including no usable alias): a new
    /// configuration with default settings is created and saved.
    pub fn resolve_wheel(
        &self,
        model: WheelModel,
        revision: u16,
        display_name: &str,
        aliases: &[String],
    ) -> Result<Resolution, StoreError> {
        let hashes = alias_hashes(aliases);
        self.mutate(|document| {
            let matches: Vec<usize> = if hashes.is_empty() {
                // Legacy created a new configuration on every connect of a
                // wheel without usable aliases, filling the 64-wheel limit.
                // Reuse the single alias-less configuration of the same model
                // and revision instead; with several, it is a conflict.
                document
                    .wheels
                    .iter()
                    .enumerate()
                    .filter(|(_, wheel)| {
                        wheel.model == model
                            && wheel.version_number == revision
                            && wheel.alias_hashes.is_empty()
                    })
                    .map(|(index, _)| index)
                    .collect()
            } else {
                document
                    .wheels
                    .iter()
                    .enumerate()
                    .filter(|(_, wheel)| {
                        wheel.model == model
                            && wheel.version_number == revision
                            && wheel.alias_hashes.iter().any(|hash| hashes.contains(hash))
                    })
                    .map(|(index, _)| index)
                    .collect()
            };
            if let Some(&first) = matches.first() {
                // `OrderBy(ConfigurationId).First()`: stable, .NET Guid order
                // (equal to big-endian byte order, which `Uuid` compares).
                let selected = matches.iter().copied().fold(first, |best, index| {
                    if document.wheels[index].configuration_id
                        < document.wheels[best].configuration_id
                    {
                        index
                    } else {
                        best
                    }
                });
                let wheel = &mut document.wheels[selected];
                if matches.len() > 1 {
                    return Ok((
                        Resolution {
                            configuration_id: ConfigurationId(wheel.configuration_id),
                            identity_status: WheelIdentityStatus::Conflicting,
                            default_settings: wheel.default_settings,
                            created: false,
                        },
                        Commit::None,
                    ));
                }
                let display_name = check_display_name(display_name)?;
                let previous = wheel.alias_hashes.len();
                for hash in &hashes {
                    if wheel.alias_hashes.len() >= MAX_ALIAS_HASHES {
                        break;
                    }
                    if !wheel.alias_hashes.contains(hash) {
                        wheel.alias_hashes.push(hash.clone());
                    }
                }
                let display_changed = wheel.display_name != display_name;
                wheel.display_name = display_name;
                let commit = if wheel.alias_hashes.len() != previous {
                    Commit::Save
                } else if display_changed {
                    Commit::MemoryOnly
                } else {
                    Commit::None
                };
                return Ok((
                    Resolution {
                        configuration_id: ConfigurationId(wheel.configuration_id),
                        identity_status: WheelIdentityStatus::Confirmed,
                        default_settings: wheel.default_settings,
                        created: false,
                    },
                    commit,
                ));
            }
            let display_name = check_display_name(display_name)?;
            if document.wheels.len() >= MAX_WHEELS {
                return Err(wheel_limit());
            }
            let id = self.options.ids.new_id();
            document.wheels.push(WheelRecord {
                configuration_id: id,
                model,
                version_number: revision,
                display_name,
                alias_hashes: hashes.clone(),
                default_settings: WheelTuningSettings::DEFAULT,
                profiles: Vec::new(),
            });
            Ok((
                Resolution {
                    configuration_id: ConfigurationId(id),
                    identity_status: WheelIdentityStatus::Confirmed,
                    default_settings: WheelTuningSettings::DEFAULT,
                    created: true,
                },
                Commit::Save,
            ))
        })
    }

    /// Creates a configuration with a caller-chosen ID if it does not exist
    /// (the legacy `GetOrCreateWheel`, used for the synthetic fake-HID wheel).
    /// Returns true when it was created (and saved). An existing
    /// configuration is left unchanged.
    pub fn ensure_wheel(
        &self,
        wheel: ConfigurationId,
        model: WheelModel,
        display_name: &str,
    ) -> Result<bool, StoreError> {
        if wheel.0.is_nil() {
            return Err(StoreError::new(
                ResultCode::InvalidArgument,
                ErrorKind::MalformedRequest,
                Some(F_WHEEL),
                "A wheel configuration identifier is required.",
            ));
        }
        self.mutate(|document| {
            if find_wheel(document, wheel).is_some() {
                return Ok((false, Commit::None));
            }
            let display_name = check_display_name(display_name)?;
            if document.wheels.len() >= MAX_WHEELS {
                return Err(wheel_limit());
            }
            document.wheels.push(WheelRecord {
                configuration_id: wheel.0,
                model,
                version_number: 0,
                display_name,
                alias_hashes: Vec::new(),
                default_settings: WheelTuningSettings::DEFAULT,
                profiles: Vec::new(),
            });
            Ok((true, Commit::Save))
        })
    }

    /// The wheel's default tuning and its profiles sorted by name
    /// (ordinal, case-insensitive). `WheelNotFound` for an unknown wheel.
    pub fn profiles(&self, wheel: ConfigurationId) -> Result<WheelProfileSet, StoreError> {
        let document = self.snapshot();
        find_wheel(&document, wheel)
            .map(to_profile_set)
            .ok_or_else(wheel_not_found)
    }

    /// The wheel's default tuning, or `None` for an unknown wheel.
    pub fn default_settings(&self, wheel: ConfigurationId) -> Option<WheelTuningSettings> {
        find_wheel(&self.snapshot(), wheel).map(|w| w.default_settings)
    }

    /// The wheel's default tuning as runtime gains, or `None` for an unknown wheel.
    pub fn default_runtime_settings(&self, wheel: ConfigurationId) -> Option<RuntimeSettings> {
        self.default_settings(wheel)
            .and_then(|settings| settings.to_runtime_settings())
    }

    fn validate_against(
        document: &Document,
        request: &UpsertProfileRequest,
    ) -> (Vec<ValidationIssue>, Option<CheckedProfile>) {
        let mut issues = Vec::new();
        let wheel = find_wheel(document, request.wheel_configuration_id);
        if wheel.is_none() {
            issues.push(issue(
                F_WHEEL,
                ErrorKind::WheelNotFound,
                "The wheel configuration does not exist.",
            ));
        }
        let checked = check_profile_fields(
            wheel.map(|w| w.model),
            &request.name,
            &request.executable_path,
            &request.product_name,
            &request.publisher,
            &request.settings,
            &mut issues,
        );
        let Some(wheel) = wheel else {
            return (issues, None);
        };
        let id = requested_id(request);
        if let Some(id) = id
            && !wheel.profiles.iter().any(|p| p.id == id)
        {
            issues.push(issue(
                F_ID,
                ErrorKind::ProfileNotFound,
                "The profile does not exist.",
            ));
        }
        if let Some(checked) = &checked {
            let duplicate = wheel.profiles.iter().any(|p| {
                Some(p.id) != id
                    && eq_ordinal_ignore_case(&p.executable_path, &checked.executable_path)
            });
            if duplicate {
                issues.push(issue(
                    F_PATH,
                    ErrorKind::DuplicateExecutable,
                    "A profile already exists for this executable.",
                ));
            }
        }
        if id.is_none() && wheel.profiles.len() >= MAX_PROFILES_PER_WHEEL {
            issues.push(issue(
                "",
                ErrorKind::ProfileLimit,
                "The wheel profile limit has been reached.",
            ));
        }
        if issues.is_empty() {
            (issues, checked)
        } else {
            (issues, None)
        }
    }

    /// Runs exactly the checks [`ProfileStore::upsert_profile`] runs and
    /// reports every problem, each with its camelCase field path and kind.
    /// An empty report means the request would be saved.
    pub fn validate_profile(&self, request: &UpsertProfileRequest) -> ValidationReport {
        ValidationReport {
            issues: Self::validate_against(&self.snapshot(), request).0,
        }
    }

    /// Creates (`id: None`) or updates (`id: Some`) a profile and saves the
    /// store. Fails with the first issue [`ProfileStore::validate_profile`]
    /// would report, or with `StoreWriteFailed`.
    pub fn upsert_profile(
        &self,
        request: &UpsertProfileRequest,
    ) -> Result<GameProfileInfo, StoreError> {
        let now = self.now();
        self.mutate(|document| {
            let (issues, checked) = Self::validate_against(document, request);
            let checked = match (issues.into_iter().next(), checked) {
                (Some(first), _) => return Err(first.into()),
                (None, Some(checked)) => checked,
                (None, None) => return Err(StoreError::internal("validation produced no result")),
            };
            let wheel = find_wheel_mut(document, request.wheel_configuration_id)
                .ok_or_else(wheel_not_found)?;
            let index = match requested_id(request) {
                Some(id) => wheel.profiles.iter().position(|p| p.id == id),
                None => None,
            };
            let index = match index {
                Some(index) => index,
                None => {
                    wheel.profiles.push(ProfileRecord {
                        id: self.options.ids.new_id(),
                        name: String::new(),
                        executable_path: String::new(),
                        product_name: String::new(),
                        publisher: String::new(),
                        settings: request.settings,
                        created_at: now,
                        updated_at: now,
                        last_used_at: None,
                    });
                    wheel.profiles.len() - 1
                }
            };
            let profile = &mut wheel.profiles[index];
            profile.name = checked.name;
            profile.executable_path = checked.executable_path;
            profile.product_name = checked.product_name;
            profile.publisher = checked.publisher;
            profile.settings = request.settings;
            profile.updated_at = now;
            Ok((
                to_profile_info(wheel.configuration_id, profile),
                Commit::Save,
            ))
        })
    }

    /// Deletes a profile and saves. Returns the removed profile.
    pub fn delete_profile(
        &self,
        request: &DeleteProfileRequest,
    ) -> Result<GameProfileInfo, StoreError> {
        self.mutate(|document| {
            let wheel = find_wheel_mut(document, request.wheel_configuration_id)
                .ok_or_else(wheel_not_found)?;
            let index = wheel
                .profiles
                .iter()
                .position(|p| p.id == request.profile_id)
                .ok_or_else(|| {
                    StoreError::new(
                        ResultCode::NotFound,
                        ErrorKind::ProfileNotFound,
                        Some(F_PROFILE_ID),
                        "The profile does not exist.",
                    )
                })?;
            let removed = wheel.profiles.remove(index);
            Ok((
                to_profile_info(wheel.configuration_id, &removed),
                Commit::Save,
            ))
        })
    }

    /// Replaces the wheel's default tuning and saves.
    pub fn set_wheel_default(
        &self,
        request: &SetWheelDefaultRequest,
    ) -> Result<WheelProfileSet, StoreError> {
        self.mutate(|document| {
            let wheel = find_wheel_mut(document, request.wheel_configuration_id)
                .ok_or_else(wheel_not_found)?;
            let mut issues = Vec::new();
            check_settings(wheel.model, &request.settings, &mut issues);
            if let Some(first) = issues.into_iter().next() {
                return Err(first.into());
            }
            wheel.default_settings = request.settings;
            Ok((to_profile_set(wheel), Commit::Save))
        })
    }

    /// Forgets a wheel configuration with its profiles, defaults and aliases,
    /// and saves. The caller must first check the wheel is not connected.
    pub fn remove_wheel_configuration(&self, wheel: ConfigurationId) -> Result<(), StoreError> {
        self.mutate(|document| {
            let index = document
                .wheels
                .iter()
                .position(|w| w.configuration_id == wheel.0)
                .ok_or_else(wheel_not_found)?;
            document.wheels.remove(index);
            Ok(((), Commit::Save))
        })
    }

    /// The profile for `executable_path` on `wheel` and its runtime gains.
    /// `None` for an unknown wheel, no matching profile, or a path that is not
    /// a fully qualified `.exe` path. Matching is ordinal, case-insensitive on
    /// the normalised path. Does not mark the profile used.
    pub fn resolve_for_executable(
        &self,
        wheel: ConfigurationId,
        executable_path: &str,
    ) -> Option<(GameProfileInfo, RuntimeSettings)> {
        let normalized = normalize_qualified_executable_path(executable_path).ok()?;
        let document = self.snapshot();
        let wheel = find_wheel(&document, wheel)?;
        let profile = wheel
            .profiles
            .iter()
            .find(|p| eq_ordinal_ignore_case(&p.executable_path, &normalized))?;
        let settings = profile.settings.to_runtime_settings()?;
        Some((to_profile_info(wheel.configuration_id, profile), settings))
    }

    /// Sets the profile's `lastUsedAt` to `when` (100 ns precision) and saves.
    /// An unknown wheel or profile is ignored, as in the legacy store.
    pub fn mark_used(
        &self,
        wheel: ConfigurationId,
        profile: Uuid,
        when: OffsetDateTime,
    ) -> Result<(), StoreError> {
        let when = to_ticks_precision(when);
        self.mutate(|document| {
            let Some(record) = find_wheel_mut(document, wheel)
                .and_then(|w| w.profiles.iter_mut().find(|p| p.id == profile))
            else {
                return Ok(((), Commit::None));
            };
            record.last_used_at = Some(when);
            Ok(((), Commit::Save))
        })
    }

    /// Exports the wheel's profiles in name order, as the legacy UI did. With
    /// `include_paths` false the path is empty and only the file name is kept.
    pub fn export_profiles(
        &self,
        wheel: ConfigurationId,
        include_paths: bool,
    ) -> Result<ProfileExportDocument, StoreError> {
        let document = self.snapshot();
        let wheel = find_wheel(&document, wheel).ok_or_else(wheel_not_found)?;
        Ok(ProfileExportDocument {
            schema_version: ProfileExportDocument::SCHEMA_VERSION,
            model: wheel.model,
            profiles: sorted_profiles(wheel)
                .into_iter()
                .map(|profile| ExportedProfile {
                    name: profile.name.clone(),
                    executable_path: if include_paths {
                        profile.executable_path.clone()
                    } else {
                        String::new()
                    },
                    executable_name: file_name(&profile.executable_path).to_owned(),
                    product_name: profile.product_name.clone(),
                    publisher: profile.publisher.clone(),
                    settings: profile.settings,
                })
                .collect(),
        })
    }

    /// Imports an export document into a wheel (see `docs/ipc-v2.md`).
    ///
    /// Document-level problems fail the whole call: unknown wheel
    /// (`WheelNotFound`), `schemaVersion` other than 1
    /// (`ImportSchemaUnsupported`), a model other than the wheel's
    /// (`ImportModelMismatch`), more than 256 profiles (`ImportTooLarge`).
    /// Otherwise every entry is checked like an upsert, in document order:
    /// invalid fields (an empty path is `PathRequired`), a path already used
    /// by an earlier entry (`DuplicateExecutable`), and the 256-profile limit
    /// (`ProfileLimit`) reject it; an existing profile for the same
    /// executable is skipped or replaced (keeping its ID and creation time)
    /// per `conflict`; anything else is added. With `dry_run`, or when any
    /// entry is rejected, nothing is written and `committed` is false.
    pub fn import_profiles(&self, request: &ImportRequest) -> Result<ImportSummary, StoreError> {
        let now = self.now();
        self.mutate(|document| {
            let wheel = find_wheel_mut(document, request.wheel_configuration_id)
                .ok_or_else(wheel_not_found)?;
            let import = &request.document;
            if import.schema_version != ProfileExportDocument::SCHEMA_VERSION {
                return Err(StoreError::new(
                    ResultCode::InvalidArgument,
                    ErrorKind::ImportSchemaUnsupported,
                    Some("document.schemaVersion"),
                    format!(
                        "Profile export schema {} is not supported.",
                        import.schema_version
                    ),
                ));
            }
            if import.model != wheel.model {
                return Err(StoreError::new(
                    ResultCode::InvalidArgument,
                    ErrorKind::ImportModelMismatch,
                    Some("document.model"),
                    "The profiles were exported for a different wheel model.",
                ));
            }
            if import.profiles.len() > MAX_PROFILES_PER_WHEEL {
                return Err(StoreError::new(
                    ResultCode::InvalidArgument,
                    ErrorKind::ImportTooLarge,
                    Some("document.profiles"),
                    format!("An import can contain at most {MAX_PROFILES_PER_WHEEL} profiles."),
                ));
            }

            let mut entries = Vec::with_capacity(import.profiles.len());
            // (entry index, checked fields, existing profile index)
            let mut accepted: Vec<(usize, CheckedProfile, Option<usize>)> = Vec::new();
            let mut seen_paths: Vec<String> = Vec::new();
            let mut adds = 0usize;
            let (mut added, mut replaced, mut skipped, mut rejected) = (0u32, 0u32, 0u32, 0u32);
            for (index, profile) in import.profiles.iter().enumerate() {
                let mut issues = Vec::new();
                let checked = check_profile_fields(
                    Some(wheel.model),
                    &profile.name,
                    &profile.executable_path,
                    &profile.product_name,
                    &profile.publisher,
                    &profile.settings,
                    &mut issues,
                );
                let reject = |issue: ValidationIssue, path: String| ImportEntry {
                    index: index as u32,
                    name: profile.name.clone(),
                    executable_path: path,
                    action: ImportAction::Reject,
                    issue: Some(issue),
                };
                let Some(checked) = checked else {
                    rejected += 1;
                    let first = issues.into_iter().next().unwrap_or_else(|| {
                        issue("", ErrorKind::Unspecified, "The profile is invalid.")
                    });
                    entries.push(reject(first, profile.executable_path.clone()));
                    continue;
                };
                if seen_paths
                    .iter()
                    .any(|p| eq_ordinal_ignore_case(p, &checked.executable_path))
                {
                    rejected += 1;
                    entries.push(reject(
                        issue(
                            F_PATH,
                            ErrorKind::DuplicateExecutable,
                            "The import contains another profile for this executable.",
                        ),
                        checked.executable_path.clone(),
                    ));
                    continue;
                }
                seen_paths.push(checked.executable_path.clone());
                let existing = wheel.profiles.iter().position(|p| {
                    eq_ordinal_ignore_case(&p.executable_path, &checked.executable_path)
                });
                let action = match (existing, request.conflict) {
                    (Some(_), ImportConflictPolicy::Skip) => ImportAction::Skip,
                    (Some(_), ImportConflictPolicy::Replace) => ImportAction::Replace,
                    (None, _) if wheel.profiles.len() + adds >= MAX_PROFILES_PER_WHEEL => {
                        rejected += 1;
                        entries.push(reject(
                            issue(
                                "",
                                ErrorKind::ProfileLimit,
                                "The wheel profile limit has been reached.",
                            ),
                            checked.executable_path.clone(),
                        ));
                        continue;
                    }
                    (None, _) => ImportAction::Add,
                };
                match action {
                    ImportAction::Add => {
                        added += 1;
                        adds += 1;
                    }
                    ImportAction::Replace => replaced += 1,
                    _ => skipped += 1,
                }
                entries.push(ImportEntry {
                    index: index as u32,
                    name: checked.name.clone(),
                    executable_path: checked.executable_path.clone(),
                    action,
                    issue: None,
                });
                if action != ImportAction::Skip {
                    accepted.push((index, checked, existing));
                }
            }

            let commit = !request.dry_run && rejected == 0;
            if commit {
                for (index, checked, existing) in accepted {
                    let settings = import.profiles[index].settings;
                    match existing {
                        Some(existing) => {
                            let profile = &mut wheel.profiles[existing];
                            profile.name = checked.name;
                            profile.executable_path = checked.executable_path;
                            profile.product_name = checked.product_name;
                            profile.publisher = checked.publisher;
                            profile.settings = settings;
                            profile.updated_at = now;
                        }
                        None => wheel.profiles.push(ProfileRecord {
                            id: self.options.ids.new_id(),
                            name: checked.name,
                            executable_path: checked.executable_path,
                            product_name: checked.product_name,
                            publisher: checked.publisher,
                            settings,
                            created_at: now,
                            updated_at: now,
                            last_used_at: None,
                        }),
                    }
                }
            }
            let summary = ImportSummary {
                added,
                replaced,
                skipped,
                rejected,
                committed: commit,
                entries,
            };
            let write = if commit && added + replaced > 0 {
                Commit::Save
            } else {
                Commit::None
            };
            Ok((summary, write))
        })
    }

    /// Remembers that a provider ran `executable_path`, as the legacy
    /// `RecordApplication`: the path must be a fully qualified `.exe` path;
    /// product name and publisher are trimmed and limited to 256 UTF-16
    /// units; the entry's `lastSeenAt` becomes now; the list is ordered newest
    /// first (stable) and capped at 50.
    pub fn record_application(
        &self,
        executable_path: &str,
        product_name: &str,
        publisher: &str,
    ) -> Result<(), StoreError> {
        let normalized = normalize_qualified_executable_path(executable_path)
            .map_err(|error| StoreError::from(path_issue(&error)))?;
        let product_name = dotnet_trim(product_name);
        if utf16_len(product_name) > MAX_PRODUCT_UNITS {
            return Err(text_too_long(F_PRODUCT, MAX_PRODUCT_UNITS).into());
        }
        let publisher = dotnet_trim(publisher);
        if utf16_len(publisher) > MAX_PRODUCT_UNITS {
            return Err(text_too_long(F_PUBLISHER, MAX_PRODUCT_UNITS).into());
        }
        let now = self.now();
        self.mutate(|document| {
            let recent = &mut document.recent_applications;
            match recent
                .iter_mut()
                .find(|app| eq_ordinal_ignore_case(&app.executable_path, &normalized))
            {
                Some(app) => {
                    app.product_name = product_name.to_owned();
                    app.publisher = publisher.to_owned();
                    app.last_seen_at = now;
                }
                None => recent.push(RecentRecord {
                    executable_path: normalized.clone(),
                    product_name: product_name.to_owned(),
                    publisher: publisher.to_owned(),
                    last_seen_at: now,
                }),
            }
            recent.sort_by_key(|app| std::cmp::Reverse(app.last_seen_at));
            recent.truncate(MAX_RECENT_APPLICATIONS);
            Ok(((), Commit::Save))
        })
    }

    /// Recent applications, newest first.
    pub fn recent_applications(&self) -> Vec<RecentApplicationInfo> {
        let document = self.snapshot();
        let mut apps: Vec<&RecentRecord> = document.recent_applications.iter().collect();
        apps.sort_by_key(|app| std::cmp::Reverse(app.last_seen_at));
        apps.into_iter()
            .map(|app| RecentApplicationInfo {
                executable_path: app.executable_path.clone(),
                product_name: app.product_name.clone(),
                publisher: app.publisher.clone(),
                last_seen_at: app.last_seen_at,
            })
            .collect()
    }
}
