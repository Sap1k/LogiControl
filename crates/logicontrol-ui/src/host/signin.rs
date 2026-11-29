// SPDX-License-Identifier: GPL-3.0-or-later

//! Launch at sign-in: the per-user `Run` key value `LogiControl` holding the
//! UI's own path with `--tray`. Behind [`RunValueStore`] so tests use an
//! in-memory store; only [`HkcuRun`] touches the registry.

use std::io;
use std::path::Path;

/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Value name (an IPC instance adds a suffix so test instances never clash).
pub const VALUE_NAME: &str = "LogiControl";

/// A string value store (the Run key).
pub trait RunValueStore: Send {
    fn get(&self, name: &str) -> io::Result<Option<String>>;
    fn set(&self, name: &str, value: &str) -> io::Result<()>;
    fn delete(&self, name: &str) -> io::Result<()>;
}

/// The command written for `exe`: `"C:\...\LogiControl.exe" --tray`.
pub fn startup_command(exe: &Path) -> String {
    format!("\"{}\" --tray", exe.display())
}

/// Launch-at-sign-in over a value store.
pub struct SignIn<S> {
    pub store: S,
    pub value_name: String,
    pub command: String,
}

impl<S: RunValueStore> SignIn<S> {
    /// Enabled only when the value is exactly this UI's command (another
    /// copy of LogiControl elsewhere does not count).
    pub fn is_enabled(&self) -> io::Result<bool> {
        Ok(self
            .store
            .get(&self.value_name)?
            .is_some_and(|v| v.trim().eq_ignore_ascii_case(&self.command)))
    }

    /// Writes or removes the value; removes it only when it is ours. Returns
    /// the state read back afterwards.
    pub fn set_enabled(&self, enabled: bool) -> io::Result<bool> {
        if enabled {
            self.store.set(&self.value_name, &self.command)?;
        } else if self.is_enabled()? {
            self.store.delete(&self.value_name)?;
        }
        self.is_enabled()
    }
}

/// The real per-user Run key.
pub struct HkcuRun;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn os_error(code: windows::Win32::Foundation::WIN32_ERROR) -> io::Error {
    io::Error::from_raw_os_error(code.0 as i32)
}

impl RunValueStore for HkcuRun {
    fn get(&self, name: &str) -> io::Result<Option<String>> {
        use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
        use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
        use windows::core::PCWSTR;
        let key = wide(RUN_KEY);
        let value = wide(name);
        let mut size = 0u32;
        // SAFETY: valid NUL-terminated strings; first call queries the size.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                PCWSTR(value.as_ptr()),
                RRF_RT_REG_SZ,
                None,
                None,
                Some(&mut size),
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            return Err(os_error(status));
        }
        let mut buffer = vec![0u16; (size as usize).div_ceil(2) + 1];
        let mut bytes = (buffer.len() * 2) as u32;
        // SAFETY: `buffer` holds `bytes` bytes.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                PCWSTR(value.as_ptr()),
                RRF_RT_REG_SZ,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_SUCCESS {
            return Err(os_error(status));
        }
        let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
        Ok(Some(String::from_utf16_lossy(&buffer[..len])))
    }

    fn set(&self, name: &str, value: &str) -> io::Result<()> {
        use windows::Win32::Foundation::ERROR_SUCCESS;
        use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW};
        use windows::core::PCWSTR;
        let key = wide(RUN_KEY);
        let name = wide(name);
        let data = wide(value);
        // SAFETY: valid NUL-terminated strings; `data` is `len * 2` bytes.
        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                PCWSTR(name.as_ptr()),
                REG_SZ.0,
                Some(data.as_ptr().cast()),
                (data.len() * 2) as u32,
            )
        };
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(os_error(status))
        }
    }

    fn delete(&self, name: &str) -> io::Result<()> {
        use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
        use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteKeyValueW};
        use windows::core::PCWSTR;
        let key = wide(RUN_KEY);
        let name = wide(name);
        // SAFETY: valid NUL-terminated strings.
        let status = unsafe {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                PCWSTR(name.as_ptr()),
            )
        };
        if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(os_error(status))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Memory(Mutex<HashMap<String, String>>);

    impl RunValueStore for Memory {
        fn get(&self, name: &str) -> io::Result<Option<String>> {
            Ok(self.0.lock().unwrap().get(name).cloned())
        }
        fn set(&self, name: &str, value: &str) -> io::Result<()> {
            self.0.lock().unwrap().insert(name.into(), value.into());
            Ok(())
        }
        fn delete(&self, name: &str) -> io::Result<()> {
            self.0.lock().unwrap().remove(name);
            Ok(())
        }
    }

    fn sign_in() -> SignIn<Memory> {
        SignIn {
            store: Memory::default(),
            value_name: VALUE_NAME.into(),
            command: startup_command(Path::new(r"C:\Apps\LogiControl\LogiControl.exe")),
        }
    }

    #[test]
    fn command_quotes_the_path_and_starts_in_the_tray() {
        assert_eq!(
            startup_command(Path::new(r"C:\Program Files\LogiControl\LogiControl.exe")),
            r#""C:\Program Files\LogiControl\LogiControl.exe" --tray"#
        );
    }

    #[test]
    fn enable_and_disable_round_trip() {
        let s = sign_in();
        assert!(!s.is_enabled().unwrap());
        assert!(s.set_enabled(true).unwrap());
        assert!(s.is_enabled().unwrap());
        assert!(!s.set_enabled(false).unwrap());
        assert_eq!(s.store.get(VALUE_NAME).unwrap(), None);
    }

    #[test]
    fn another_copys_entry_is_not_ours_and_not_removed() {
        let s = sign_in();
        s.store
            .set(VALUE_NAME, r#""D:\Old\LogiControl.exe" --tray"#)
            .unwrap();
        assert!(!s.is_enabled().unwrap());
        assert!(!s.set_enabled(false).unwrap());
        assert!(s.store.get(VALUE_NAME).unwrap().is_some(), "left alone");
    }
}
