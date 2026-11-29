// SPDX-License-Identifier: GPL-3.0-or-later

//! The manifest (what this tool wrote) and the backup (what was there before),
//! and the directory that holds them.
//!
//! Both are this tool's own serde formats with a `format` name and
//! `format_version`; nothing reads or writes the legacy PowerShell files.

use crate::plan::Plan;
use crate::registry::KeyTree;
use crate::value::{KeyLocation, RegValue, hex};
use logicontrol_protocol::provider_registry as pr;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// `format` field of the manifest.
pub const MANIFEST_FORMAT: &str = "logicontrol-setup.manifest";
/// `format` field of a backup.
pub const BACKUP_FORMAT: &str = "logicontrol-setup.backup";
/// Version of both formats. A file with any other version is refused.
pub const FORMAT_VERSION: u32 = 1;
/// The manifest's file name in the state directory.
pub const MANIFEST_FILE: &str = "manifest.json";
/// Largest manifest or backup file accepted, in bytes.
pub const MAX_STATE_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Whether the registry writes the manifest describes finished.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestState {
    /// Written before the first registry write; the run did not finish (or
    /// is still running). Everything listed may or may not have been written.
    Pending,
    /// Every listed write succeeded.
    Complete,
}

/// The backup a manifest relies on.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupRef {
    /// File name inside the state directory (no directory components).
    pub file: String,
    /// SHA-256 of the file's bytes, lowercase hex.
    pub sha256: String,
}

/// A value this tool wrote and owns while it is unchanged.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnedValue {
    /// The key.
    pub key: KeyLocation,
    /// Value name (`""` = default value).
    pub name: String,
    /// What was written.
    pub value: RegValue,
}

/// Everything `register` wrote, and where the prior state is kept.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Always [`MANIFEST_FORMAT`].
    pub format: String,
    /// Always [`FORMAT_VERSION`].
    pub format_version: u32,
    /// Pending until every write succeeded.
    pub state: ManifestState,
    /// Version of the tool that wrote it.
    pub tool_version: String,
    /// RFC 3339 UTC time of the registration.
    pub registered_at: String,
    /// The provider CLSID (registry form).
    pub clsid: String,
    /// The x64 DLL path written to the 64-bit view.
    pub x64_dll: String,
    /// The x86 DLL path written to the 32-bit view.
    pub x86_dll: String,
    /// The backup holding the state before the first registration.
    pub backup: BackupRef,
    /// Keys that did not exist and were created by this tool, parents first.
    pub created_keys: Vec<KeyLocation>,
    /// Values written by this tool, in write order.
    pub values: Vec<OwnedValue>,
    /// Another provider's `Effects` subkeys removed by
    /// `--replace-existing-provider`; their contents are in the backup.
    pub removed_subtrees: Vec<KeyLocation>,
}

/// The state of one value before the first registration.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriorValue {
    /// The key.
    pub key: KeyLocation,
    /// Value name (`""` = default value).
    pub name: String,
    /// The value that was there, or `null` if there was none.
    pub prior: Option<RegValue>,
}

/// Whether a key existed when the backup was taken (for manual recovery).
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriorKey {
    /// The key.
    pub key: KeyLocation,
    /// It existed.
    pub existed: bool,
}

/// A removed subtree and its full contents.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriorTree {
    /// Where it was.
    pub key: KeyLocation,
    /// Every value and subkey it held.
    pub tree: KeyTree,
}

/// The state of everything a registration touches, as it was before this
/// tool first wrote it. Written and flushed before the first registry write.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Backup {
    /// Always [`BACKUP_FORMAT`].
    pub format: String,
    /// Always [`FORMAT_VERSION`].
    pub format_version: u32,
    /// RFC 3339 UTC time the backup was written.
    pub created_at: String,
    /// Prior state of every value the registration writes.
    pub values: Vec<PriorValue>,
    /// Which of the keys the registration may create existed.
    pub keys: Vec<PriorKey>,
    /// Subtrees the registration removes.
    pub removed_subtrees: Vec<PriorTree>,
}

