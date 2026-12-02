// SPDX-License-Identifier: GPL-3.0-or-later

//! Opening the store: loading the file or its backup, quarantining what
//! cannot be loaded, or starting empty.

use super::{DIAGNOSTIC_AREA, ProfileStore, StoreOptions, StoreWarning};
use crate::StoreError;
use crate::document::{self, Document, LoadError, MAX_STORE_BYTES};
use crate::fsio::{self, ReadOutcome};
use logicontrol_common::Severity;
use logicontrol_protocol::ipc::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use time::OffsetDateTime;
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
    let loaded = match fsio::read_bounded(path, MAX_STORE_BYTES) {
        ReadOutcome::Missing => return Candidate::Missing,
        ReadOutcome::TooLarge(size) => Err(LoadError::TooLarge(size)),
        ReadOutcome::Unreadable(error) => Err(LoadError::Unreadable(error)),
        ReadOutcome::Bytes(bytes) => document::load_bytes(&bytes),
    };
    match loaded {
        Ok(document) => Candidate::Loaded(document),
        Err(error) => Candidate::Failed(error.to_string(), error.error_kind()),
    }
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
}
