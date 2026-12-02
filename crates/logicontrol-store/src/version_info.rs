// SPDX-License-Identifier: GPL-3.0-or-later

//! Product name and publisher of an executable from its version resource
//! (the strings Explorer shows as "Product name" and "Company").

use crate::document::MAX_PRODUCT_CHARS;
use crate::text::truncate_chars;
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::core::HSTRING;

/// Largest version resource read, in bytes. Real resources are a few KiB.
const MAX_VERSION_RESOURCE_BYTES: u32 = 1024 * 1024;
/// Longest string value read from the resource, in UTF-16 units.
const MAX_VALUE_UNITS: u32 = 4096;

/// Version-resource strings of an executable. Missing values are empty;
/// present values are trimmed and limited to 256 characters so they can be
/// stored by [`crate::ProfileStore::record_application`] unchanged.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VersionInfo {
    /// ProductName, at most 256 characters.
    pub product_name: String,
    /// CompanyName, at most 256 characters.
    pub company_name: String,
}

/// Looks up [`VersionInfo`]. Implementations never fail: anything missing or
/// unreadable yields empty strings.
pub trait VersionInfoSource: Send + Sync {
    /// The strings of the executable at xecutable_path.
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
/// Tries the resource's first translation, then the common English code pages
/// (`040904B0`, `040904E4`, `04090000`).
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
                .map(|text| truncate_chars(text.trim(), MAX_PRODUCT_CHARS).to_owned())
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

/// Queries `sub_block`. Returns the part of `block` from the value's start to
/// the end of `block`, and the value length as the API reports it (bytes for
/// binary values, UTF-16 units for strings). `None` when the value is missing
/// or does not start inside `block`.
fn query<'a>(block: &'a [u8], sub_block: &str) -> Option<(&'a [u8], usize)> {
    let wide = HSTRING::from(sub_block);
    let mut pointer: *mut core::ffi::c_void = core::ptr::null_mut();
    let mut length = 0u32;
    // SAFETY: `block` is a version-info block filled by GetFileVersionInfoW;
    // the sub-block name is NUL-terminated; both out-pointers are valid.
    let found = unsafe { VerQueryValueW(block.as_ptr().cast(), &wide, &mut pointer, &mut length) };
    if !found.as_bool() {
        return None;
    }
    // Only the address is used: the value is read through `block`.
    let offset = (pointer as usize).checked_sub(block.as_ptr() as usize)?;
    let value = block.get(offset..).filter(|value| !value.is_empty())?;
    Some((value, length as usize))
}

fn first_translation(block: &[u8]) -> Option<String> {
    // For Translation the length is in bytes; each entry is two u16 values.
    match query(block, "\\VarFileInfo\\Translation")? {
        (&[l0, l1, c0, c1, ..], length) if length >= 4 => {
            let language = u16::from_le_bytes([l0, l1]);
            let code_page = u16::from_le_bytes([c0, c1]);
            Some(format!("{language:04X}{code_page:04X}"))
        }
        _ => None,
    }
}

fn query_string(block: &[u8], sub_block: &str) -> Option<String> {
    let (value, length) = query(block, sub_block)?;
    // For strings the length is in UTF-16 units (including the terminator).
    let (pairs, _) = value.as_chunks::<2>();
    let units: Vec<u16> = pairs
        .iter()
        .take(length.min(MAX_VALUE_UNITS as usize))
        .map(|&pair| u16::from_le_bytes(pair))
        .take_while(|unit| *unit != 0)
        .collect();
    let text = String::from_utf16_lossy(&units);
    if text.is_empty() { None } else { Some(text) }
}
