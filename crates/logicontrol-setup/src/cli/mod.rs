// SPDX-License-Identifier: GPL-3.0-or-later

//! Command line: argument parsing, the result document, human output and
//! exit codes. The system (registry, elevation, paths) comes in through
//! [`Host`], so the whole command line is testable on the fake registry.
//!
//! - `args`: the command-line definition (clap);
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
use args::{Command, Output, parse, sniff_result_file};
use clap::error::ErrorKind;
use human::print_human;
use install::run_install;
use query::{run_plan, run_status};
use std::ffi::{OsStr, OsString};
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

/// Runs the command line (the arguments after the program name). Returns the
/// result (its `exit_code` is the process exit code). Human output goes to
/// `out`/`err` unless `--quiet`; `--json` prints the result document instead.
///
/// A command line that cannot be parsed still writes its result document
/// to the `--result-file` it names, if it names one.
pub fn run(
    args: &[impl AsRef<OsStr>],
    host: &mut dyn Host,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> CommandResult {
    let args: Vec<OsString> = args.iter().map(|arg| arg.as_ref().to_owned()).collect();
    // The command as typed (`register`, not `install`), for the result.
    let typed = args.first().map(|arg| arg.to_string_lossy().into_owned());
    let typed = typed.as_deref();
    let command = match parse(&args) {
        Ok(command) => command,
        Err(error) => return parse_failure(typed, &args, &error, out, err),
    };
    let result = match &command {
        Command::Plan(options) => run_plan(typed, options, host),
        Command::Status(options) => run_status(typed, options, host),
        Command::Install(options) | Command::Repair(options) => run_install(typed, options, host),
        Command::Uninstall(options) => run_uninstall(typed, options, host),
    };
    if let Some(path) = command.result_file() {
        report_result_file(path, &result, err);
    }
    match command.output() {
        Output::Json => {
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&result).unwrap_or_default()
            );
        }
        Output::Quiet => {}
        Output::Text => print_human(&result, false, out, err),
        Output::Verbose => print_human(&result, true, out, err),
    }
    result
}

/// Answers a command line clap did not turn into a command: help and the
/// version (also help for an empty command line) go to `out` with exit code
/// 0; anything else is a usage error (exit code 2) whose summary is clap's
/// message, written to the `--result-file` the command line names, if any.
fn parse_failure(
    typed: Option<&str>,
    args: &[OsString],
    error: &clap::Error,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> CommandResult {
    let rendered = error.render().to_string();
    match error.kind() {
        ErrorKind::DisplayHelp | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            let _ = write!(out, "{rendered}");
            return CommandResult::new(typed, Outcome::Success, "Printed usage.");
        }
        ErrorKind::DisplayVersion => {
            let _ = write!(out, "{rendered}");
            return CommandResult::new(typed, Outcome::Success, "Printed the version.");
        }
        _ => {}
    }
    let first_line = rendered.lines().next().unwrap_or_default();
    let message = first_line.strip_prefix("error: ").unwrap_or(first_line);
    let mut result = CommandResult::new(
        typed,
        Outcome::UsageError,
        format!("The command line is not valid: {message}"),
    );
    result
        .messages
        .push("Run logicontrol-setup --help for usage.".to_owned());
    if let Some(path) = sniff_result_file(args) {
        report_result_file(&path, &result, err);
    }
    let _ = write!(err, "{rendered}");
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

/// The state directory: `--state-dir`, else the host's default.
fn state_dir(explicit: Option<&Path>, host: &dyn Host) -> Result<StateDir, SystemError> {
    match explicit {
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
