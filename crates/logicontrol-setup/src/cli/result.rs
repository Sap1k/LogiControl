// SPDX-License-Identifier: GPL-3.0-or-later

//! The result document every command produces: printed by `--json`, written
//! by `--result-file`, parsed by the control panel.

use crate::discovery::DiscoveryError;
use crate::engine::Conflict;
use crate::plan::{Plan, PlannedKey};
use crate::status::StatusReport;
use crate::value::{KeyLocation, RegValue};
use logicontrol_protocol::provider_registry as pr;
use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Process exit codes. Stable; the control panel relies on them.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
#[repr(u8)]
pub enum Outcome {
    /// 0: done (also: nothing to do).
    Success = 0,
    /// 1: unexpected failure (registry read error, I/O error after writing).
    Failure = 1,
    /// 2: the command line is wrong.
    UsageError = 2,
    /// 3: `install`/`uninstall`/`repair` needs an elevated process (the user
    /// declined UAC, or the tool was started without it). Nothing changed.
    NotElevated = 3,
    /// 4: existing entries belong to a live provider this tool did not
    /// register; re-run with `--replace-existing-provider` after the user
    /// agrees. Nothing changed.
    Conflict = 4,
    /// 5: a provider DLL is missing, not a DLL, or the wrong architecture.
    /// Nothing changed.
    ValidationError = 5,
    /// 6: a registry write failed and every write of the run was undone.
    RolledBack = 6,
    /// 7: a registry write failed and undoing it failed too; the registry may
    /// be inconsistent. The manifest and backup are kept for recovery.
    RollbackFailed = 7,
    /// 8: the manifest or backup is missing, damaged or untrustworthy, or a
    /// LogiControl registration exists without a manifest. Nothing changed.
    StateError = 8,
}

impl Outcome {
    /// The numeric exit code.
    pub const fn code(self) -> u8 {
        self as u8
    }
}

/// `format` of the result document.
pub const RESULT_FORMAT: &str = "logicontrol-setup.result";
/// `formatVersion` of the result document.
pub const RESULT_FORMAT_VERSION: u32 = 1;

/// What one [`Change`] did. Serialized in camelCase (`wroteValue`, ...); the
/// control panel parses these names.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ChangeAction {
    /// `install` wrote a value.
    WroteValue,
    /// `install` created a key.
    CreatedKey,
    /// `install` backed up and removed another provider's effect subkey.
    RemovedForeignEffect,
    /// `uninstall` wrote a value's earlier data back.
    RestoredValue,
    /// `uninstall` removed a value that did not exist before installation.
    RemovedValue,
    /// `uninstall` found a value already removed.
    ValueAlreadyGone,
    /// `uninstall` kept a value someone changed after installation.
    LeftValueAlone,
    /// `uninstall` recreated another provider's effect subkey.
    RestoredSubtree,
    /// `uninstall` did not recreate an effect subkey because something
    /// exists there now.
    LeftSubtreeAlone,
    /// `uninstall` deleted a key installation created.
    DeletedKey,
    /// `uninstall` found a created key already gone.
    KeyAlreadyGone,
    /// `uninstall` kept a created key that now holds someone else's entries.
    LeftKeyAlone,
}

impl ChangeAction {
    /// The serialized name, as in the result document.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WroteValue => "wroteValue",
            Self::CreatedKey => "createdKey",
            Self::RemovedForeignEffect => "removedForeignEffect",
            Self::RestoredValue => "restoredValue",
            Self::RemovedValue => "removedValue",
            Self::ValueAlreadyGone => "valueAlreadyGone",
            Self::LeftValueAlone => "leftValueAlone",
            Self::RestoredSubtree => "restoredSubtree",
            Self::LeftSubtreeAlone => "leftSubtreeAlone",
            Self::DeletedKey => "deletedKey",
            Self::KeyAlreadyGone => "keyAlreadyGone",
            Self::LeftKeyAlone => "leftKeyAlone",
        }
    }
}