impl Backup {
    /// The prior value recorded for `key`/`name`.
    pub fn prior(&self, key: &KeyLocation, name: &str) -> Option<&PriorValue> {
        self.values
            .iter()
            .find(|p| p.key.identity() == key.identity() && p.name.eq_ignore_ascii_case(name))
    }

    /// The tree recorded for `key`.
    pub fn tree(&self, key: &KeyLocation) -> Option<&KeyTree> {
        self.removed_subtrees
            .iter()
            .find(|p| p.key.identity() == key.identity())
            .map(|p| &p.tree)
    }
}

impl Manifest {
    /// The owned value at `key`/`name`.
    pub fn owned(&self, key: &KeyLocation, name: &str) -> Option<&OwnedValue> {
        self.values
            .iter()
            .find(|o| o.key.identity() == key.identity() && o.name.eq_ignore_ascii_case(name))
    }

    /// Whether this tool created `key`.
    pub fn created(&self, key: &KeyLocation) -> bool {
        self.created_keys
            .iter()
            .any(|k| k.identity() == key.identity())
    }
}

/// A problem with the state directory or its files.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum StateError {
    /// A file could not be read or written.
    Io {
        /// The file or directory.
        path: PathBuf,
        /// The OS error.
        message: String,
    },
    /// A file is not valid JSON of the expected shape.
    Corrupt {
        /// The file.
        path: PathBuf,
        /// The parse error.
        message: String,
    },
    /// A file has a different format name or version.
    Unsupported {
        /// The file.
        path: PathBuf,
        /// What it declares.
        found: String,
    },
    /// The backup a manifest names is missing or does not match its hash.
    BackupMismatch {
        /// The backup file.
        path: PathBuf,
        /// What is wrong.
        message: String,
    },
    /// The manifest claims something this tool would never have written.
    Tampered {
        /// The manifest.
        path: PathBuf,
        /// What is wrong.
        message: String,
    },
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, message } => write!(f, "{}: {message}", path.display()),
            Self::Corrupt { path, message } => {
                write!(f, "{} is not a valid state file: {message}", path.display())
            }
            Self::Unsupported { path, found } => write!(
                f,
                "{} has format {found}; this tool reads only {MANIFEST_FORMAT}/{BACKUP_FORMAT} version {FORMAT_VERSION}",
                path.display()
            ),
            Self::BackupMismatch { path, message } => {
                write!(f, "backup {}: {message}", path.display())
            }
            Self::Tampered { path, message } => write!(
                f,
                "{} does not describe a registration this tool could have made: {message}",
                path.display()
            ),
        }
    }
}

/// The directory holding the manifest and backups.
#[derive(Clone, Debug)]
pub struct StateDir {
    root: PathBuf,
}

/// Current UTC time in RFC 3339.
pub fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".to_owned())
}

fn io_error(path: &Path, error: std::io::Error) -> StateError {
    StateError::Io {
        path: path.to_owned(),
        message: error.to_string(),
    }
}

/// SHA-256 of `bytes`, lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(&Sha256::digest(bytes))
}

impl StateDir {
    /// A state directory at `root` (created on first write).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Path of the manifest.
    pub fn manifest_path(&self) -> PathBuf {
        self.root.join(MANIFEST_FILE)
    }

    /// Path of a backup named in a manifest.
    pub fn backup_path(&self, file: &str) -> PathBuf {
        self.root.join(file)
    }

