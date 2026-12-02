// SPDX-License-Identifier: GPL-3.0-or-later

//! Persistent state: the per-wheel profile store (`profiles.v2.json`) and the
//! diagnostic ring buffer with its rotating log.
//!
//! - [`ProfileStore`]: wheel configurations, game profiles, import/export and
//!   recent applications, stored in `profiles.v2.json`.
//! - [`DiagnosticBuffer`]: a 256-entry [`DiagnosticSink`] with a rotating JSONL
//!   log written by a background thread.
//! - [`normalize_executable_path`]: executable path normalisation.
//! - [`VersionInfoSource`]: product name / publisher lookup for an executable.
//!
//! Directories are always supplied by the caller; nothing here resolves
//! `%LOCALAPPDATA%`.

mod alias;
mod diagnostics;
mod document;
mod fields;
mod fsio;
mod path;
mod store;
mod text;
mod version_info;

pub use alias::{ALIAS_HASH_LEN, alias_hashes, hash_alias};
pub use diagnostics::{DiagnosticBuffer, DiagnosticOptions};
pub use document::{
    MAX_ALIAS_HASHES, MAX_NAME_CHARS, MAX_PRODUCT_CHARS, MAX_PROFILES_PER_WHEEL,
    MAX_RECENT_APPLICATIONS, MAX_STORE_BYTES, MAX_WHEELS, SCHEMA_VERSION,
};
pub use path::{
    MAX_EXECUTABLE_PATH_CHARS, PathError, file_name, normalize_executable_path, same_executable,
};
pub use store::{
    DIAGNOSTIC_AREA, ProfileStore, Resolution, StoreOptions, StoreWarning, WheelConfigurationInfo,
};
pub use version_info::{NullVersionInfo, VersionInfo, VersionInfoSource, Win32VersionInfo};

pub use logicontrol_common::DiagnosticSink;
use logicontrol_protocol::control::ValidationIssue;
use logicontrol_protocol::ipc::{ErrorKind, ResultCode};
use time::OffsetDateTime;
use uuid::Uuid;

/// Wall-clock time source (injected so tests are deterministic).
pub trait WallClock: Send + Sync {
    /// The current time. The store keeps 100 ns precision.
    fn now(&self) -> OffsetDateTime;
}

/// The system clock in UTC.
#[derive(Copy, Clone, Debug, Default)]
pub struct SystemWallClock;

impl WallClock for SystemWallClock {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }
}

/// Source of new identifiers (injected so tests are deterministic).
pub trait IdGenerator: Send + Sync {
    /// A new, non-nil identifier.
    fn new_id(&self) -> Uuid;
}

/// Random version-4 UUIDs.
#[derive(Copy, Clone, Debug, Default)]
pub struct RandomIds;

impl IdGenerator for RandomIds {
    fn new_id(&self) -> Uuid {
        Uuid::new_v4()
    }
}

/// A store failure, shaped so the service can copy it into an IPC error body.
/// The same value describes one validation issue (see
/// [`ProfileStore::validate_profile`]); its result code follows from its kind.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{code} ({kind:?}): {message}", code = self.code())]
pub struct StoreError {
    /// What went wrong; determines [StoreError::code].
    pub kind: ErrorKind,
    /// camelCase request field path, when one field is at fault.
    pub field: Option<&'static str>,
    /// English detail.
    pub message: String,
}

impl StoreError {
    /// A failure of `kind`, blamed on `field` when one field is at fault.
    pub fn new(kind: ErrorKind, field: Option<&'static str>, message: impl Into<String>) -> Self {
        Self {
            kind,
            field,
            message: message.into(),
        }
    }

    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Internal, None, message)
    }

    /// The IPC result code of this failure, derived from its kind: missing
    /// wheels and profiles are `NotFound`, duplicates and limits `Conflict`,
    /// file failures `StorageError`, `Internal` is `InternalError`, and every
    /// other kind (a rejected request value) is `InvalidArgument`.
    pub const fn code(&self) -> ResultCode {
        match self.kind {
            ErrorKind::WheelNotFound | ErrorKind::ProfileNotFound => ResultCode::NotFound,
            ErrorKind::DuplicateExecutable | ErrorKind::ProfileLimit | ErrorKind::WheelLimit => {
                ResultCode::Conflict
            }
            ErrorKind::StoreWriteFailed
            | ErrorKind::StoreCorrupt
            | ErrorKind::StoreSchemaUnsupported => ResultCode::StorageError,
            ErrorKind::Internal => ResultCode::InternalError,
            _ => ResultCode::InvalidArgument,
        }
    }
}

impl From<StoreError> for ValidationIssue {
    /// The issue as reported by `ValidateProfile` and import entries: a
    /// missing field becomes the empty path.
    fn from(error: StoreError) -> Self {
        ValidationIssue {
            field: error.field.unwrap_or_default().to_owned(),
            kind: error.kind,
            message: error.message,
        }
    }
}
