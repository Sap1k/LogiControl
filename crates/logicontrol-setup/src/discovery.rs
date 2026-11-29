// SPDX-License-Identifier: GPL-3.0-or-later

//! Finds the provider DLLs next to the setup executable.

use serde::Serialize;
use std::fmt;
use std::path::{Path, PathBuf};

/// Packaged x64 provider name (release folder).
pub const PACKAGED_X64: &str = "LogiControl.Ffb.x64.dll";
/// Packaged x86 provider name (release folder).
pub const PACKAGED_X86: &str = "LogiControl.Ffb.x86.dll";
/// Cargo's output name for the provider cdylib.
pub const CARGO_DLL: &str = "logicontrol_ffb.dll";
/// Cargo target triple of the x86 provider build.
pub const X86_TRIPLE: &str = "i686-pc-windows-msvc";

/// Candidate paths, in preference order, for each architecture.
///
/// x64: `<dir>\LogiControl.Ffb.x64.dll`, `<dir>\logicontrol_ffb.dll`.
/// x86: `<dir>\LogiControl.Ffb.x86.dll`, then the cargo layout's sibling
/// `<target>\i686-pc-windows-msvc\<profile>\logicontrol_ffb.dll`, where
/// `<dir>` is `<target>\<profile>` or `<target>\<host triple>\<profile>`.
pub fn candidates(dir: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let x64 = vec![dir.join(PACKAGED_X64), dir.join(CARGO_DLL)];
    let mut x86 = vec![dir.join(PACKAGED_X86)];
    if let Some(profile) = dir.file_name() {
        let mut ancestor = dir.parent();
        for _ in 0..2 {
            let Some(base) = ancestor else { break };
            let candidate = base.join(X86_TRIPLE).join(profile).join(CARGO_DLL);
            if !x86.contains(&candidate) && base.file_name() != Some(X86_TRIPLE.as_ref()) {
                x86.push(candidate);
            }
            ancestor = base.parent();
        }
    }
    (x64, x86)
}

/// The DLLs found for both architectures.
#[derive(Clone, Eq, PartialEq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FoundDlls {
    /// The x64 DLL.
    pub x64: PathBuf,
    /// The x86 DLL.
    pub x86: PathBuf,
}

/// One architecture that could not be found, and where the tool looked.
#[derive(Clone, Eq, PartialEq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Missing {
    /// `x64` or `x86`.
    pub architecture: &'static str,
    /// Every path checked, in order.
    pub looked_in: Vec<PathBuf>,
}

/// Discovery failed for one or both architectures.
#[derive(Clone, Eq, PartialEq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryError {
    /// The architectures not found.
    pub missing: Vec<Missing>,
}

impl fmt::Display for DiscoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, missing) in self.missing.iter().enumerate() {
            if index > 0 {
                f.write_str(" ")?;
            }
            let places: Vec<String> = missing
                .looked_in
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            write!(
                f,
                "The {} provider DLL was not found; looked for {}.",
                missing.architecture,
                places.join(" and ")
            )?;
        }
        Ok(())
    }
}

/// Picks the first existing candidate for each architecture in `dir`.
pub fn discover(dir: &Path) -> Result<FoundDlls, DiscoveryError> {
    let (x64, x86) = candidates(dir);
    let pick = |list: &[PathBuf]| list.iter().find(|p| p.is_file()).cloned();
    match (pick(&x64), pick(&x86)) {
        (Some(x64), Some(x86)) => Ok(FoundDlls { x64, x86 }),
        (found64, found86) => {
            let mut missing = Vec::new();
            if found64.is_none() {
                missing.push(Missing {
                    architecture: "x64",
                    looked_in: x64,
                });
            }
            if found86.is_none() {
                missing.push(Missing {
                    architecture: "x86",
                    looked_in: x86,
                });
            }
            Err(DiscoveryError { missing })
        }
    }
}

/// The directory of the running executable.
pub fn executable_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pe::tests::synthetic;

    #[test]
    fn packaged_names_win() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(PACKAGED_X64), synthetic(0x8664, true)).unwrap();
        std::fs::write(dir.path().join(PACKAGED_X86), synthetic(0x014C, true)).unwrap();
        std::fs::write(dir.path().join(CARGO_DLL), synthetic(0x8664, true)).unwrap();
        let found = discover(dir.path()).unwrap();
        assert_eq!(found.x64, dir.path().join(PACKAGED_X64));
        assert_eq!(found.x86, dir.path().join(PACKAGED_X86));
    }

    #[test]
    fn cargo_layout_is_found() {
        let target = tempfile::tempdir().unwrap();
        let release = target.path().join("release");
        let x86_dir = target.path().join(X86_TRIPLE).join("release");
        std::fs::create_dir_all(&release).unwrap();
        std::fs::create_dir_all(&x86_dir).unwrap();
        std::fs::write(release.join(CARGO_DLL), synthetic(0x8664, true)).unwrap();
        std::fs::write(x86_dir.join(CARGO_DLL), synthetic(0x014C, true)).unwrap();
        let found = discover(&release).unwrap();
        assert_eq!(found.x64, release.join(CARGO_DLL));
        assert_eq!(found.x86, x86_dir.join(CARGO_DLL));

        // Host-triple layout: target\x86_64-pc-windows-msvc\release.
        let host = target.path().join("x86_64-pc-windows-msvc").join("release");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join(CARGO_DLL), synthetic(0x8664, true)).unwrap();
        assert_eq!(discover(&host).unwrap().x86, x86_dir.join(CARGO_DLL));
    }

    #[test]
    fn missing_reports_every_place_looked() {
        let dir = tempfile::tempdir().unwrap();
        let debug = dir.path().join("debug");
        std::fs::create_dir_all(&debug).unwrap();
        std::fs::write(debug.join(CARGO_DLL), synthetic(0x8664, true)).unwrap();
        let error = discover(&debug).unwrap_err();
        assert_eq!(error.missing.len(), 1);
        assert_eq!(error.missing[0].architecture, "x86");
        assert_eq!(error.missing[0].looked_in[0], debug.join(PACKAGED_X86));
        assert!(
            error.missing[0]
                .looked_in
                .contains(&dir.path().join(X86_TRIPLE).join("debug").join(CARGO_DLL))
        );
        let text = error.to_string();
        assert!(text.contains("x86 provider DLL was not found"), "{text}");
        assert!(text.contains(PACKAGED_X86), "{text}");
    }
}
