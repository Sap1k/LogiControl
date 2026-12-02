// SPDX-License-Identifier: GPL-3.0-or-later

//! The read-only commands, `plan` and `status`.

use super::args::{PlanArgs, StatusArgs};
use super::dlls::{absolute, inspect_dll, resolve_dlls};
use super::result::{CommandResult, Outcome, plan_document};
use super::{Host, state_dir};
use crate::discovery;
use crate::plan::Plan;
use crate::status::{self, StatusInputs};

pub(super) fn run_plan(
    command: Option<&str>,
    args: &PlanArgs,
    host: &mut dyn Host,
) -> CommandResult {
    let (x64, x86, note) = match resolve_dlls(&args.dlls, host) {
        Ok((x64, x86)) => (x64, x86, None),
        Err(error) => {
            // A plan does not need the files: fall back to the packaged names.
            let dir = host.executable_dir().unwrap_or_default();
            let x64 = args
                .dlls
                .x64
                .as_deref()
                .and_then(|p| absolute(p).ok())
                .unwrap_or_else(|| dir.join(discovery::PACKAGED_X64).display().to_string());
            let x86 = args
                .dlls
                .x86
                .as_deref()
                .and_then(|p| absolute(p).ok())
                .unwrap_or_else(|| dir.join(discovery::PACKAGED_X86).display().to_string());
            (x64, x86, Some(error))
        }
    };
    let plan = Plan::new(&x64, &x86);
    let mut result = CommandResult::new(
        command,
        Outcome::Success,
        "This is what install would write; nothing was changed.",
    );
    if let Some(note) = note {
        result.messages.push(format!(
            "{note} The plan uses the packaged file names instead."
        ));
    }
    result.x64_dll = Some(x64);
    result.x86_dll = Some(x86);
    result.plan = Some(plan_document(&plan));
    result
}

pub(super) fn run_status(
    command: Option<&str>,
    args: &StatusArgs,
    host: &mut dyn Host,
) -> CommandResult {
    let state = match state_dir(args.state_dir.as_deref(), host) {
        Ok(state) => state,
        Err(error) => {
            let mut result = CommandResult::new(
                command,
                Outcome::Failure,
                "The installation record could not be located.",
            );
            result.errors.push(error.to_string());
            return result;
        }
    };
    let expected = resolve_dlls(&args.dlls, host).ok();
    let report = status::status(
        host.registry(),
        &state,
        &StatusInputs {
            check_dll: &inspect_dll,
            expected_dlls: expected.clone(),
        },
    );
    let outcome = if report.state == status::InstallState::Unknown {
        Outcome::Failure
    } else {
        Outcome::Success
    };
    let mut result = CommandResult::new(command, outcome, report.summary.clone());
    result.messages = report.details.clone();
    if let Some((x64, x86)) = expected {
        result.x64_dll = Some(x64);
        result.x86_dll = Some(x86);
    }
    result.manifest = Some(state.manifest_path().display().to_string());
    result.status = Some(report);
    result
}
