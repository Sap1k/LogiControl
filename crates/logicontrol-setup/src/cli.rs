// SPDX-License-Identifier: GPL-3.0-or-later

//! Command line: argument parsing, the result document, human output and
//! exit codes. The system (registry, elevation, paths) comes in through
//! [`Host`], so the whole command line is testable on the fake registry.

use crate::discovery::{self, DiscoveryError};
use crate::engine::{
    self, Conflict, KeyOutcome, RegisterError, RegisterOptions, TreeOutcome, UnregisterError,
    ValueOutcome,
};
use crate::pe::{self, Machine};
use crate::plan::{self, Plan, PlannedKey};
use crate::registry::{Registry, display_value_name};
use crate::state::StateDir;
use crate::status::{self, DllCheck, StatusInputs, StatusReport};
use crate::value::{KeyLocation, RegValue};
use crate::win32::SystemError;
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
    fn new(command: Option<&str>, outcome: Outcome, summary: impl Into<String>) -> Self {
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

    fn set_outcome(&mut self, outcome: Outcome) {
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

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum Verb {
    Plan,
    Install,
    Uninstall,
    Status,
    Help,
    Version,
}

#[derive(Debug, Default)]
struct Args {
    command: String,
    x64: Option<String>,
    x86: Option<String>,
    json: bool,
    quiet: bool,
    verbose: bool,
    replace: bool,
    state_dir: Option<PathBuf>,
    result_file: Option<PathBuf>,
}

/// Usage text.
pub const USAGE: &str = "\
logicontrol-setup: installs LogiControl's DirectInput force-feedback provider.

Usage:
  logicontrol-setup install   [--x64-dll <path>] [--x86-dll <path>] [--replace-existing-provider]
                              [--state-dir <dir>] [--result-file <path>] [--json] [--quiet] [--verbose]
  logicontrol-setup repair    (same options as install; installs again, idempotent)
  logicontrol-setup uninstall [--state-dir <dir>] [--result-file <path>] [--json] [--quiet] [--verbose]
  logicontrol-setup status    [--x64-dll <path>] [--x86-dll <path>] [--state-dir <dir>]
                              [--result-file <path>] [--json] [--quiet]
  logicontrol-setup plan      [--x64-dll <path>] [--x86-dll <path>] [--result-file <path>] [--json] [--quiet]
  logicontrol-setup help | --help | --version
  (register = install, unregister = uninstall)

install, repair and uninstall need an elevated (administrator) process; status and plan do not.
Without --x64-dll/--x86-dll the DLLs are looked for next to this program:
LogiControl.Ffb.x64.dll / LogiControl.Ffb.x86.dll, or the cargo build outputs.

Exit codes: 0 success, 1 failure, 2 usage error, 3 not elevated, 4 conflict,
5 DLL validation error, 6 write failed and rolled back, 7 rollback failed, 8 state error.
";

fn parse(args: &[String]) -> Result<(Verb, Args), String> {
    let mut iter = args.iter();
    let Some(first) = iter.next() else {
        return Ok((Verb::Help, Args::default()));
    };
    let verb = match first.as_str() {
        "plan" => Verb::Plan,
        "install" | "register" | "repair" => Verb::Install,
        "uninstall" | "unregister" => Verb::Uninstall,
        "status" => Verb::Status,
        "help" | "--help" | "-h" | "/?" => Verb::Help,
        "--version" | "version" => Verb::Version,
        other => return Err(format!("unknown command {other:?}")),
    };
    let mut parsed = Args {
        command: first.clone(),
        ..Args::default()
    };
    let allowed: &[&str] = match verb {
        Verb::Plan => &[
            "--x64-dll",
            "--x86-dll",
            "--json",
            "--quiet",
            "--result-file",
        ],
        Verb::Install => &[
            "--x64-dll",
            "--x86-dll",
            "--replace-existing-provider",
            "--state-dir",
            "--json",
            "--quiet",
            "--verbose",
            "--result-file",
        ],
        Verb::Uninstall => &[
            "--state-dir",
            "--json",
            "--quiet",
            "--verbose",
            "--result-file",
        ],
        Verb::Status => &[
            "--x64-dll",
            "--x86-dll",
            "--state-dir",
            "--json",
            "--quiet",
            "--result-file",
        ],
        Verb::Help | Verb::Version => &[],
    };
    while let Some(arg) = iter.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_owned())),
            _ => (arg.as_str(), None),
        };
        if !allowed.contains(&flag) {
            return Err(format!("{flag:?} is not an option of {}", parsed.command));
        }
        let mut value = || -> Result<String, String> {
            inline
                .clone()
                .or_else(|| iter.next().cloned())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        let duplicate = |set: bool| {
            if set {
                Err(format!("{flag} is given twice"))
            } else {
                Ok(())
            }
        };
        match flag {
            "--x64-dll" => {
                duplicate(parsed.x64.is_some())?;
                parsed.x64 = Some(value()?);
            }
            "--x86-dll" => {
                duplicate(parsed.x86.is_some())?;
                parsed.x86 = Some(value()?);
            }
            "--state-dir" => {
                duplicate(parsed.state_dir.is_some())?;
                parsed.state_dir = Some(PathBuf::from(value()?));
            }
            "--result-file" => {
                duplicate(parsed.result_file.is_some())?;
                parsed.result_file = Some(PathBuf::from(value()?));
            }
            "--json" | "--quiet" | "--verbose" | "--replace-existing-provider" => {
                if inline.is_some() {
                    return Err(format!("{flag} does not take a value"));
                }
                let slot = match flag {
                    "--json" => &mut parsed.json,
                    "--quiet" => &mut parsed.quiet,
                    "--verbose" => &mut parsed.verbose,
                    _ => &mut parsed.replace,
                };
                duplicate(*slot)?;
                *slot = true;
            }
            _ => return Err(format!("{flag:?} is not an option of {}", parsed.command)),
        }
    }
    Ok((verb, parsed))
}

