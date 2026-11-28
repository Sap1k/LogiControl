// SPDX-License-Identifier: GPL-3.0-or-later

//! Product name and publisher of an executable from its version resource
//! (what the legacy broker read through `FileVersionInfo`).

use crate::document::MAX_PRODUCT_UNITS;
use crate::text::{dotnet_trim, truncate_utf16};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::core::HSTRING;

/// Largest version resource read, in bytes. Real resources are a few KiB.
const MAX_VERSION_RESOURCE_BYTES: u32 = 1024 * 1024;
/// Longest string value read from the resource, in UTF-16 units.
const MAX_VALUE_UNITS: u32 = 4096;

/// Version-resource strings of an executable. Missing values are empty;
/// present values are trimmed and limited to 256 UTF-16 units so they can be
/// stored by [`crate::ProfileStore::record_application`] unchanged.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VersionInfo {
    pub product_name: String,
    pub company_name: String,
}

/// Looks up [`VersionInfo`]. Implementations never fail: anything missing or
/// unreadable yields empty strings.
pub trait VersionInfoSource: Send + Sync {
    fn lookup(&self, executable_path: &str) -> VersionInfo;
}

/// Always returns empty strings (for tests and when lookups are disabled).
#[derive(Copy, Clone, Debug, Default)]
pub struct NullVersionInfo;

impl VersionInfoSource for NullVersionInfo {
    fn lookup(&self, _executable_path: &str) -> VersionInfo {
        VersionInfo::default()
    }
}

/// Reads the version resource with `GetFileVersionInfoW`/`VerQueryValueW`.
///
/// Tries the resource's first translation, then the code pages .NET's
/// `FileVersionInfo` falls back to (`040904B0`, `040904E4`, `04090000`).
#[derive(Copy, Clone, Debug, Default)]
pub struct Win32VersionInfo;

impl VersionInfoSource for Win32VersionInfo {
    fn lookup(&self, executable_path: &str) -> VersionInfo {
        let Some(block) = read_block(executable_path) else {
            return VersionInfo::default();
        };
        let mut languages = Vec::new();
        if let Some(first) = first_translation(&block) {
            languages.push(first);
        }
        for fallback in ["040904B0", "040904E4", "04090000"] {
            if !languages.iter().any(|l| l == fallback) {
                languages.push(fallback.to_owned());
            }
        }
        let value = |name: &str| {
            languages
                .iter()
                .find_map(|language| {
                    query_string(&block, &format!("\\StringFileInfo\\{language}\\{name}"))
                })
                .map(|text| truncate_utf16(dotnet_trim(&text), MAX_PRODUCT_UNITS).to_owned())
                .unwrap_or_default()
        };
        VersionInfo {
            product_name: value("ProductName"),
            company_name: value("CompanyName"),
        }
    }
}

fn read_block(path: &str) -> Option<Vec<u8>> {
    if path.contains('\0') {
        return None;
    }
    let wide = HSTRING::from(path);
    // SAFETY: `wide` is a NUL-terminated HSTRING that outlives the call.
    let size = unsafe { GetFileVersionInfoSizeW(&wide, None) };
    if size == 0 || size > MAX_VERSION_RESOURCE_BYTES {
        return None;
    }
    let mut block = vec![0u8; size as usize];
    // SAFETY: `block` is writable for `size` bytes, which is the length passed.
    unsafe { GetFileVersionInfoW(&wide, None, size, block.as_mut_ptr().cast()) }.ok()?;
    Some(block)
}

/// Queries `sub_block`, returning a pointer into `block` and the value length
/// as reported by the API, after checking the range lies inside `block`.
fn query(block: &[u8], sub_block: &str) -> Option<(*const u8, usize)> {
    let wide = HSTRING::from(sub_block);
    let mut pointer: *mut core::ffi::c_void = core::ptr::null_mut();
    let mut length = 0u32;
    // SAFETY: `block` is a version-info block filled by GetFileVersionInfoW;
    // the sub-block name is NUL-terminated; both out-pointers are valid.
    let found = unsafe { VerQueryValueW(block.as_ptr().cast(), &wide, &mut pointer, &mut length) };
    if !found.as_bool() || pointer.is_null() {
        return None;
    }
    let start = block.as_ptr() as usize;
    let at = pointer as usize;
    if at < start || at >= start + block.len() {
        return None;
    }
    Some((pointer as *const u8, length as usize))
}

fn first_translation(block: &[u8]) -> Option<String> {
    let (pointer, length) = query(block, "\\VarFileInfo\\Translation")?;
    let offset = pointer as usize - block.as_ptr() as usize;
    // For Translation the length is in bytes; each entry is two u16 values.
    if length < 4 || offset + 4 > block.len() {
        return None;
    }
    let language = u16::from_le_bytes([block[offset], block[offset + 1]]);
    let code_page = u16::from_le_bytes([block[offset + 2], block[offset + 3]]);
    Some(format!("{language:04X}{code_page:04X}"))
}

fn query_string(block: &[u8], sub_block: &str) -> Option<String> {
    let (pointer, length) = query(block, sub_block)?;
    let offset = pointer as usize - block.as_ptr() as usize;
    // For strings the length is in UTF-16 units (including the terminator).
    let units = length.min(MAX_VALUE_UNITS as usize);
    let available = (block.len() - offset) / 2;
    let units = units.min(available);
    let text: Vec<u16> = (0..units)
        .map(|i| u16::from_le_bytes([block[offset + 2 * i], block[offset + 2 * i + 1]]))
        .take_while(|unit| *unit != 0)
        .collect();
    let text = String::from_utf16_lossy(&text);
    if text.is_empty() { None } else { Some(text) }
}
