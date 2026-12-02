// SPDX-License-Identifier: GPL-3.0-or-later

//! Which provider DLLs to use, and whether they are usable.

use super::Host;
use super::args::Args;
use crate::discovery::{self, DiscoveryError};
use crate::pe::{self, Machine};
use crate::status::DllCheck;
use std::path::Path;

pub(super) fn absolute(path: &str) -> Result<String, String> {
    let absolute = std::path::absolute(path).map_err(|e| format!("{path}: {e}"))?;
    absolute
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{path}: the path is not valid Unicode"))
}

/// The DLL paths to use: explicit flags first, otherwise discovery next to
/// the executable. On failure, `Err` names what is missing and where the
/// tool looked.
pub(super) fn resolve_dlls(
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