/// Finds `--result-file` even when the rest of the command line is invalid,
/// so a launcher that cannot read stdout still gets an answer.
fn sniff_result_file(args: &[String]) -> Option<PathBuf> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--result-file" {
            return iter.next().map(PathBuf::from);
        }
        if let Some(value) = arg.strip_prefix("--result-file=") {
            return Some(PathBuf::from(value));
        }
    }
    None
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

fn absolute(path: &str) -> Result<String, String> {
    let absolute = std::path::absolute(path).map_err(|e| format!("{path}: {e}"))?;
    absolute
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{path}: the path is not valid Unicode"))
}

/// The DLL paths to use: explicit flags first, otherwise discovery next to
/// the executable. On failure, `Err` names what is missing and where the
/// tool looked.
fn resolve_dlls(
    args: &Args,
    host: &dyn Host,
) -> Result<(String, String), (String, Option<DiscoveryError>)> {
    let discovered = match (&args.x64, &args.x86) {
        (Some(_), Some(_)) => None,
        _ => Some(match host.executable_dir() {
            Some(dir) => discovery::discover(&dir),
            None => {
                return Err((
                    "The folder of this program could not be determined, so the provider DLLs cannot be found; pass --x64-dll and --x86-dll.".to_owned(),
                    None,
                ));
            }
        }),
    };
    let pick = |explicit: &Option<String>,
                arch: &str|
     -> Result<Option<String>, (String, Option<DiscoveryError>)> {
        match explicit {
            Some(path) => absolute(path).map(Some).map_err(|e| (e, None)),
            None => match &discovered {
                Some(Ok(found)) => {
                    let path = if arch == "x64" {
                        &found.x64
                    } else {
                        &found.x86
                    };
                    Ok(path.to_str().map(str::to_owned))
                }
                _ => Ok(None),
            },
        }
    };
    let x64 = pick(&args.x64, "x64")?;
    let x86 = pick(&args.x86, "x86")?;
    match (x64, x86) {
        (Some(x64), Some(x86)) => Ok((x64, x86)),
        (x64, x86) => {
            let mut error = match discovered {
                Some(Err(error)) => error,
                _ => DiscoveryError {
                    missing: Vec::new(),
                },
            };
            // Only report architectures that were not given explicitly.
            error.missing.retain(|m| {
                (m.architecture == "x64" && x64.is_none())
                    || (m.architecture == "x86" && x86.is_none())
            });
            Err((error.to_string(), Some(error)))
        }
    }
}

