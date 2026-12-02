// SPDX-License-Identifier: GPL-3.0-or-later

//! The real registry, the elevation check and the default state directory.
//!
//! Nothing in the test suite calls into this module's system-facing
//! functions; they are compile-checked only.

use crate::registry::{Registry, RegistryError};
use crate::value::{Hive, KeyLocation, RegValue, View};
use std::path::PathBuf;
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, HANDLE, WIN32_ERROR,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_CREATE_SUB_KEY, KEY_ENUMERATE_SUB_KEYS,
    KEY_QUERY_VALUE, KEY_SET_VALUE, KEY_WOW64_32KEY, KEY_WOW64_64KEY, REG_OPTION_NON_VOLATILE,
    REG_SAM_FLAGS, REG_VALUE_TYPE, RegCreateKeyExW, RegDeleteKeyExW, RegDeleteValueW,
    RegEnumKeyExW, RegEnumValueW, RegOpenKeyExW, RegQueryInfoKeyW, RegQueryValueExW,
    RegSetValueExW,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::{HSTRING, Owned, PCWSTR, PWSTR};

/// A failed query of the process or the system (elevation, known folders).
#[derive(Debug, thiserror::Error)]
pub enum SystemError {
    /// `OpenProcessToken` failed.
    #[error("cannot open the process token: {}", .0.message())]
    OpenProcessToken(#[source] windows::core::Error),
    /// `GetTokenInformation(TokenElevation)` failed.
    #[error("cannot query token elevation: {}", .0.message())]
    TokenElevation(#[source] windows::core::Error),
    /// `SHGetKnownFolderPath(FOLDERID_ProgramFiles)` failed.
    #[error("cannot locate Program Files: {}", .0.message())]
    ProgramFiles(#[source] windows::core::Error),
    /// The Program Files path the shell returned is not valid UTF-16.
    #[error("Program Files path is not valid UTF-16: {0}")]
    ProgramFilesNotUnicode(#[source] std::string::FromUtf16Error),
}

/// Whether the current process token is elevated (`TokenElevation`).
pub fn is_elevated() -> Result<bool, SystemError> {
    let mut token = HANDLE::default();
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing;
    // `token` is a valid out pointer for the duration of the call.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(SystemError::OpenProcessToken)?;
    // SAFETY: OpenProcessToken succeeded, so `token` is an open handle this
    // function owns; Owned closes it exactly once.
    let token = unsafe { Owned::new(token) };
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    // SAFETY: the buffer is a TOKEN_ELEVATION of the size passed, and both
    // pointers stay valid for the call.
    unsafe {
        GetTokenInformation(
            *token,
            TokenElevation,
            Some(std::ptr::from_mut(&mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    }
    .map_err(SystemError::TokenElevation)?;
    Ok(elevation.TokenIsElevated != 0)
}

/// Sub-directory of Program Files holding the manifest and backups.
pub const STATE_SUBDIR: [&str; 2] = ["LogiControl", "Setup"];

/// `%ProgramFiles%\LogiControl\Setup`, resolved through the known-folder API
/// (not the environment, which the invoking user controls).
///
/// Program Files is writable only by administrators and SYSTEM, and a
/// standard user cannot pre-create a directory there, so an elevated
/// `unregister` can trust what it reads. (`%ProgramData%` lets standard users
/// create subdirectories they then own, so it would need its own ACL work.)
pub fn default_state_dir() -> Result<PathBuf, SystemError> {
    // SAFETY: FOLDERID_ProgramFiles is a valid known-folder ID; on success
    // the returned string is CoTaskMemAlloc'd and freed below exactly once.
    let raw: PWSTR = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None) }
        .map_err(SystemError::ProgramFiles)?;
    // SAFETY: `raw` is a NUL-terminated string returned by the shell.
    let text = unsafe { raw.to_string() };
    // SAFETY: `raw` came from SHGetKnownFolderPath and is not used afterwards.
    unsafe { CoTaskMemFree(Some(raw.0.cast_const().cast())) };
    let base = text.map_err(SystemError::ProgramFilesNotUnicode)?;
    let mut path = PathBuf::from(base);
    path.extend(STATE_SUBDIR);
    Ok(path)
}

/// The Windows registry.
#[derive(Debug, Default)]
pub struct WindowsRegistry;

fn root(hive: Hive) -> HKEY {
    match hive {
        Hive::LocalMachine => HKEY_LOCAL_MACHINE,
        Hive::CurrentUser => HKEY_CURRENT_USER,
    }
}

fn view_flag(view: View) -> REG_SAM_FLAGS {
    match view {
        View::Bits64 => KEY_WOW64_64KEY,
        View::Bits32 => KEY_WOW64_32KEY,
    }
}

fn error(
    operation: &'static str,
    key: &KeyLocation,
    value: Option<&str>,
    status: WIN32_ERROR,
) -> RegistryError {
    RegistryError {
        operation,
        key: key.clone(),
        value: value.map(str::to_owned),
        message: windows::core::Error::from(status).message(),
    }
}

/// Opens `key` with `access` in its view; `None` if it does not exist.
fn open(
    operation: &'static str,
    key: &KeyLocation,
    access: REG_SAM_FLAGS,
) -> Result<Option<Owned<HKEY>>, RegistryError> {
    let mut handle = HKEY::default();
    let path = HSTRING::from(key.path.as_str());
    // SAFETY: `path` outlives the call and `handle` is a valid out pointer.
    let status = unsafe {
        RegOpenKeyExW(
            root(key.hive),
            &path,
            None,
            access | view_flag(key.view),
            &mut handle,
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if status.is_err() {
        return Err(error(operation, key, None, status));
    }
    // SAFETY: RegOpenKeyExW succeeded, so `handle` is an open key owned here.
    Ok(Some(unsafe { Owned::new(handle) }))
}

fn wide_to_string(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

/// Longest subkey name, value name and value data of an open key.
fn key_info(handle: HKEY) -> Result<(u32, u32, u32), WIN32_ERROR> {
    let (mut max_subkey, mut max_name, mut max_data) = (0u32, 0u32, 0u32);
    // SAFETY: every out pointer is valid for the call; unused ones are None.
    let status = unsafe {
        RegQueryInfoKeyW(
            handle,
            None,
            None,
            None,
            None,
            Some(&mut max_subkey),
            None,
            None,
            Some(&mut max_name),
            Some(&mut max_data),
            None,
            None,
        )
    };
    if status.is_err() {
        return Err(status);
    }
    Ok((max_subkey, max_name, max_data))
}

impl Registry for WindowsRegistry {
    fn key_exists(&self, key: &KeyLocation) -> Result<bool, RegistryError> {
        Ok(open("open key", key, KEY_QUERY_VALUE)?.is_some())
    }

    fn read_value(&self, key: &KeyLocation, name: &str) -> Result<Option<RegValue>, RegistryError> {
        let Some(handle) = open("read value", key, KEY_QUERY_VALUE)? else {
            return Ok(None);
        };
        let wide_name = HSTRING::from(name);
        let mut buffer: Vec<u8> = Vec::new();
        loop {
            let mut kind = REG_VALUE_TYPE::default();
            let mut size = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
            let data = if buffer.is_empty() {
                None
            } else {
                Some(buffer.as_mut_ptr())
            };
            // SAFETY: `data` points at `size` writable bytes (or is None to
            // query the size); the other pointers are valid for the call.
            let status = unsafe {
                RegQueryValueExW(
                    *handle,
                    &wide_name,
                    None,
                    Some(&mut kind),
                    data,
                    Some(&mut size),
                )
            };
            if status == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if status == ERROR_MORE_DATA || (status.is_ok() && data.is_none() && size > 0) {
                buffer.resize(size as usize, 0);
                continue;
            }
            if status.is_err() {
                return Err(error("read value", key, Some(name), status));
            }
            buffer.truncate(size as usize);
            return Ok(Some(RegValue::from_raw(kind.0, buffer)));
        }
    }

    fn values(&self, key: &KeyLocation) -> Result<Vec<(String, RegValue)>, RegistryError> {
        let Some(handle) = open("list values", key, KEY_QUERY_VALUE)? else {
            return Ok(Vec::new());
        };
        let (_, max_name, max_data) =
            key_info(*handle).map_err(|s| error("list values", key, None, s))?;
        let mut name = vec![0u16; max_name as usize + 1];
        let mut data = vec![0u8; max_data as usize];
        let mut out = Vec::new();
        let mut index = 0u32;
        loop {
            let mut name_len = name.len() as u32;
            let mut data_len = data.len() as u32;
            let mut kind = 0u32;
            // SAFETY: `name` holds `name_len` u16s and `data` holds `data_len`
            // bytes; the other pointers are valid for the call.
            let status = unsafe {
                RegEnumValueW(
                    *handle,
                    index,
                    Some(PWSTR(name.as_mut_ptr())),
                    &mut name_len,
                    None,
                    Some(&mut kind),
                    Some(data.as_mut_ptr()),
                    Some(&mut data_len),
                )
            };
            if status == ERROR_NO_MORE_ITEMS {
                return Ok(out);
            }
            if status == ERROR_MORE_DATA {
                // Changed since RegQueryInfoKeyW; grow and retry this index.
                name.resize(name.len() * 2 + 256, 0);
                data.resize((data_len as usize).max(data.len() * 2 + 256), 0);
                continue;
            }
            if status.is_err() {
                return Err(error("list values", key, None, status));
            }
            out.push((
                wide_to_string(&name[..name_len as usize]),
                RegValue::from_raw(kind, data[..data_len as usize].to_vec()),
            ));
            index += 1;
        }
    }

    fn subkeys(&self, key: &KeyLocation) -> Result<Vec<String>, RegistryError> {
        let Some(handle) = open(
            "list subkeys",
            key,
            KEY_ENUMERATE_SUB_KEYS | KEY_QUERY_VALUE,
        )?
        else {
            return Ok(Vec::new());
        };
        let (max_subkey, _, _) =
            key_info(*handle).map_err(|s| error("list subkeys", key, None, s))?;
        let mut name = vec![0u16; max_subkey as usize + 1];
        let mut out = Vec::new();
        let mut index = 0u32;
        loop {
            let mut name_len = name.len() as u32;
            // SAFETY: `name` holds `name_len` u16s; unused pointers are None.
            let status = unsafe {
                RegEnumKeyExW(
                    *handle,
                    index,
                    Some(PWSTR(name.as_mut_ptr())),
                    &mut name_len,
                    None,
                    None,
                    None,
                    None,
                )
            };
            if status == ERROR_NO_MORE_ITEMS {
                return Ok(out);
            }
            if status == ERROR_MORE_DATA {
                name.resize(name.len() * 2 + 256, 0);
                continue;
            }
            if status.is_err() {
                return Err(error("list subkeys", key, None, status));
            }
            out.push(wide_to_string(&name[..name_len as usize]));
            index += 1;
        }
    }

    fn create_key(&mut self, key: &KeyLocation) -> Result<(), RegistryError> {
        let mut handle = HKEY::default();
        let path = HSTRING::from(key.path.as_str());
        // SAFETY: `path` outlives the call and `handle` is a valid out pointer.
        let status = unsafe {
            RegCreateKeyExW(
                root(key.hive),
                &path,
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_CREATE_SUB_KEY | view_flag(key.view),
                None,
                &mut handle,
                None,
            )
        };
        if status.is_err() {
            return Err(error("create key", key, None, status));
        }
        // SAFETY: RegCreateKeyExW succeeded; the handle is closed on drop.
        drop(unsafe { Owned::new(handle) });
        Ok(())
    }

    fn set_value(
        &mut self,
        key: &KeyLocation,
        name: &str,
        value: &RegValue,
    ) -> Result<(), RegistryError> {
        let handle = open("write value", key, KEY_SET_VALUE)?.ok_or_else(|| RegistryError {
            operation: "write value",
            key: key.clone(),
            value: Some(name.to_owned()),
            message: "the key does not exist".to_owned(),
        })?;
        let bytes = value.to_raw_bytes();
        let wide_name = HSTRING::from(name);
        // SAFETY: `bytes` and `wide_name` outlive the call.
        let status = unsafe {
            RegSetValueExW(
                *handle,
                &wide_name,
                None,
                REG_VALUE_TYPE(value.kind()),
                Some(&bytes),
            )
        };
        if status.is_err() {
            return Err(error("write value", key, Some(name), status));
        }
        Ok(())
    }

    fn delete_value(&mut self, key: &KeyLocation, name: &str) -> Result<(), RegistryError> {
        let Some(handle) = open("delete value", key, KEY_SET_VALUE)? else {
            return Ok(());
        };
        let wide_name = HSTRING::from(name);
        // SAFETY: `wide_name` outlives the call.
        let status = unsafe { RegDeleteValueW(*handle, &wide_name) };
        if status.is_err() && status != ERROR_FILE_NOT_FOUND {
            return Err(error("delete value", key, Some(name), status));
        }
        Ok(())
    }

    fn delete_key(&mut self, key: &KeyLocation) -> Result<(), RegistryError> {
        // RegDeleteKeyExW refuses keys with subkeys but deletes keys that
        // still hold values, so check for values first.
        let Some(handle) = open("delete key", key, KEY_QUERY_VALUE | KEY_ENUMERATE_SUB_KEYS)?
        else {
            return Ok(());
        };
        let mut values = 0u32;
        let mut subkeys = 0u32;
        // SAFETY: the out pointers are valid for the call; unused ones are None.
        let status = unsafe {
            RegQueryInfoKeyW(
                *handle,
                None,
                None,
                None,
                Some(&mut subkeys),
                None,
                None,
                Some(&mut values),
                None,
                None,
                None,
                None,
            )
        };
        if status.is_err() {
            return Err(error("delete key", key, None, status));
        }
        drop(handle);
        if values > 0 || subkeys > 0 {
            return Err(RegistryError {
                operation: "delete key",
                key: key.clone(),
                value: None,
                message: "the key is not empty".to_owned(),
            });
        }
        let path = HSTRING::from(key.path.as_str());
        // SAFETY: `path` outlives the call.
        let status = unsafe { RegDeleteKeyExW(root(key.hive), &path, view_flag(key.view).0, None) };
        if status.is_err() && status != ERROR_FILE_NOT_FOUND {
            return Err(error("delete key", key, None, status));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_flags_and_roots_are_distinct() {
        assert_eq!(view_flag(View::Bits64), KEY_WOW64_64KEY);
        assert_eq!(view_flag(View::Bits32), KEY_WOW64_32KEY);
        assert_ne!(root(Hive::LocalMachine), root(Hive::CurrentUser));
        assert_eq!(wide_to_string(&[0x41, 0x42]), "AB");
    }
}