impl std::fmt::Display for ChangeAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One registry change (or deliberate non-change) in a result.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    /// What was done.
    pub action: ChangeAction,
    /// The key.
    pub key: KeyLocation,
    /// Value name, for value changes (`""` = default value).
    pub name: Option<String>,
    /// The value written or restored, where there is one.
    pub value: Option<RegValue>,
    /// Why something was left alone.
    pub reason: Option<String>,
}

/// Which kind of [`Conflict`] a [`ConflictInfo`] describes. Serialized in
/// camelCase (`comServer`, ...).
#[derive(Copy, Clone, Eq, PartialEq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ConflictKind {
    /// [`Conflict::ComServer`].
    ComServer,
    /// [`Conflict::UnmanagedLogiControl`].
    UnmanagedLogicontrol,
    /// [`Conflict::OtherProvider`].
    OtherProvider,
    /// [`Conflict::ForeignEffects`].
    ForeignEffects,
}

/// A conflict in a result.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictInfo {
    /// What kind of entry is in the way.
    pub kind: ConflictKind,
    /// Where.
    pub key: KeyLocation,
    /// What is there now.
    pub current: String,
    /// Stale LogiControl entry (replaced without the flag).
    pub stale: bool,
    /// Plain sentence.
    pub explanation: String,
}

impl From<&Conflict> for ConflictInfo {
    fn from(conflict: &Conflict) -> Self {
        let (kind, key, current, stale) = match conflict {
            Conflict::ComServer {
                key,
                current,
                stale,
                ..
            } => (ConflictKind::ComServer, key, current.clone(), *stale),
            Conflict::UnmanagedLogiControl { key, stale } => (
                ConflictKind::UnmanagedLogicontrol,
                key,
                pr::PROVIDER_CLSID_STRING.to_owned(),
                *stale,
            ),
            Conflict::OtherProvider { key, clsid } => {
                (ConflictKind::OtherProvider, key, clsid.clone(), false)
            }
            Conflict::ForeignEffects { key, subkeys } => {
                (ConflictKind::ForeignEffects, key, subkeys.join(", "), false)
            }
        };
        Self {
            kind,
            key: key.clone(),
            current,
            stale,
            explanation: format!("{conflict}."),
        }
    }
}

/// The machine-readable outcome of any command: printed by `--json`,
/// written by `--result-file`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandResult {
    /// [`RESULT_FORMAT`].
    pub format: &'static str,
    /// [`RESULT_FORMAT_VERSION`].
    pub format_version: u32,
    /// The verb as typed (`install`, `register`, `repair`, ...), or `null`.
    pub command: Option<String>,
    /// Outcome name; matches `exitCode`.
    pub outcome: Outcome,
    /// The process exit code.
    pub exit_code: u8,
    /// One sentence for the user.
    pub summary: String,
    /// Further plain sentences, in order.
    pub messages: Vec<String>,
    /// x64 DLL used.
    pub x64_dll: Option<String>,
    /// x86 DLL used.
    pub x86_dll: Option<String>,
    /// The manifest path.
    pub manifest: Option<String>,
    /// The backup path.
    pub backup: Option<String>,
    /// Conflicts found (refused, or replaced).
    pub conflicts: Vec<ConflictInfo>,
    /// Every change made or deliberately not made.
    pub changes: Vec<Change>,
    /// DLLs that could not be found, and where the tool looked.
    pub missing_dlls: Option<DiscoveryError>,
    /// The status report (`status`).
    pub status: Option<StatusReport>,
    /// The plan (`plan`).
    pub plan: Option<PlanDocument>,
    /// Technical error details.
    pub errors: Vec<String>,
}

impl CommandResult {
    pub(super) fn new(command: Option<&str>, outcome: Outcome, summary: impl Into<String>) -> Self {
        Self {
            format: RESULT_FORMAT,
            format_version: RESULT_FORMAT_VERSION,
            command: command.map(str::to_owned),
            outcome,
            exit_code: outcome.code(),
            summary: summary.into(),
            messages: Vec::new(),
            x64_dll: None,
            x86_dll: None,
            manifest: None,
            backup: None,
            conflicts: Vec::new(),
            changes: Vec::new(),
            missing_dlls: None,
            status: None,
            plan: None,
            errors: Vec::new(),
        }
    }

