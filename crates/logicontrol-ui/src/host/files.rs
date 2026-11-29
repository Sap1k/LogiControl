// SPDX-License-Identifier: GPL-3.0-or-later

//! File dialogs and file reads for the host, all called on worker threads:
//! the standard Windows open/save dialogs (through `rfd`, which uses
//! `IFileOpenDialog`/`IFileSaveDialog` and initialises COM on the calling
//! thread), bounded import reads, and an executable's version resource.

use std::io::{self, Read};
use std::num::NonZeroIsize;
use std::path::{Path, PathBuf};

use slint::winit_030::winit::raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawWindowHandle,
    Win32WindowHandle, WindowHandle,
};

use crate::document::MAX_IMPORT_BYTES;
use crate::reduce::{PickKind, PickOutcome, SaveFileKind};

/// The main window's `HWND` as an owner for dialogs on another thread.
#[derive(Copy, Clone, Debug)]
pub struct Owner(pub Option<NonZeroIsize>);

impl HasWindowHandle for Owner {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let hwnd = self.0.ok_or(HandleError::Unavailable)?;
        let raw = RawWindowHandle::Win32(Win32WindowHandle::new(hwnd));
        // SAFETY: the HWND belongs to the UI's main window, which outlives
        // every dialog (the process ends only after the event loop).
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

impl HasDisplayHandle for Owner {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Ok(DisplayHandle::windows())
    }
}

fn dialog(owner: Owner) -> rfd::FileDialog {
    let d = rfd::FileDialog::new();
    if owner.0.is_some() {
        d.set_parent(&owner)
    } else {
        d
    }
}

/// Shows the open dialog for `kind` and reads what was picked.
pub fn pick(owner: Owner, kind: PickKind) -> PickOutcome {
    match kind {
        PickKind::Executable => {
            let Some(path) = dialog(owner)
                .set_title(crate::strings::DIALOG_PICK_EXECUTABLE)
                .add_filter(crate::strings::FILTER_PROGRAMS, &["exe"])
                .pick_file()
            else {
                return PickOutcome::Cancelled;
            };
            let (product_name, publisher) = version_strings(&path);
            PickOutcome::Executable {
                path: path.display().to_string(),
                product_name,
                publisher,
            }
        }
        PickKind::ImportFile => {
            let Some(path) = dialog(owner)
                .set_title(crate::strings::DIALOG_IMPORT)
                .add_filter(crate::strings::FILTER_PROFILES, &["json"])
                .pick_file()
            else {
                return PickOutcome::Cancelled;
            };
            match read_import(&path) {
                Ok(bytes) => PickOutcome::ImportFile {
                    file_name: path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    bytes,
                },
                Err(error) => PickOutcome::Failed(error.to_string()),
            }
        }
    }
}

/// Shows the save dialog and writes `bytes`; the saved path, `Ok(None)` when
/// cancelled, or an error sentence.
pub fn save(
    owner: Owner,
    kind: SaveFileKind,
    suggested_name: &str,
    bytes: &[u8],
) -> Result<Option<String>, String> {
    let (title, filter, extension) = match kind {
        SaveFileKind::ExportFile => (
            crate::strings::DIALOG_EXPORT,
            crate::strings::FILTER_PROFILES,
            "json",
        ),
        SaveFileKind::SupportBundle => (
            crate::strings::DIALOG_BUNDLE,
            crate::strings::FILTER_ZIP,
            "zip",
        ),
    };
    let Some(path) = dialog(owner)
        .set_title(title)
        .set_file_name(suggested_name)
        .add_filter(filter, &[extension])
        .save_file()
    else {
        return Ok(None);
    };
    write_file(&path, bytes).map_err(|e| e.to_string())?;
    Ok(Some(path.display().to_string()))
}

/// Writes through a temp file in the same folder, so a failed write never
/// leaves half a file under the chosen name.
pub fn write_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = PathBuf::from(temp);
    let result = std::fs::write(&temp, bytes).and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// Reads at most [`MAX_IMPORT_BYTES`] + 1 bytes, so the parser can tell an
/// oversized file without the whole file ever being read.
pub fn read_import(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_IMPORT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// `ProductName` and `CompanyName` from an executable's version resource.
pub fn version_strings(path: &Path) -> (Option<String>, Option<String>) {
    use windows::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
    };
    use windows::core::{HSTRING, PCWSTR};

    let file = HSTRING::from(path.as_os_str());
    // SAFETY: valid NUL-terminated path; the buffer has the size the first
    // call reported; VerQueryValueW returns pointers into that buffer, which
    // are read only while it is alive and within the reported lengths.
    unsafe {
        let size = GetFileVersionInfoSizeW(PCWSTR(file.as_ptr()), None);
        if size == 0 {
            return (None, None);
        }
        let mut data = vec![0u8; size as usize];
        if GetFileVersionInfoW(PCWSTR(file.as_ptr()), None, size, data.as_mut_ptr().cast()).is_err()
        {
            return (None, None);
        }
        let query = |sub: &str| -> Option<(*const u8, u32)> {
            let sub = HSTRING::from(sub);
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            VerQueryValueW(
                data.as_ptr().cast(),
                PCWSTR(sub.as_ptr()),
                &mut ptr,
                &mut len,
            )
            .as_bool()
            .then_some((ptr as *const u8, len))
            .filter(|(p, l)| !p.is_null() && *l > 0)
        };
        // First translation, else US English / Unicode.
        let lang = query(r"\VarFileInfo\Translation")
            .filter(|(_, len)| *len >= 4)
            .map(|(p, _)| {
                let words = std::slice::from_raw_parts(p.cast::<u16>(), 2);
                format!("{:04x}{:04x}", words[0], words[1])
            })
            .unwrap_or_else(|| "040904b0".to_owned());
        let text = |name: &str| -> Option<String> {
            let (p, len) = query(&format!(r"\StringFileInfo\{lang}\{name}"))?;
            let chars = std::slice::from_raw_parts(p.cast::<u16>(), len as usize);
            let end = chars.iter().position(|&c| c == 0).unwrap_or(chars.len());
            let value = String::from_utf16_lossy(&chars[..end]).trim().to_owned();
            (!value.is_empty()).then_some(value)
        };
        (text("ProductName"), text("CompanyName"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_read_stops_one_byte_past_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.json");
        std::fs::write(&big, vec![b' '; MAX_IMPORT_BYTES + 1000]).unwrap();
        assert_eq!(read_import(&big).unwrap().len(), MAX_IMPORT_BYTES + 1);
        let small = dir.path().join("small.json");
        std::fs::write(&small, b"{}").unwrap();
        assert_eq!(read_import(&small).unwrap(), b"{}");
        assert!(read_import(&dir.path().join("missing.json")).is_err());
    }

    #[test]
    fn written_files_replace_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("export.json");
        write_file(&path, b"one").unwrap();
        write_file(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn version_resource_of_a_system_program() {
        // notepad.exe ships with Windows and carries a version resource.
        let windir = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let notepad = Path::new(&windir).join("System32").join("notepad.exe");
        if notepad.is_file() {
            let (product, company) = version_strings(&notepad);
            assert!(product.is_some() || company.is_some());
        }
        assert_eq!(
            version_strings(Path::new(r"Z:\does\not\exist.exe")),
            (None, None)
        );
    }
}
