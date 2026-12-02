// SPDX-License-Identifier: GPL-3.0-or-later

//! `install` (and its spellings `register` and `repair`).

use super::args::InstallArgs;
use super::dlls::{resolve_dlls, validate_dlls};
use super::result::{ChangeAction, CommandResult, ConflictInfo, Outcome, change};
use super::{Host, require_elevation, state_dir};
use crate::engine::{self, RegisterError, RegisterOptions};
use crate::plan::Plan;
use crate::status;
use logicontrol_protocol::provider_registry as pr;
use std::path::Path;

/// The remedy for a live registration of LogiControl's CLSID that this tool has
/// no record of, which the old development script leaves behind.
const DEV_SCRIPT_REMEDY: &str = "This is most likely a registration made by the old development script Register-Development.ps1 (from the earlier C++ provider, kept on the repository's `old` branch). To continue, either run its counterpart Unregister-Development.ps1 from an elevated PowerShell and then install again, or install again with --replace-existing-provider: the existing entries are backed up first and are put back by uninstall.";
/// The remedy for another provider's registration.
const OTHER_REMEDY: &str = "Another force-feedback provider is registered for these wheels. Install again with --replace-existing-provider to replace it: its entries are backed up first and are put back exactly by uninstall.";

pub(super) fn run_install(
    command: Option<&str>,
    args: &InstallArgs,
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
                "The folder for the installation record could not be located, so nothing was changed.",
            );
            result.errors.push(error.to_string());
            return result;
        }
    };
    let (x64, x86) = match resolve_dlls(&args.dlls, host) {
        Ok(paths) => paths,
        Err(error) => {
            let mut result = CommandResult::new(
                command,
                Outcome::ValidationError,
                "The provider DLLs could not be found, so nothing was changed.",
            );
            result.messages.push(error.to_string());
            result.missing_dlls = error.into_missing();
            return result;
        }
    };
    let mut result = CommandResult::new(command, Outcome::Success, "");
    result.x64_dll = Some(x64.clone());
    result.x86_dll = Some(x86.clone());
    result.manifest = Some(state.manifest_path().display().to_string());
    let problems = validate_dlls(&x64, &x86);
    if !problems.is_empty() {
        result.set_outcome(Outcome::ValidationError);
        result.summary = "The provider DLLs cannot be used, so nothing was changed.".to_owned();
        result.messages = problems;
        return result;
    }
    let plan = Plan::new(&x64, &x86);
    let exists = |path: &str| Path::new(path).is_file();
    let outcome = engine::register(
        host.registry(),
        &state,
        &plan,
        RegisterOptions {
            replace_existing_provider: args.replace_existing_provider,
            dll_exists: &exists,
        },
    );
    match outcome {
        Ok(report) => {
            result.summary = format!(
                "The LogiControl force-feedback provider is installed for 64-bit games ({x64}) and 32-bit games ({x86})."
            );
            result.backup = Some(report.backup.display().to_string());
            result.conflicts = report.replaced.iter().map(ConflictInfo::from).collect();
            let wheels: Vec<&str> = pr::SUPPORTED_PRODUCT_IDS
                .iter()
                .map(|p| status::wheel_names(*p).0)
                .collect();
            result.messages.push(format!(
                "It is registered for the {} wheel modes, for all users and for this user account.",
                wheels.join(", ")
            ));
            if report.written.is_empty() && report.created_keys.is_empty() {
                result.messages.push(
                    "Everything was already registered exactly like this; nothing needed to change."
                        .to_owned(),
                );
            } else {
                result.messages.push(format!(
                    "{} registry values were written and {} new registry keys were created{}.",
                    report.written.len(),
                    report.created_keys.len(),
                    if report.unchanged > 0 {
                        format!(
                            "; {} values already had the right data and were left as they were",
                            report.unchanged
                        )
                    } else {
                        String::new()
                    }
                ));
            }
            if report.updated_existing {
                result.messages.push("An earlier installation by this tool was updated; uninstall still restores the state from before the first installation.".to_owned());
            }
            for conflict in &report.replaced {
                result.messages.push(if conflict.is_stale() {
                    format!("Replaced an old LogiControl entry whose DLL no longer exists: {conflict}. It was backed up first.")
                } else {
                    format!("Replaced, as requested with --replace-existing-provider: {conflict}. It was backed up first and uninstall puts it back.")
                });
            }
            result.messages.push(format!(
                "The earlier state of every entry is saved in {}; uninstall uses it to put things back as they were.",
                report.backup.display()
            ));
            for key in &report.created_keys {
                result
                    .changes
                    .push(change(ChangeAction::CreatedKey, key, None, None, None));
            }
            for key in &report.removed_subtrees {
                result.changes.push(change(
                    ChangeAction::RemovedForeignEffect,
                    key,
                    None,
                    None,
                    Some("not a LogiControl effect; backed up and removed".to_owned()),
                ));
            }
            for (key, name, value) in &report.written {
                result.changes.push(change(
                    ChangeAction::WroteValue,
                    key,
                    Some(name),
                    Some(value),
                    None,
                ));
            }
        }
        Err(error) => install_error(&mut result, error),
    }
    result
}