    fn read_bounded(path: &Path) -> Result<Option<Vec<u8>>, StateError> {
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io_error(path, error)),
        };
        if metadata.len() > MAX_STATE_FILE_BYTES {
            return Err(StateError::Corrupt {
                path: path.to_owned(),
                message: format!("larger than {MAX_STATE_FILE_BYTES} bytes"),
            });
        }
        fs::read(path).map(Some).map_err(|e| io_error(path, e))
    }

    /// The manifest's raw bytes, if it exists (used to put it back on rollback).
    pub fn manifest_bytes(&self) -> Result<Option<Vec<u8>>, StateError> {
        Self::read_bounded(&self.manifest_path())
    }

    /// Reads and checks the manifest; `None` if there is none.
    pub fn load_manifest(&self) -> Result<Option<Manifest>, StateError> {
        let path = self.manifest_path();
        let Some(bytes) = Self::read_bounded(&path)? else {
            return Ok(None);
        };
        let manifest: Manifest = parse(&path, &bytes, MANIFEST_FORMAT)?;
        Ok(Some(manifest))
    }

    /// Reads the backup `manifest` names and checks it against the recorded hash.
    pub fn load_backup(&self, manifest: &Manifest) -> Result<Backup, StateError> {
        let name = &manifest.backup.file;
        if !is_backup_file_name(name) {
            return Err(StateError::Tampered {
                path: self.manifest_path(),
                message: format!("backup file name {name:?} is not a plain backup-*.json name"),
            });
        }
        let path = self.backup_path(name);
        let bytes = Self::read_bounded(&path)?.ok_or_else(|| StateError::BackupMismatch {
            path: path.clone(),
            message: "the file is missing".to_owned(),
        })?;
        if !sha256_hex(&bytes).eq_ignore_ascii_case(&manifest.backup.sha256) {
            return Err(StateError::BackupMismatch {
                path,
                message: "its SHA-256 does not match the manifest (modified or corrupted)"
                    .to_owned(),
            });
        }
        parse(&path, &bytes, BACKUP_FORMAT)
    }

    fn ensure_root(&self) -> Result<(), StateError> {
        fs::create_dir_all(&self.root).map_err(|e| io_error(&self.root, e))
    }

    /// Writes a new backup file and flushes it to disk. Returns its reference.
    pub fn write_backup(&self, backup: &Backup) -> Result<BackupRef, StateError> {
        self.ensure_root()?;
        let bytes = to_json(backup);
        let stamp = time::OffsetDateTime::now_utc()
            .format(time::macros::format_description!(
                "[year][month][day]T[hour][minute][second]Z"
            ))
            .unwrap_or_else(|_| "unknown".to_owned());
        for attempt in 0u32..1000 {
            let file = if attempt == 0 {
                format!("backup-{stamp}.json")
            } else {
                format!("backup-{stamp}-{attempt}.json")
            };
            let path = self.backup_path(&file);
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut handle) => {
                    handle
                        .write_all(&bytes)
                        .and_then(|()| handle.sync_all())
                        .map_err(|e| io_error(&path, e))?;
                    return Ok(BackupRef {
                        file,
                        sha256: sha256_hex(&bytes),
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(io_error(&path, error)),
            }
        }
        Err(StateError::Io {
            path: self.root.clone(),
            message: "could not choose a new backup file name".to_owned(),
        })
    }

    /// Replaces the manifest atomically (write, flush, rename).
    pub fn write_manifest(&self, manifest: &Manifest) -> Result<(), StateError> {
        self.write_manifest_bytes(&to_json(manifest))
    }

    /// Replaces the manifest with `bytes` atomically.
    pub fn write_manifest_bytes(&self, bytes: &[u8]) -> Result<(), StateError> {
        self.ensure_root()?;
        let path = self.manifest_path();
        let temp = self.root.join(format!("{MANIFEST_FILE}.tmp"));
        let mut handle = fs::File::create(&temp).map_err(|e| io_error(&temp, e))?;
        handle
            .write_all(bytes)
            .and_then(|()| handle.sync_all())
            .map_err(|e| io_error(&temp, e))?;
        drop(handle);
        fs::rename(&temp, &path).map_err(|e| io_error(&path, e))
    }

    /// Deletes the manifest (succeeds if it is absent).
    pub fn remove_manifest(&self) -> Result<(), StateError> {
        remove_if_present(&self.manifest_path())
    }

    /// Deletes a backup file (succeeds if it is absent).
    pub fn remove_backup(&self, backup: &BackupRef) -> Result<(), StateError> {
        remove_if_present(&self.backup_path(&backup.file))
    }
}

