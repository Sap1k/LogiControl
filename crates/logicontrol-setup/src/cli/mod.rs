// SPDX-License-Identifier: GPL-3.0-or-later

//! Command line: argument parsing, the result document, human output and
//! exit codes. The system (registry, elevation, paths) comes in through
//! [`Host`], so the whole command line is testable on the fake registry.
//!
//! - `args`: the command-line definition and its usage errors;
//! - `result`: the result document, and its atomic write to `--result-file`;
//! - `dlls`: which provider DLLs to use, and whether they are usable;
//! - `query`, `install`, `uninstall`: the command runners;
//! - `human`: the human-readable output.

mod args;
mod dlls;
mod human;
mod install;
mod query;
mod result;
mod uninstall;

pub use dlls::{inspect_dll, validate_dlls};
pub use result::{
    Change, ChangeAction, CommandResult, ConflictInfo, ConflictKind, Outcome, PlanBackup,
    PlanDocument, RESULT_FORMAT, RESULT_FORMAT_VERSION, ResultFileError, plan_document,
    write_result_file,
};

use crate::registry::Registry;
use crate::state::StateDir;
use crate::win32::SystemError;
use args::{Args, USAGE, Verb, parse, sniff_result_file};
use human::print_human;
use install::run_install;
use query::{run_plan, run_status};
use std::io::Write;
use std::path::{Path, PathBuf};
use uninstall::run_uninstall;

/// The system the command line runs against.
pub trait Host {
    /// Whether the process is elevated.
    fn is_elevated(&self) -> Result<bool, SystemError>;
    /// The default state directory.
    fn default_state_dir(&self) -> Result<PathBuf, SystemError>;
    /// The directory DLLs are looked for in by default.
    fn executable_dir(&self) -> Option<PathBuf>;
    /// The registry.
    fn registry(&mut self) -> &mut dyn Registry;
}

/// Runs the command line. Returns the result (its `exit_code` is the process
/// exit code). Human output goes to `out`/`err` unless `--quiet`; `--json`
/// prints the result document instead.
pub fn run(
    args: &[String],
    host: &mut dyn Host,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> CommandResult {
    let (verb, args) = match parse(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            let mut result = CommandResult::new(
                args.first().map(String::as_str),
                Outcome::UsageError,
                format!("The command line is not valid: {message}."),
            );
            result
                .messages
                .push("Run logicontrol-setup help for usage.".to_owned());
            if let Some(path) = sniff_result_file(args) {
                report_result_file(&path, &result, err);
            }
            let _ = writeln!(err, "{}\n\n{USAGE}", result.summary);
            return result;
        }
    };
    let command = Some(args.command.as_str());
    let result = match verb {
        Verb::Help => {
            let _ = write!(out, "{USAGE}");
            return CommandResult::new(command, Outcome::Success, "Printed usage.");
        }
        Verb::Version => {
            let _ = writeln!(out, "logicontrol-setup {}", env!("CARGO_PKG_VERSION"));
            return CommandResult::new(command, Outcome::Success, "Printed the version.");
        }
        Verb::Plan => run_plan(&args, host),
        Verb::Status => run_status(&args, host),
        Verb::Install => run_install(&args, host),
        Verb::Uninstall => run_uninstall(&args, host),
    };
    if let Some(path) = &args.result_file {
        report_result_file(path, &result, err);
    }
    if args.json {
        let _ = writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(&result).unwrap_or_default()
        );
    } else if !args.quiet {
        print_human(verb, &args, &result, out, err);
    }
    result
}

fn report_result_file(path: &Path, result: &CommandResult, err: &mut dyn Write) {
    if let Err(error) = write_result_file(path, result) {
        let _ = writeln!(
            err,
            "Could not write the result file {}: {error}",
            path.display()
        );
    }
}

fn state_dir(args: &Args, host: &dyn Host) -> Result<StateDir, SystemError> {
    match &args.state_dir {
        Some(dir) => Ok(StateDir::new(dir)),
        None => host.default_state_dir().map(StateDir::new),
    }
}

fn require_elevation(command: Option<&str>, host: &dyn Host) -> Option<CommandResult> {
    match host.is_elevated() {
        Ok(true) => None,
        Ok(false) => {
            let mut result = CommandResult::new(
                command,
                Outcome::NotElevated,
                "Administrator rights are needed for this and were not granted, so nothing was changed.",
            );
            result.messages.push(
                "Run it from an elevated (Run as administrator) terminal, or accept the Windows permission prompt when the control panel asks.".to_owned(),
            );
            Some(result)
        }
        Err(error) => {
            let mut result = CommandResult::new(
                command,
                Outcome::NotElevated,
                "Could not confirm administrator rights, so nothing was changed.",
            );
            result.errors.push(error.to_string());
            Some(result)
        }
    }
}