/// Inspects a DLL path for status: existence and PE machine type, read
/// only (the DLL is never loaded).
pub fn inspect_dll(path: &str) -> DllCheck {
    let file = Path::new(path);
    if !file.is_file() {
        return DllCheck {
            exists: false,
            machine: None,
            problem: Some("the file does not exist".to_owned()),
        };
    }
    match pe::inspect(file) {
        Ok(info) => DllCheck {
            exists: true,
            machine: Some(info.machine.to_string()),
            problem: (!info.is_dll).then(|| "the file is not a DLL".to_owned()),
        },
        Err(error) => DllCheck {
            exists: true,
            machine: None,
            problem: Some(error.to_string()),
        },
    }
}

/// Checks both DLLs (existence, PE machine type, DLL flag) without loading them.
pub fn validate_dlls(x64: &str, x86: &str) -> Vec<String> {
    let mut problems = Vec::new();
    for (path, wanted, games) in [(x64, Machine::X64, "64-bit"), (x86, Machine::X86, "32-bit")] {
        let file = Path::new(path);
        if !file.is_file() {
            problems.push(format!(
                "The {wanted} provider DLL for {games} games does not exist: {path}."
            ));
            continue;
        }
        match pe::inspect(file) {
            Err(error) => problems.push(format!("{path} cannot be used: {error}.")),
            Ok(info) if info.machine != wanted => problems.push(format!(
                "{path} is an {} file, but the {games} registration needs an {wanted} DLL.",
                info.machine
            )),
            Ok(info) if !info.is_dll => problems.push(format!("{path} is a program, not a DLL.")),
            Ok(_) => {}
        }
    }
    problems
}

fn state_dir(args: &Args, host: &dyn Host) -> Result<StateDir, SystemError> {
    match &args.state_dir {
        Some(dir) => Ok(StateDir::new(dir)),
        None => host.default_state_dir().map(StateDir::new),
    }
}