fn remove_if_present(path: &Path) -> Result<(), StateError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(path, error)),
    }
}

fn is_backup_file_name(name: &str) -> bool {
    name.starts_with("backup-")
        && name.ends_with(".json")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
        && !name.contains("..")
}

fn to_json<T: Serialize>(value: &T) -> Vec<u8> {
    // Serialising these plain structs cannot fail (string keys, no maps with
    // non-string keys); fall back to an empty document rather than panic.
    let mut bytes = serde_json::to_vec_pretty(value).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

#[derive(Deserialize)]
struct Header {
    format: String,
    format_version: u32,
}

fn parse<T: for<'de> Deserialize<'de>>(
    path: &Path,
    bytes: &[u8],
    format: &str,
) -> Result<T, StateError> {
    let corrupt = |error: serde_json::Error| StateError::Corrupt {
        path: path.to_owned(),
        message: error.to_string(),
    };
    let header: Header = serde_json::from_slice(bytes).map_err(corrupt)?;
    if header.format != format || header.format_version != FORMAT_VERSION {
        return Err(StateError::Unsupported {
            path: path.to_owned(),
            found: format!("{} version {}", header.format, header.format_version),
        });
    }
    serde_json::from_slice(bytes).map_err(corrupt)
}

/// Checks that `manifest` and `backup` describe only what a registration for
/// the manifest's DLL paths writes, and returns that plan.
///
/// The state directory is trusted only after this: a manifest that claims a
/// value with data the plan would not write, a key outside the plan's
/// lineage, or a subtree outside an `Effects` key is refused.
pub fn validate(
    state: &StateDir,
    manifest: &Manifest,
    backup: &Backup,
) -> Result<Plan, StateError> {
    let tampered = |message: String| StateError::Tampered {
        path: state.manifest_path(),
        message,
    };
    if manifest.clsid != pr::PROVIDER_CLSID_STRING {
        return Err(tampered(format!(
            "CLSID {} is not LogiControl's {}",
            manifest.clsid,
            pr::PROVIDER_CLSID_STRING
        )));
    }
    let plan = Plan::new(&manifest.x64_dll, &manifest.x86_dll);
    let mut seen = BTreeSet::new();
    for owned in &manifest.values {
        if plan.value_at(&owned.key, &owned.name) != Some(&owned.value) {
            return Err(tampered(format!(
                "value {:?} at {} with data {} is not part of the registration",
                owned.name,
                owned.key,
                owned.value.display_data()
            )));
        }
        if !seen.insert((owned.key.identity(), owned.name.to_ascii_lowercase())) {
            return Err(tampered(format!(
                "value {:?} at {} is listed twice",
                owned.name, owned.key
            )));
        }
        if backup.prior(&owned.key, &owned.name).is_none() {
            return Err(tampered(format!(
                "the backup has no prior state for value {:?} at {}",
                owned.name, owned.key
            )));
        }
    }
    let creatable: BTreeSet<_> = plan
        .creatable_keys()
        .iter()
        .map(KeyLocation::identity)
        .collect();
    for key in &manifest.created_keys {
        if !creatable.contains(&key.identity()) {
            return Err(tampered(format!(
                "created key {key} is outside the registration"
            )));
        }
    }
    let effects: BTreeSet<_> = plan
        .effects_keys()
        .iter()
        .map(KeyLocation::identity)
        .collect();
    for key in &manifest.removed_subtrees {
        let under_effects = key
            .parent()
            .is_some_and(|parent| effects.contains(&parent.identity()));
        let planned = pr::EFFECT_REGISTRATIONS
            .iter()
            .any(|e| e.guid_string.eq_ignore_ascii_case(key.leaf()));
        if !under_effects || planned {
            return Err(tampered(format!(
                "removed subtree {key} is not another provider's effect key"
            )));
        }
        if backup.tree(key).is_none() {
            return Err(tampered(format!("the backup has no contents for {key}")));
        }
    }
    Ok(plan)
}
