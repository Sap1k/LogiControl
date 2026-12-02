// SPDX-License-Identifier: GPL-3.0-or-later

//! The command-line definition and its usage errors.

use std::path::PathBuf;

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) enum Verb {
    Plan,
    Install,
    Uninstall,
    Status,
    Help,
    Version,
}

#[derive(Debug, Default)]
pub(super) struct Args {
    pub(super) command: String,
    pub(super) x64: Option<String>,
    pub(super) x86: Option<String>,
    pub(super) json: bool,
    pub(super) quiet: bool,
    pub(super) verbose: bool,
    pub(super) replace: bool,
    pub(super) state_dir: Option<PathBuf>,
    pub(super) result_file: Option<PathBuf>,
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

pub(super) fn parse(args: &[String]) -> Result<(Verb, Args), String> {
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
pub(super) fn sniff_result_file(args: &[String]) -> Option<PathBuf> {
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
