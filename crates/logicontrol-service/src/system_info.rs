// SPDX-License-Identifier: GPL-3.0-or-later

//! Operating-system facts shown in diagnostics.
//!
//! [`RegistrySystemInfo`] reads the registry **read-only** and never fails:
//! anything it cannot read becomes a placeholder or `None`. Tests use
//! [`StaticSystemInfo`] and never touch the registry.

use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::core::HSTRING;

/// Supplies the operating-system description and the Memory Integrity
/// (HVCI) state. Implementations must not fail or block for long.
pub trait SystemInfo: Send + Sync {
    /// Human-readable operating system, for example `Windows 11 Pro 24H2 (build 26100.1)`.
    fn operating_system(&self) -> String;

    /// Whether Memory Integrity (hypervisor-enforced code integrity) is on;
    /// `None` when it cannot be determined.
    fn memory_integrity_enabled(&self) -> Option<bool>;
}

/// Fixed answers (tests and `--fake-hid` style hosts).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StaticSystemInfo {
    pub operating_system: String,
    pub memory_integrity_enabled: Option<bool>,
}

impl SystemInfo for StaticSystemInfo {
    fn operating_system(&self) -> String {
        self.operating_system.clone()
    }

    fn memory_integrity_enabled(&self) -> Option<bool> {
        self.memory_integrity_enabled
    }
}

/// Reads `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion` and
/// `HKLM\SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity`
/// with `RegGetValueW` (no key is opened for writing).
#[derive(Copy, Clone, Debug, Default)]
pub struct RegistrySystemInfo;

const CURRENT_VERSION: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
const HVCI: &str =
    r"SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity";
/// Longest registry string read, in UTF-16 units.
const MAX_STRING_UNITS: usize = 512;

fn read_string(subkey: &str, value: &str) -> Option<String> {
    let subkey = HSTRING::from(subkey);
    let value = HSTRING::from(value);
    let mut buffer = vec![0u16; MAX_STRING_UNITS];
    let mut bytes = (buffer.len() * 2) as u32;
    // SAFETY: both names are NUL-terminated HSTRINGs alive for the call;
    // `buffer` is writable for `bytes` bytes, which is the size passed.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &subkey,
            &value,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if status.is_err() {
        return None;
    }
    let units = (bytes as usize / 2).min(buffer.len());
    let text: Vec<u16> = buffer[..units]
        .iter()
        .copied()
        .take_while(|unit| *unit != 0)
        .collect();
    let text = String::from_utf16_lossy(&text).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn read_dword(subkey: &str, value: &str) -> Option<u32> {
    let subkey = HSTRING::from(subkey);
    let value = HSTRING::from(value);
    let mut data = 0u32;
    let mut bytes = std::mem::size_of::<u32>() as u32;
    // SAFETY: both names are NUL-terminated HSTRINGs alive for the call;
    // `data` is a writable u32 and `bytes` is its size.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &subkey,
            &value,
            RRF_RT_REG_DWORD,
            None,
            Some((&mut data as *mut u32).cast()),
            Some(&mut bytes),
        )
    };
    status.is_ok().then_some(data)
}

impl SystemInfo for RegistrySystemInfo {
    fn operating_system(&self) -> String {
        let product =
            read_string(CURRENT_VERSION, "ProductName").unwrap_or_else(|| "Windows".to_owned());
        let display = read_string(CURRENT_VERSION, "DisplayVersion");
        let build = read_string(CURRENT_VERSION, "CurrentBuildNumber");
        let revision = read_dword(CURRENT_VERSION, "UBR");
        let mut text = product;
        if let Some(display) = display {
            text.push(' ');
            text.push_str(&display);
        }
        match (build, revision) {
            (Some(build), Some(revision)) => text.push_str(&format!(" (build {build}.{revision})")),
            (Some(build), None) => text.push_str(&format!(" (build {build})")),
            _ => {}
        }
        text
    }

    fn memory_integrity_enabled(&self) -> Option<bool> {
        read_dword(HVCI, "Enabled").map(|value| value != 0)
    }
}
