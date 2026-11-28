// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared test helpers. Everything runs on the in-memory registry and temp
//! directories; the real registry is never touched.

#![allow(dead_code)]

use logicontrol_setup::plan;
use logicontrol_setup::registry::memory::MemoryRegistry;
use logicontrol_setup::state::StateDir;
use logicontrol_setup::status::DllCheck;
use logicontrol_setup::value::{Hive, KeyLocation, RegValue, View};

pub const X64: &str = "C:\\LogiControl\\LogiControl.Ffb.x64.dll";
pub const X86: &str = "C:\\LogiControl\\LogiControl.Ffb.x86.dll";
pub const OTHER_CLSID: &str = "{11111111-2222-3333-4444-555555555555}";

pub fn state() -> (tempfile::TempDir, StateDir) {
    let dir = tempfile::tempdir().unwrap();
    let state = StateDir::new(dir.path().join("state"));
    (dir, state)
}

pub fn hklm(path: &str) -> KeyLocation {
    KeyLocation::new(Hive::LocalMachine, View::Bits64, path)
}

pub fn hkcu(path: &str) -> KeyLocation {
    KeyLocation::new(Hive::CurrentUser, View::Bits64, path)
}

pub const OEM: &str =
    "SYSTEM\\CurrentControlSet\\Control\\MediaProperties\\PrivateProperties\\Joystick\\OEM";

/// A registry with unrelated neighbours that must survive untouched: other
/// vendors' OEM keys, the compatibility-mode PID, other CLSIDs (both views),
/// and pre-existing parents in HKLM.
pub fn with_neighbours() -> MemoryRegistry {
    let mut registry = MemoryRegistry::new();
    registry.seed(
        &hklm(&format!("{OEM}\\VID_044F&PID_B65D\\OEMForceFeedback")),
        "CLSID",
        RegValue::string(OTHER_CLSID),
    );
    registry.seed(
        &hklm(&format!("{OEM}\\VID_046D&PID_C294")),
        "OEMName",
        RegValue::string("Logitech compatibility"),
    );
    registry.seed(
        &hkcu(&format!("{OEM}\\VID_045E&PID_0001")),
        "OEMName",
        RegValue::string("Something else"),
    );
    for view in [View::Bits64, View::Bits32] {
        registry.seed(
            &KeyLocation::new(
                Hive::LocalMachine,
                view,
                "SOFTWARE\\Classes\\CLSID\\{AAAAAAAA-0000-0000-0000-000000000000}\\InprocServer32",
            ),
            "",
            RegValue::string("C:\\Windows\\other.dll"),
        );
    }
    registry
}

/// A DLL check that knows the test paths: `*x64*` is x64, `*x86*` is x86,
/// anything containing `missing` does not exist.
pub fn fake_check(path: &str) -> DllCheck {
    if path.contains("missing") {
        return DllCheck {
            exists: false,
            machine: None,
            problem: Some("the file does not exist".into()),
        };
    }
    DllCheck {
        exists: true,
        machine: Some(if path.contains("x86") { "x86" } else { "x64" }.into()),
        problem: None,
    }
}

pub fn exists_unless_missing(path: &str) -> bool {
    !path.contains("missing")
}

/// Seeds everything the legacy PowerShell script wrote, pointing at `dll`.
pub fn seed_legacy(registry: &mut MemoryRegistry, dll: &str) {
    let legacy = plan::Plan::new(dll, dll);
    for planned in &legacy.keys {
        registry.seed_key(&planned.key);
        for value in &planned.values {
            registry.seed(&planned.key, value.name, value.value.clone());
        }
    }
}

/// Files currently in the state directory.
pub fn state_files(state: &StateDir) -> Vec<String> {
    match std::fs::read_dir(state.root()) {
        Ok(entries) => {
            let mut names: Vec<String> = entries
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
        Err(_) => Vec::new(),
    }
}
