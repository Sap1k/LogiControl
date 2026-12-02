// SPDX-License-Identifier: GPL-3.0-or-later

//! The command line, driven through a fake host (in-memory registry, temp
//! directories, synthetic DLL headers).

mod common;

use common::*;
use logicontrol_setup::cli::{self, CommandResult, Host, Outcome};
use logicontrol_setup::discovery;
use logicontrol_setup::registry::Registry;
use logicontrol_setup::registry::memory::MemoryRegistry;
use logicontrol_setup::value::RegValue;
use logicontrol_setup::win32::SystemError;
use serde_json::Value;
use std::path::{Path, PathBuf};

struct FakeHost {
    registry: MemoryRegistry,
    elevated: bool,
    state_dir: PathBuf,
    exe_dir: PathBuf,
}

impl Host for FakeHost {
    fn is_elevated(&self) -> Result<bool, SystemError> {
        Ok(self.elevated)
    }
    fn default_state_dir(&self) -> Result<PathBuf, SystemError> {
        Ok(self.state_dir.clone())
    }
    fn executable_dir(&self) -> Option<PathBuf> {
        Some(self.exe_dir.clone())
    }
    fn registry(&mut self) -> &mut dyn Registry {
        &mut self.registry
    }
}

fn pe(machine: u16) -> Vec<u8> {
    let mut bytes = vec![0u8; 0x40 + 24];
    bytes[..2].copy_from_slice(b"MZ");
    bytes[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
    bytes[0x40..0x44].copy_from_slice(b"PE\0\0");
    bytes[0x44..0x46].copy_from_slice(&machine.to_le_bytes());
    bytes[0x56..0x58].copy_from_slice(&0x2022u16.to_le_bytes());
    bytes
}

/// A release-style folder with both packaged DLLs.
fn setup() -> (tempfile::TempDir, FakeHost) {
    let dir = tempfile::tempdir().unwrap();
    let exe_dir = dir.path().join("app");
    std::fs::create_dir_all(&exe_dir).unwrap();
    std::fs::write(exe_dir.join(discovery::PACKAGED_X64), pe(0x8664)).unwrap();
    std::fs::write(exe_dir.join(discovery::PACKAGED_X86), pe(0x014C)).unwrap();
    let host = FakeHost {
        registry: with_neighbours(),
        elevated: true,
        state_dir: dir.path().join("state"),
        exe_dir,
    };
    (dir, host)
}

fn run(host: &mut FakeHost, args: &[&str]) -> (CommandResult, String, String) {
    let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let result = cli::run(&args, host, &mut out, &mut err);
    (
        result,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

fn read_result(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn install_then_uninstall_is_byte_identical_and_explained() {
    let (dir, mut host) = setup();
    let start = host.registry.snapshot();
    let result_file = dir.path().join("install.json");
    let (result, out, _) = run(
        &mut host,
        &["install", "--result-file", result_file.to_str().unwrap()],
    );
    assert_eq!(result.outcome, Outcome::Success, "{result:?}");
    assert!(out.contains("installed for 64-bit games"), "{out}");
    assert!(
        out.contains("Driving Force GT, G27 Racing Wheel, G25 Racing Wheel, Driving Force Pro"),
        "{out}"
    );
    assert!(
        out.contains("uninstall uses it to put things back"),
        "{out}"
    );
    let json = read_result(&result_file);
    assert_eq!(json["format"], "logicontrol-setup.result");
    assert_eq!(json["outcome"], "success");
    assert_eq!(json["exitCode"], 0);
    assert_eq!(json["command"], "install");
    assert!(
        json["x64Dll"]
            .as_str()
            .unwrap()
            .ends_with(discovery::PACKAGED_X64)
    );
    assert!(json["backup"].as_str().unwrap().contains("backup-"));
    assert!(
        json["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["action"] == "createdKey")
    );

    // Status through the CLI.
    let (result, _, _) = run(&mut host, &["status", "--json"]);
    let status = result.status.unwrap();
    assert_eq!(
        status.state,
        logicontrol_setup::InstallState::Installed,
        "{:?}",
        status.details
    );

    // Repair is idempotent.
    let (result, out, _) = run(&mut host, &["repair"]);
    assert_eq!(result.outcome, Outcome::Success);
    assert!(out.contains("nothing needed to change"), "{out}");

    let uninstall_file = dir.path().join("uninstall.json");
    let (result, out, _) = run(
        &mut host,
        &[
            "uninstall",
            "--result-file",
            uninstall_file.to_str().unwrap(),
        ],
    );
    assert_eq!(result.outcome, Outcome::Success);
    assert!(
        out.contains("back to how it was before installation"),
        "{out}"
    );
    assert!(
        out.contains("registry values that installation had added"),
        "{out}"
    );
    assert!(out.contains("created and that are now empty"), "{out}");
    assert!(
        out.contains("The backup taken at installation is kept at"),
        "{out}"
    );
    assert_eq!(read_result(&uninstall_file)["outcome"], "success");
    assert_eq!(
        host.registry.snapshot(),
        start,
        "no leftover values or empty keys"
    );

    let (result, out, _) = run(&mut host, &["unregister"]);
    assert_eq!(result.outcome, Outcome::Success);
    assert!(out.contains("nothing to remove"), "{out}");
}

#[test]
fn not_elevated_writes_a_result_and_changes_nothing() {
    let (dir, mut host) = setup();
    host.elevated = false;
    let start = host.registry.snapshot();
    let file = dir.path().join("r.json");
    let (result, out, err) = run(
        &mut host,
        &[
            "install",
            "--quiet",
            &format!("--result-file={}", file.display()),
        ],
    );
    assert_eq!(result.exit_code, 3);
    assert!(out.is_empty() && err.is_empty(), "quiet");
    let json = read_result(&file);
    assert_eq!(json["outcome"], "notElevated");
    assert_eq!(json["exitCode"], 3);
    assert!(
        json["summary"]
            .as_str()
            .unwrap()
            .contains("Administrator rights")
    );
    assert_eq!(host.registry.snapshot(), start);
    assert!(!host.state_dir.exists());
}

#[test]
fn refusal_explains_both_remedies_for_a_legacy_registration() {
    let (dir, mut host) = setup();
    // The old C++ DLL still exists on disk: a live registration.
    let old = dir.path().join("LogiControl.Ffb.dll");
    std::fs::write(&old, pe(0x8664)).unwrap();
    seed_legacy(&mut host.registry, old.to_str().unwrap());
    let start = host.registry.snapshot();
    let file = dir.path().join("r.json");
    let (result, _, err) = run(
        &mut host,
        &["register", "--result-file", file.to_str().unwrap()],
    );
    assert_eq!(result.exit_code, 4);
    assert!(err.contains("Unregister-Development.ps1"), "{err}");
    assert!(err.contains("--replace-existing-provider"), "{err}");
    assert!(err.contains("nothing was changed"), "{err}");
    let json = read_result(&file);
    assert_eq!(json["outcome"], "conflict");
    assert!(
        json["conflicts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["kind"] == "comServer" && c["stale"] == false)
    );
    assert_eq!(host.registry.snapshot(), start);

    let (result, out, _) = run(&mut host, &["install", "--replace-existing-provider"]);
    assert_eq!(result.outcome, Outcome::Success);
    assert!(out.contains("backed up first"), "{out}");
    run(&mut host, &["uninstall"]);
    assert_eq!(host.registry.snapshot(), start);
}

#[test]
fn stale_own_registration_is_replaced_without_the_flag() {
    let (dir, mut host) = setup();
    seed_legacy(
        &mut host.registry,
        dir.path().join("gone.dll").to_str().unwrap(),
    );
    let start = host.registry.snapshot();
    let (result, out, _) = run(&mut host, &["install"]);
    assert_eq!(result.outcome, Outcome::Success, "{result:?}");
    assert!(
        out.contains("old LogiControl entry whose DLL no longer exists"),
        "{out}"
    );
    run(&mut host, &["uninstall"]);
    assert_eq!(host.registry.snapshot(), start);
}

#[test]
fn other_provider_refusal_and_status_for_the_ui() {
    let (_dir, mut host) = setup();
    let ff = logicontrol_setup::plan::force_feedback_key(
        logicontrol_setup::value::Hive::LocalMachine,
        0xC29B,
    );
    host.registry
        .seed(&ff, "CLSID", RegValue::string(OTHER_CLSID));
    let (result, _, _) = run(&mut host, &["status"]);
    let status = result.status.unwrap();
    assert_eq!(
        status.state,
        logicontrol_setup::InstallState::ForeignProvider
    );
    assert!(status.install_needs_confirmation);
    let entry = &status.foreign[0];
    assert!(entry.explanation.contains("G27"), "{}", entry.explanation);
    assert!(entry.explanation.contains("put back on uninstall"));
    let (result, _, err) = run(&mut host, &["install"]);
    assert_eq!(result.exit_code, 4);
    assert!(err.contains("Another force-feedback provider"), "{err}");
}

#[test]
fn dll_validation_and_discovery_errors() {
    // Swapped architectures.
    let (dir, mut host) = setup();
    let x64 = host.exe_dir.join(discovery::PACKAGED_X64);
    let x86 = host.exe_dir.join(discovery::PACKAGED_X86);
    let (result, _, err) = run(
        &mut host,
        &[
            "install",
            "--x64-dll",
            x86.to_str().unwrap(),
            "--x86-dll",
            x64.to_str().unwrap(),
        ],
    );
    assert_eq!(result.exit_code, 5);
    assert!(err.contains("needs an x64 DLL"), "{err}");
    assert!(!host.state_dir.exists());

    // Not a PE file.
    std::fs::write(&x86, b"not a dll").unwrap();
    let (result, _, err) = run(&mut host, &["install"]);
    assert_eq!(result.exit_code, 5);
    assert!(err.contains("no MZ header"), "{err}");

    // Missing: name it and say where we looked.
    std::fs::remove_file(&x86).unwrap();
    let file = dir.path().join("r.json");
    let (result, _, err) = run(
        &mut host,
        &["install", "--result-file", file.to_str().unwrap()],
    );
    assert_eq!(result.exit_code, 5);
    assert!(err.contains("The x86 provider DLL was not found"), "{err}");
    assert!(err.contains(discovery::PACKAGED_X86), "{err}");
    let json = read_result(&file);
    assert_eq!(json["missingDlls"]["missing"][0]["architecture"], "x86");
}

#[test]
fn usage_errors_and_result_file_safety() {
    let (dir, mut host) = setup();
    let file = dir.path().join("usage.json");
    let (result, _, err) = run(
        &mut host,
        &[
            "install",
            "--bogus",
            "--result-file",
            file.to_str().unwrap(),
        ],
    );
    assert_eq!(result.exit_code, 2);
    assert!(err.contains("Usage:"));
    assert_eq!(read_result(&file)["outcome"], "usageError");

    // An existing file is never overwritten by the (elevated) tool.
    std::fs::write(&file, b"keep me").unwrap();
    let (result, _, err) = run(
        &mut host,
        &["status", "--result-file", file.to_str().unwrap()],
    );
    assert_eq!(result.exit_code, 0);
    assert!(err.contains("not overwritten"), "{err}");
    assert_eq!(std::fs::read(&file).unwrap(), b"keep me");

    for bad in [
        vec!["frobnicate"],
        vec!["uninstall", "--x64-dll", "a.dll"],
        vec!["status", "--replace-existing-provider"],
        vec!["install", "--x64-dll"],
        vec!["install", "--json", "--json"],
    ] {
        assert_eq!(run(&mut host, &bad).0.exit_code, 2, "{bad:?}");
    }
    assert_eq!(run(&mut host, &["--help"]).0.exit_code, 0);
}

#[test]
fn plan_needs_no_files_and_no_elevation() {
    let (_dir, mut host) = setup();
    host.elevated = false;
    let start = host.registry.snapshot();
    let (result, out, _) = run(
        &mut host,
        &[
            "plan",
            "--x64-dll",
            "C:\\nope\\x64.dll",
            "--x86-dll",
            "C:\\nope\\x86.dll",
            "--json",
        ],
    );
    assert_eq!(result.exit_code, 0);
    let json: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(json["plan"]["x64Dll"], "C:\\nope\\x64.dll");
    assert_eq!(
        json["plan"]["keys"][1]["values"][0]["data"],
        "C:\\nope\\x64.dll"
    );
    assert_eq!(json["plan"]["keys"][1]["values"][0]["type"], "REG_SZ");
    assert_eq!(json["plan"]["keys"][1]["view"], "64-bit");
    assert_eq!(json["plan"]["keys"][3]["view"], "32-bit");
    assert_eq!(json["plan"]["productIds"][3], "C298");
    assert_eq!(host.registry.snapshot(), start);
    assert!(!host.state_dir.exists());
}
