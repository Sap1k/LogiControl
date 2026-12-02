// SPDX-License-Identifier: GPL-3.0-or-later

//! Opening the store: load the file, else its backup; quarantine whichever
//! exists but cannot be loaded; else start empty.

use super::{DIAGNOSTIC_AREA, ProfileStore, StoreOptions, StoreWarning};
use crate::StoreError;
use crate::document::{self, Document, LoadError, MAX_STORE_BYTES};
use crate::fsio::{self, ReadOutcome};
use logicontrol_common::Severity;
use logicontrol_protocol::ipc::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use time::OffsetDateTime;
use time::macros::format_description;

/// UTC timestamp for quarantine file names: `yyyyMMddTHHmmssZ`.
fn quarantine_stamp(now: OffsetDateTime) -> String {
    let format = format_description!("[year][month][day]T[hour][minute][second]Z");
    now.to_offset(time::UtcOffset::UTC)
        .format(format)
        .unwrap_or_else(|_| "unknown".to_owned())
}

/// Reads and loads one file; `Ok(None)` when it does not exist.
fn load_file(path: &Path) -> Result<Option<Document>, LoadError> {
    match fsio::read_bounded(path, MAX_STORE_BYTES) {
        ReadOutcome::Missing => Ok(None),
        ReadOutcome::TooLarge(size) => Err(LoadError::TooLarge(size)),
        ReadOutcome::Unreadable(error) => Err(LoadError::Unreadable(error)),
        ReadOutcome::Bytes(bytes) => document::load_bytes(&bytes).map(Some),
    }
}

/// A file that could not be loaded and was moved (or copied) aside.
struct Quarantined {
    /// `<file>: <reason>; kept as <new name>`.
    detail: String,
    kind: ErrorKind,
    kept_as: PathBuf,
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Moves `file` aside. Fails when it could be neither moved nor copied,
/// because continuing would risk overwriting it.
fn quarantine(file: &Path, error: &LoadError, stamp: &str) -> Result<Quarantined, StoreError> {
    let kind = error.error_kind();
    match fsio::quarantine(file, stamp) {
        Ok(kept_as) => Ok(Quarantined {
            detail: format!(
                "{}: {error}; kept as {}",
                display_name(file),
                display_name(&kept_as)
            ),
            kind,
            kept_as,
        }),
        Err(io) => Err(StoreError::new(
            kind,
            None,
            format!(
                "The profile store file {} could not be loaded ({error}) and could not be moved aside ({io}); refusing to continue so it is not overwritten.",
                file.display()
            ),
        )),
    }
}

/// What opening found.
struct Recovered {
    document: Document,
    /// Set when the backup was loaded in place of the primary file.
    note: Option<&'static str>,
    quarantined: Vec<Quarantined>,
}

/// Loads `primary`, else `backup`, quarantining each that exists but cannot
/// be loaded; with neither, the document is empty.
fn recover(primary: &Path, backup: &Path, stamp: &str) -> Result<Recovered, StoreError> {
    let mut quarantined = Vec::new();
    let note = match load_file(primary) {
        Ok(Some(document)) => {
            return Ok(Recovered {
                document,
                note: None,
                quarantined,
            });
        }
        Ok(None) => "The profile store was missing; loaded the backup copy.",
        Err(error) => {
            quarantined.push(quarantine(primary, &error, stamp)?);
            "Loaded the backup copy of the profile store."
        }
    };
    let (document, note) = match load_file(backup) {
        Ok(Some(document)) => (document, Some(note)),
        Ok(None) => (Document::default(), None),
        Err(error) => {
            quarantined.push(quarantine(backup, &error, stamp)?);
            (Document::default(), None)
        }
    };
    Ok(Recovered {
        document,
        note,
        quarantined,
    })
}

/// The warning for the files moved aside, if any.
fn warning(document: &Document, quarantined: Vec<Quarantined>) -> Option<StoreWarning> {
    if quarantined.is_empty() {
        return None;
    }
    let kind = if quarantined
        .iter()
        .any(|file| file.kind == ErrorKind::StoreSchemaUnsupported)
    {
        ErrorKind::StoreSchemaUnsupported
    } else {
        ErrorKind::StoreCorrupt
    };
    let outcome = if *document == Document::default() {
        "Started with an empty profile store."
    } else {
        "Loaded the backup copy instead."
    };
    let details: Vec<&str> = quarantined
        .iter()
        .map(|file| file.detail.as_str())
        .collect();
    let message = format!(
        "The saved profiles could not be loaded ({}). {outcome} The unreadable data was preserved next to the store.",
        details.join("; ")
    );
    Some(StoreWarning {
        kind,
        message,
        preserved: quarantined.into_iter().map(|file| file.kept_as).collect(),
    })
}

impl ProfileStore {
    /// Opens (or starts) the store in `directory`. The caller resolves the
    /// directory (normally `%LOCALAPPDATA%\LogiControl`); this crate never does.
    ///
    /// Loads `profiles.v2.json`, then `profiles.v2.json.bak` when the primary
    /// is missing or unreadable. Any other file (in particular a legacy
    /// `profiles.v1.json`) is ignored and never touched. A file that exists
    /// but cannot be loaded (corrupt JSON, wrong shape, larger than 4 MiB,
    /// unsupported `schemaVersion`, or rejected by
    /// [`document::validate`]) is moved aside as `<name>.corrupt-<UTC stamp>` and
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
        let diagnostics = &options.diagnostics;
        let recovered = recover(&path, &backup, &stamp).inspect_err(|error| {
            diagnostics.record(Severity::Error, DIAGNOSTIC_AREA, error.message.clone());
        })?;
        if let Some(note) = recovered.note {
            diagnostics.record(Severity::Warning, DIAGNOSTIC_AREA, note.to_owned());
        }
        let warning = warning(&recovered.document, recovered.quarantined);
        if let Some(warning) = &warning {
            diagnostics.record(Severity::Error, DIAGNOSTIC_AREA, warning.message.clone());
        }
        Ok(Self {
            path,
            options,
            write_gate: Mutex::new(()),
            state: RwLock::new(Arc::new(recovered.document)),
            warning,
        })
    }
}
