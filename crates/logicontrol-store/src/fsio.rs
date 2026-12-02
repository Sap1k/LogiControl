// SPDX-License-Identifier: GPL-3.0-or-later

//! File operations of the profile store: bounded reads, the atomic
//! write-through save with `ReplaceFileW`, and non-destructive quarantine.

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_SHARING_VIOLATION,
    ERROR_UNABLE_TO_MOVE_REPLACEMENT_2,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_WRITE_THROUGH, MOVEFILE_WRITE_THROUGH, MoveFileExW, REPLACEFILE_IGNORE_ACL_ERRORS,
    REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW,
};
use windows::core::HSTRING;

/// `path` with `suffix` appended to its file name (`a.json` + `.bak`).
pub fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

/// The outcome of reading one candidate file.
pub enum ReadOutcome {
    Missing,
    TooLarge(u64),
    Bytes(Vec<u8>),
    Unreadable(io::Error),
}

/// Reads `path` unless it is missing or larger than `max_bytes`.
pub fn read_bounded(path: &Path, max_bytes: u64) -> ReadOutcome {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return ReadOutcome::Missing,
        Err(error) => return ReadOutcome::Unreadable(error),
    };
    if !metadata.is_file() {
        return ReadOutcome::Unreadable(io::Error::other("not a regular file"));
    }
    if metadata.len() > max_bytes {
        return ReadOutcome::TooLarge(metadata.len());
    }
    match std::fs::read(path) {
        Ok(bytes) if bytes.len() as u64 > max_bytes => ReadOutcome::TooLarge(bytes.len() as u64),
        Ok(bytes) => ReadOutcome::Bytes(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => ReadOutcome::Missing,
        Err(error) => ReadOutcome::Unreadable(error),
    }
}

fn move_file(from: &Path, to: &Path) -> windows::core::Result<()> {
    let from = HSTRING::from(from);
    let to = HSTRING::from(to);
    // SAFETY: both HSTRINGs are NUL-terminated UTF-16 strings that outlive the call.
    unsafe { MoveFileExW(&from, &to, MOVEFILE_WRITE_THROUGH) }
}

/// Atomically replaces `path` with `bytes`:
/// write `<path>.tmp` with write-through and flush it, then `ReplaceFileW`
/// keeping the previous file as `<path>.bak` (a plain move when `path` does
/// not exist yet). On failure the primary file is left as it was (restored
/// from the backup name if `ReplaceFileW` had already renamed it) and the
/// temporary file is removed.
pub fn atomic_save(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::other("the profile store requires a parent directory"))?;
    std::fs::create_dir_all(directory)?;
    let temporary = with_suffix(path, ".tmp");
    let backup = with_suffix(path, ".bak");
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_WRITE_THROUGH.0)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if let Err(error) = written {
        // Only remove a temporary file this call created; a locked one stays.
        if error.raw_os_error() != Some(ERROR_SHARING_VIOLATION.0 as i32) {
            let _ = std::fs::remove_file(&temporary);
        }
        return Err(error);
    }
    let result = if path.exists() {
        let replaced = HSTRING::from(path);
        let replacement = HSTRING::from(temporary.as_path());
        let backup_wide = HSTRING::from(backup.as_path());
        // SAFETY: all three HSTRINGs are NUL-terminated UTF-16 strings that
        // outlive the call; the reserved pointers are null as required.
        let replaced_result = unsafe {
            ReplaceFileW(
                &replaced,
                &replacement,
                &backup_wide,
                REPLACEFILE_IGNORE_MERGE_ERRORS | REPLACEFILE_IGNORE_ACL_ERRORS,
                None,
                None,
            )
        };
        if let Err(error) = &replaced_result
            && error.code() == ERROR_UNABLE_TO_MOVE_REPLACEMENT_2.to_hresult()
            && !path.exists()
        {
            // The old primary now has the backup name; put it back.
            let _ = move_file(&backup, path);
        }
        replaced_result.map_err(io::Error::from)
    } else {
        move_file(&temporary, path).map_err(io::Error::from)
    };
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Moves `path` aside to `<path>.corrupt-<stamp>` (or `-<stamp>-N` when that
/// name exists) without ever overwriting a file. Falls back to copying when
/// the move is refused. Returns the name the content is preserved under.
pub fn quarantine(path: &Path, stamp: &str) -> io::Result<PathBuf> {
    let mut last_error = io::Error::other("no quarantine name available");
    for attempt in 0..100u32 {
        let suffix = if attempt == 0 {
            format!(".corrupt-{stamp}")
        } else {
            format!(".corrupt-{stamp}-{attempt}")
        };
        let target = with_suffix(path, &suffix);
        if target.exists() {
            continue;
        }
        match move_file(path, &target) {
            Ok(()) => return Ok(target),
            Err(error)
                if error.code() == ERROR_ALREADY_EXISTS.to_hresult()
                    || error.code() == ERROR_FILE_EXISTS.to_hresult() =>
            {
                continue;
            }
            Err(error) => {
                last_error = io::Error::from(error);
                // The file may be open without delete sharing: keep a copy.
                if !target.exists() && std::fs::copy(path, &target).is_ok() {
                    return Ok(target);
                }
                return Err(last_error);
            }
        }
    }
    Err(last_error)
}
