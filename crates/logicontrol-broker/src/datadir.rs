// SPDX-License-Identifier: GPL-3.0-or-later

//! Where the broker keeps its profile store and logs.

use std::io;
use std::path::{Path, PathBuf};

/// The folder created under the local application-data folder.
pub const PRODUCT_FOLDER: &str = "LogiControl";

/// Resolves the data directory: `explicit` (made absolute) when given, else
/// `<local app data>\LogiControl` with the base from `local_app_data`, which
/// is only called when needed. Nothing is created.
pub fn resolve(
    explicit: Option<&Path>,
    local_app_data: impl FnOnce() -> io::Result<PathBuf>,
) -> io::Result<PathBuf> {
    match explicit {
        Some(path) if path.as_os_str().is_empty() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the data directory path is empty",
        )),
        Some(path) => std::path::absolute(path),
        None => Ok(local_app_data()?.join(PRODUCT_FOLDER)),
    }
}

/// Resolves (see [`resolve`]) and creates the directory if it is missing.
pub fn resolve_and_create(
    explicit: Option<&Path>,
    local_app_data: impl FnOnce() -> io::Result<PathBuf>,
) -> io::Result<PathBuf> {
    let directory = resolve(explicit, local_app_data)?;
    std::fs::create_dir_all(&directory)?;
    Ok(directory)
}

/// `%LOCALAPPDATA%` through the known-folder API (`FOLDERID_LocalAppData`),
/// not the environment variable.
pub fn local_app_data() -> io::Result<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

    // SAFETY: FOLDERID_LocalAppData is a valid static GUID; no token (current
    // user). On success the returned buffer is a NUL-terminated string owned
    // by us, read once and freed with CoTaskMemFree exactly once below.
    let raw = unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None) }
        .map_err(|error| io::Error::other(format!("SHGetKnownFolderPath failed: {error}")))?;
    // SAFETY: `raw` is the valid NUL-terminated buffer returned above.
    let text = unsafe { raw.to_string() };
    // SAFETY: `raw` was allocated by the shell with CoTaskMemAlloc and is not used afterwards.
    unsafe { CoTaskMemFree(Some(raw.0 as *const _)) };
    let text = text.map_err(|_| io::Error::other("the local app-data path is not valid UTF-16"))?;
    if text.is_empty() {
        return Err(io::Error::other("the local app-data path is empty"));
    }
    Ok(PathBuf::from(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_logicontrol_under_the_injected_base() {
        let base = PathBuf::from(r"C:\Users\Test\AppData\Local");
        assert_eq!(
            resolve(None, || Ok(base.clone())).unwrap(),
            base.join("LogiControl")
        );
    }

    #[test]
    fn explicit_path_wins_and_never_asks_for_the_base() {
        let dir = tempfile::tempdir().unwrap();
        let resolved = resolve(Some(dir.path()), || panic!("base must not be resolved")).unwrap();
        assert_eq!(resolved, dir.path());
        let relative = resolve(Some(Path::new("rel\\data")), || panic!("no")).unwrap();
        assert!(relative.is_absolute());
        assert!(relative.ends_with("rel\\data"));
    }

    #[test]
    fn errors_are_reported() {
        assert!(resolve(Some(Path::new("")), || panic!("no")).is_err());
        let error = resolve(None, || Err(io::Error::other("no known folder"))).unwrap_err();
        assert_eq!(error.to_string(), "no known folder");
    }

    #[test]
    fn missing_directories_are_created() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a").join("b");
        let created = resolve_and_create(Some(&nested), || panic!("no")).unwrap();
        assert!(created.is_dir());
        let base = dir.path().join("base");
        let created = resolve_and_create(None, || Ok(base.clone())).unwrap();
        assert_eq!(created, base.join("LogiControl"));
        assert!(created.is_dir());
    }

    #[test]
    fn creating_under_a_file_fails() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        assert!(resolve_and_create(Some(&file.join("sub")), || panic!("no")).is_err());
    }

    #[test]
    fn known_folder_is_absolute() {
        // Read-only query of the current user's folder; nothing is created.
        let path = local_app_data().unwrap();
        assert!(path.is_absolute());
    }
}