    pub(super) fn set_outcome(&mut self, outcome: Outcome) {
        self.outcome = outcome;
        self.exit_code = outcome.code();
    }
}

/// What `register` would write, for `plan`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanDocument {
    /// The provider CLSID.
    pub clsid: &'static str,
    /// x64 DLL path written.
    pub x64_dll: String,
    /// x86 DLL path written.
    pub x86_dll: String,
    /// Native product IDs, in write order.
    pub product_ids: Vec<String>,
    /// `conflict-check`, `backup`, `com`, `oem-force-feedback`, `axes`, `manifest`.
    pub operation_order: [&'static str; 6],
    /// Every key and value written, in order.
    pub keys: Vec<PlannedKey>,
    /// What is backed up before writing.
    pub backup: PlanBackup,
}

/// The backup scope in a plan.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanBackup {
    /// The prior data (or absence) of every value in `keys` is recorded.
    pub prior_values_of_every_planned_value: bool,
    /// Whether each of these keys existed is recorded; the ones that did not
    /// are created and later removed again if empty.
    pub key_existence: Vec<KeyLocation>,
    /// Subkeys of these keys that LogiControl does not provide are saved in
    /// full and removed (only with `--replace-existing-provider`).
    pub foreign_effects_under: Vec<KeyLocation>,
}

/// Builds the plan document.
pub fn plan_document(plan: &Plan) -> PlanDocument {
    PlanDocument {
        clsid: pr::PROVIDER_CLSID_STRING,
        x64_dll: plan.x64_dll.clone(),
        x86_dll: plan.x86_dll.clone(),
        product_ids: pr::SUPPORTED_PRODUCT_IDS
            .iter()
            .map(|p| format!("{p:04X}"))
            .collect(),
        operation_order: [
            "conflict-check",
            "backup",
            "com",
            "oem-force-feedback",
            "axes",
            "manifest",
        ],
        keys: plan.keys.clone(),
        backup: PlanBackup {
            prior_values_of_every_planned_value: true,
            key_existence: plan.creatable_keys(),
            foreign_effects_under: plan.effects_keys(),
        },
    }
}

/// Why [`write_result_file`] wrote nothing.
#[derive(Debug, thiserror::Error)]
pub enum ResultFileError {
    /// The document could not be serialized.
    #[error(transparent)]
    Serialize(#[from] serde_json::Error),
    /// The target already exists.
    #[error("the file already exists; it is not overwritten")]
    Exists,
    /// Writing the temporary file or linking it into place failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Writes `result` to `path` atomically: the complete document appears at
/// once or not at all. `path` must not exist (an elevated process never
/// overwrites a file a caller pointed it at); the caller picks a fresh name.
pub fn write_result_file(path: &Path, result: &CommandResult) -> Result<(), ResultFileError> {
    let mut bytes = serde_json::to_vec_pretty(result)?;
    bytes.push(b'\n');
    if path.exists() {
        return Err(ResultFileError::Exists);
    }
    let mut temp_name = path.as_os_str().to_owned();
    temp_name.push(format!(".{}.tmp", std::process::id()));
    let temp = PathBuf::from(temp_name);
    let write = || -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()
    };
    let outcome = write().and_then(|()| std::fs::hard_link(&temp, path));
    let _ = std::fs::remove_file(&temp);
    Ok(outcome?)
}

pub(super) fn change(
    action: ChangeAction,
    key: &KeyLocation,
    name: Option<&str>,
    value: Option<&RegValue>,
    reason: Option<String>,
) -> Change {
    Change {
        action,
        key: key.clone(),
        name: name.map(str::to_owned),
        value: value.cloned(),
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_action_names_match_the_serialized_names() {
        use ChangeAction::*;
        for action in [
            WroteValue,
            CreatedKey,
            RemovedForeignEffect,
            RestoredValue,
            RemovedValue,
            ValueAlreadyGone,
            LeftValueAlone,
            RestoredSubtree,
            LeftSubtreeAlone,
            DeletedKey,
            KeyAlreadyGone,
            LeftKeyAlone,
        ] {
            assert_eq!(
                serde_json::to_value(action).unwrap(),
                serde_json::Value::from(action.as_str())
            );
        }
    }
}
