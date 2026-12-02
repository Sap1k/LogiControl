// SPDX-License-Identifier: GPL-3.0-or-later

//! `uninstall` (and its spelling `unregister`).

use super::args::UninstallArgs;
use super::result::{ChangeAction, CommandResult, Outcome, change};
use super::{Host, require_elevation, state_dir};
use crate::engine::{self, KeyOutcome, TreeOutcome, UnregisterError, ValueOutcome};
use crate::registry::display_value_name;

pub(super) fn run_uninstall(
    command: Option<&str>,
    args: &UninstallArgs,
    host: &mut dyn Host,
) -> CommandResult {
    if let Some(refusal) = require_elevation(command, host) {
        return refusal;
    }
    let state = match state_dir(args.state_dir.as_deref(), host) {
        Ok(state) => state,
        Err(error) => {
            let mut result = CommandResult::new(
                command,
                Outcome::Failure,
                "The installation record could not be located, so nothing was changed.",
            );
            result.errors.push(error.to_string());
            return result;
        }
    };
    let mut result = CommandResult::new(command, Outcome::Success, "");
    result.manifest = Some(state.manifest_path().display().to_string());
    let (report, errors) = match engine::unregister(host.registry(), &state) {
        Ok(report) => (report, Vec::new()),
        Err(UnregisterError::State(error)) => {
            result.set_outcome(Outcome::StateError);
            result.summary =
                "The installation record could not be trusted, so nothing was removed.".to_owned();
            result.messages.push(format!("{error}."));
            result.messages.push("Uninstall only removes what the record proves this installer wrote. Restore or remove the record, or clean up manually using the backup files in the same folder.".to_owned());
            return result;
        }
        Err(UnregisterError::Unmanaged(keys)) => {
            result.set_outcome(Outcome::StateError);
            result.summary = "LogiControl's provider is registered, but not by this installer, so nothing was removed.".to_owned();
            for key in &keys {
                result.messages.push(format!(
                    "{key} belongs to a LogiControl registration this installer has no record of."
                ));
            }
            result.messages.push("If it was made by the old development script Register-Development.ps1 (on the repository's `old` branch), remove it with its counterpart Unregister-Development.ps1 from an elevated PowerShell.".to_owned());
            return result;
        }
        Err(UnregisterError::Read(error)) => {
            result.set_outcome(Outcome::Failure);
            result.summary = "The registry could not be read, so nothing was removed.".to_owned();
            result.errors.push(error.to_string());
            return result;
        }
        Err(UnregisterError::Partial { errors, report }) => (*report, errors),
    };
    if report.nothing_registered {
        result.summary =
            "The LogiControl force-feedback provider is not installed; there was nothing to remove."
                .to_owned();
        return result;
    }
    result.backup = report.backup.as_ref().map(|p| p.display().to_string());
    let mut removed = 0;
    let mut restored = Vec::new();
    let mut left = Vec::new();
    for (key, name, outcome) in &report.values {
        let shown = display_value_name(name);
        match outcome {
            ValueOutcome::Removed => {
                removed += 1;
                result.changes.push(change(
                    ChangeAction::RemovedValue,
                    key,
                    Some(name),
                    None,
                    None,
                ));
            }
            ValueOutcome::Restored(prior) => {
                restored.push(format!("{key} {shown}"));
                result.changes.push(change(
                    ChangeAction::RestoredValue,
                    key,
                    Some(name),
                    Some(prior),
                    None,
                ));
            }
            ValueOutcome::AlreadyAbsent => {
                result.changes.push(change(
                    ChangeAction::ValueAlreadyGone,
                    key,
                    Some(name),
                    None,
                    Some("someone had already removed it".to_owned()),
                ));
            }
            ValueOutcome::LeftAlone { current, recorded } => {
                let reason = format!(
                    "it was changed after installation (it is now {}, installation wrote {}), so it belongs to whoever changed it",
                    current.display_data(),
                    recorded.display_data()
                );
                left.push(format!("Left {key} {shown} alone: {reason}."));
                result.changes.push(change(
                    ChangeAction::LeftValueAlone,
                    key,
                    Some(name),
                    Some(current),
                    Some(reason),
                ));
            }
        }
    }
    for (key, outcome) in &report.subtrees {
        match outcome {
            TreeOutcome::Restored => {
                restored.push(format!("{key} (another provider's effect)"));
                result
                    .changes
                    .push(change(ChangeAction::RestoredSubtree, key, None, None, None));
            }
            TreeOutcome::LeftAlone => {
                let reason =
                    "something new exists there now, so the saved copy was not put back".to_owned();
                left.push(format!("Left {key} alone: {reason}."));
                result.changes.push(change(
                    ChangeAction::LeftSubtreeAlone,
                    key,
                    None,
                    None,
                    Some(reason),
                ));
            }
        }
    }
    let mut deleted = 0;
    for (key, outcome) in &report.keys {
        match outcome {
            KeyOutcome::Deleted => {
                deleted += 1;
                result
                    .changes
                    .push(change(ChangeAction::DeletedKey, key, None, None, None));
            }
            KeyOutcome::AlreadyAbsent => {
                result
                    .changes
                    .push(change(ChangeAction::KeyAlreadyGone, key, None, None, None));
            }
            KeyOutcome::LeftAlone { values, subkeys } => {
                let reason = format!(
                    "installation created it, but it now holds {values} value(s) and {subkeys} subkey(s) that installation did not write, so it was kept"
                );
                left.push(format!("Kept {key}: {reason}."));
                result.changes.push(change(
                    ChangeAction::LeftKeyAlone,
                    key,
                    None,
                    None,
                    Some(reason),
                ));
            }
        }
    }
    if errors.is_empty() {
        result.summary = if left.is_empty() {
            "The LogiControl force-feedback provider was uninstalled and the registry is back to how it was before installation.".to_owned()
        } else {
            "The LogiControl force-feedback provider was uninstalled; a few entries changed by someone else since installation were left in place.".to_owned()
        };
    } else {
        result.set_outcome(Outcome::Failure);
        result.summary =
            "Uninstall could not finish; run it again to retry the remaining steps.".to_owned();
        for error in &errors {
            result.messages.push(format!("This step failed: {error}."));
            result.errors.push(error.to_string());
        }
    }
    if removed > 0 {
        result.messages.push(format!(
            "Removed the {removed} registry values that installation had added."
        ));
    }
    if !restored.is_empty() {
        let list = if restored.len() <= 8 {
            format!(": {}", restored.join("; "))
        } else {
            String::new()
        };
        result.messages.push(format!(
            "Put {} entries back to how they were before installation{list}. This is expected: installation saved them and uninstall restores them.",
            restored.len()
        ));
    }
    if deleted > 0 {
        result.messages.push(format!(
            "Deleted the {deleted} registry keys that installation had created and that are now empty."
        ));
    }
    result.messages.extend(left);
    if let Some(backup) = &result.backup {
        result.messages.push(format!(
            "The backup taken at installation is kept at {backup}."
        ));
    }
    result
}