fn run_plan(args: &Args, host: &mut dyn Host) -> CommandResult {
    let command = Some(args.command.as_str());
    let (x64, x86, note) = match resolve_dlls(args, host) {
        Ok((x64, x86)) => (x64, x86, None),
        Err((message, _)) => {
            // A plan does not need the files: fall back to the packaged names.
            let dir = host.executable_dir().unwrap_or_default();
            let x64 = args
                .x64
                .clone()
                .and_then(|p| absolute(&p).ok())
                .unwrap_or_else(|| dir.join(discovery::PACKAGED_X64).display().to_string());
            let x86 = args
                .x86
                .clone()
                .and_then(|p| absolute(&p).ok())
                .unwrap_or_else(|| dir.join(discovery::PACKAGED_X86).display().to_string());
            (x64, x86, Some(message))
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

fn run_status(args: &Args, host: &mut dyn Host) -> CommandResult {
    let command = Some(args.command.as_str());
    let state = match state_dir(args, host) {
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
    let expected = resolve_dlls(args, host).ok();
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

fn conflict_info(conflict: &Conflict) -> ConflictInfo {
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
    ConflictInfo {
        kind,
        key: key.clone(),
        current,
        stale,
        explanation: format!("{conflict}."),
    }
}

const LEGACY_REMEDY: &str = "This is most likely a registration made by the old development script Register-Development.ps1 (from the earlier C++ provider, kept on the repository's `old` branch). To continue, either run its counterpart Unregister-Development.ps1 from an elevated PowerShell and then install again, or install again with --replace-existing-provider: the existing entries are backed up first and are put back by uninstall.";
const OTHER_REMEDY: &str = "Another force-feedback provider is registered for these wheels. Install again with --replace-existing-provider to replace it: its entries are backed up first and are put back exactly by uninstall.";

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

fn run_install(args: &Args, host: &mut dyn Host) -> CommandResult {
    let command = Some(args.command.as_str());
    if let Some(refusal) = require_elevation(command, host) {
        return refusal;
    }
    let state = match state_dir(args, host) {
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
    let (x64, x86) = match resolve_dlls(args, host) {
        Ok(paths) => paths,
        Err((message, missing)) => {
            let mut result = CommandResult::new(
                command,
                Outcome::ValidationError,
                "The provider DLLs could not be found, so nothing was changed.",
            );
            result.messages.push(message);
            result.missing_dlls = missing;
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
            replace_existing_provider: args.replace,
            dll_exists: &exists,
        },
    );
    match outcome {
        Ok(report) => {
            result.summary = format!(
                "The LogiControl force-feedback provider is installed for 64-bit games ({x64}) and 32-bit games ({x86})."
            );
            result.backup = Some(report.backup.display().to_string());
            result.conflicts = report.replaced.iter().map(conflict_info).collect();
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
                result.messages.push(LEGACY_REMEDY.to_owned());
            }
            if conflicts.iter().any(|c| !c.is_legacy_logicontrol()) {
                result.messages.push(OTHER_REMEDY.to_owned());
            }
            result.conflicts = conflicts.iter().map(conflict_info).collect();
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

fn change(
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

fn run_uninstall(args: &Args, host: &mut dyn Host) -> CommandResult {
    let command = Some(args.command.as_str());
    if let Some(refusal) = require_elevation(command, host) {
        return refusal;
    }
    let state = match state_dir(args, host) {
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

fn print_human(
    verb: Verb,
    args: &Args,
    result: &CommandResult,
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    let stream: &mut dyn Write = if result.outcome == Outcome::Success {
        out
    } else {
        err
    };
    if verb == Verb::Plan
        && let Some(plan) = &result.plan
    {
        let _ = writeln!(stream, "{}", result.summary);
        let _ = writeln!(stream, "Provider CLSID {}", plan.clsid);
        for message in &result.messages {
            let _ = writeln!(stream, "{message}");
        }
        let mut section = None;
        for key in &plan.keys {
            if section != Some(key.section) {
                section = Some(key.section);
                let title = match key.section {
                    plan::Section::Com => {
                        "COM class (64-bit view for x64 games, 32-bit view for x86 games)"
                    }
                    plan::Section::OemForceFeedback => {
                        "Force feedback per wheel mode (HKLM and HKCU)"
                    }
                    plan::Section::Axes => "Steering axis per wheel mode (HKLM and HKCU)",
                };
                let _ = writeln!(stream, "\n== {title} ==");
            }
            let _ = writeln!(stream, "{}", key.key);
            for value in &key.values {
                let _ = writeln!(
                    stream,
                    "    {:<16} {:<10} {}",
                    display_value_name(value.name),
                    value.value.type_name(),
                    value.value.display_data()
                );
            }
        }
        let _ = writeln!(
            stream,
            "\nBefore writing, install saves the current data (or absence) of every value above, whether each of the {} keys on these paths exists, and any effect subkeys of another provider under the 8 Effects keys. Keys that did not exist are created and removed again by uninstall once empty.",
            plan.backup.key_existence.len()
        );
        return;
    }
    let _ = writeln!(stream, "{}", result.summary);
    for message in &result.messages {
        let _ = writeln!(stream, "  {message}");
    }
    if let Some(report) = &result.status {
        for arch in &report.architectures {
            let _ = writeln!(stream, "  {}", arch.summary);
        }
        for wheel in &report.wheels {
            let _ = writeln!(
                stream,
                "  {} ({}): {}",
                wheel.model,
                wheel.product_id,
                if wheel.ready { "ready" } else { "not ready" }
            );
        }
        let _ = writeln!(stream, "  Installation record: {}", report.manifest.path);
    }
    if args.verbose && !result.changes.is_empty() {
        let _ = writeln!(stream, "Every change:");
        for change in &result.changes {
            let name = change
                .name
                .as_deref()
                .map(|n| format!(" {}", display_value_name(n)))
                .unwrap_or_default();
            let value = change
                .value
                .as_ref()
                .map(|v| format!(" = {} {}", v.type_name(), v.display_data()))
                .unwrap_or_default();
            let reason = change
                .reason
                .as_deref()
                .map(|r| format!(" ({r})"))
                .unwrap_or_default();
            let _ = writeln!(
                stream,
                "  {} {}{name}{value}{reason}",
                change.action, change.key
            );
        }
    }
    for error in &result.errors {
        let _ = writeln!(stream, "  error: {error}");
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