fn install_error(result: &mut CommandResult, error: RegisterError) {
    match error {
        RegisterError::State(error) => {
            result.set_outcome(Outcome::StateError);
            result.summary = "The installation record could not be used, so nothing was changed in the registry.".to_owned();
            result.messages.push(format!("{error}."));
            result.messages.push("If the record is damaged, inspect or remove the state folder before installing again.".to_owned());
        }
        RegisterError::Read(error) => {
            result.set_outcome(Outcome::Failure);
            result.summary = "The registry could not be read, so nothing was changed.".to_owned();
            result.errors.push(error.to_string());
        }
        RegisterError::Conflict(conflicts) => {
            result.set_outcome(Outcome::Conflict);
            result.summary = "Existing force-feedback entries belong to a registration this installer did not make, so nothing was changed.".to_owned();
            for conflict in &conflicts {
                if !conflict.is_stale() {
                    result.messages.push(format!("{conflict}."));
                }
            }
            if conflicts
                .iter()
                .any(|c| c.is_legacy_logicontrol() && !c.is_stale())
            {
                result.messages.push(DEV_SCRIPT_REMEDY.to_owned());
            }
            if conflicts.iter().any(|c| !c.is_legacy_logicontrol()) {
                result.messages.push(OTHER_REMEDY.to_owned());
            }
            result.conflicts = conflicts.iter().map(ConflictInfo::from).collect();
        }
        RegisterError::RolledBack { cause } => {
            result.set_outcome(Outcome::RolledBack);
            result.summary = "Installation failed part-way, and every change it had made was undone; the registry is as it was before.".to_owned();
            result
                .messages
                .push(format!("The step that failed: {cause}."));
            result.errors.push(cause.to_string());
        }
        RegisterError::RollbackFailed(failure) => {
            let engine::RollbackFailure {
                cause,
                rollback_errors,
                manifest,
                backup,
            } = *failure;
            result.set_outcome(Outcome::RollbackFailed);
            result.summary = "Installation failed part-way and its changes could not all be undone; the registry may be partly changed.".to_owned();
            result
                .messages
                .push(format!("The step that failed: {cause}."));
            for error in &rollback_errors {
                result.messages.push(format!("Could not undo: {error}."));
            }
            result.messages.push(format!(
                "The earlier state is saved in {} and the attempted changes are listed in {}. Running uninstall removes what was written and puts the saved state back.",
                backup.display(),
                manifest.display()
            ));
            result.backup = Some(backup.display().to_string());
            result.errors.push(cause.to_string());
            result
                .errors
                .extend(rollback_errors.iter().map(ToString::to_string));
        }
        RegisterError::Finalise(error) => {
            result.set_outcome(Outcome::Failure);
            result.summary =
                "The provider was registered, but the installation record could not be completed."
                    .to_owned();
            result
                .messages
                .push(format!("{error}. Run repair to finish it."));
        }
    }
}
