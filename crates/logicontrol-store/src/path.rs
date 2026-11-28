// SPDX-License-Identifier: GPL-3.0-or-later

//! Executable path normalisation, ported from the legacy
//! `BrokerProfileStore.NormalizeExecutablePath` (which `ClientProcessIdentity`
//! also used): `Trim()`, `Path.GetFullPath`, `.exe` extension, length limit.

use crate::text::{dotnet_trim, eq_ordinal_ignore_case, utf16_len};
use logicontrol_protocol::ipc::ErrorKind;
use windows::Win32::Storage::FileSystem::{GetFullPathNameW, GetLongPathNameW};
use windows::core::HSTRING;

/// Longest stored executable path, in UTF-16 code units.
pub const MAX_EXECUTABLE_PATH_UNITS: usize = 1024;

/// Longest input handed to the operating system, in UTF-16 code units
/// (the Win32 long-path limit). Longer input is rejected as too long.
const MAX_INPUT_PATH_UNITS: usize = 32_767;

/// Why a path could not be normalised. Mirrors the .NET exceptions the legacy
/// function threw (`ArgumentException` / `ArgumentOutOfRangeException`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PathError {
    /// Null, empty or whitespace only (`ArgumentException`).
    Required,
    /// Embedded NUL (`ArgumentException` from `Path.GetFullPath`).
    InvalidCharacter,
    /// Not fully qualified (the Rust store's stricter public API only).
    NotFullyQualified,
    /// The extension is not `.exe` (`ArgumentException`).
    NotExecutable,
    /// Longer than [`MAX_EXECUTABLE_PATH_UNITS`] after normalisation
    /// (`ArgumentOutOfRangeException`).
    TooLong,
    /// The operating system could not resolve the path.
    Unresolvable,
}

impl PathError {
    /// The IPC error kind reported for this failure.
    pub const fn error_kind(&self) -> ErrorKind {
        match self {
            PathError::Required => ErrorKind::PathRequired,
            PathError::TooLong => ErrorKind::PathTooLong,
            PathError::InvalidCharacter
            | PathError::NotFullyQualified
            | PathError::NotExecutable
            | PathError::Unresolvable => ErrorKind::PathNotExecutable,
        }
    }

    /// English detail text.
    pub const fn message(&self) -> &'static str {
        match self {
            PathError::Required => "An executable path is required.",
            PathError::InvalidCharacter => "The executable path contains a null character.",
            PathError::NotFullyQualified => "The executable path must be fully qualified.",
            PathError::NotExecutable => "A profile executable must have an .exe extension.",
            PathError::TooLong => "Text cannot exceed 1024 characters.",
            PathError::Unresolvable => "The executable path could not be resolved.",
        }
    }
}

impl std::fmt::Display for PathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for PathError {}

/// Normalises an executable path exactly as the legacy store did.
///
/// Steps: reject blank input; `Trim()`; reject an embedded NUL; resolve with
/// `GetFullPathNameW` (`\\?\` paths are returned unchanged, as .NET does) and
/// expand existing 8.3 components when the result contains `~`; require an
/// `.exe` extension (ordinal, case-insensitive); require at most
/// [`MAX_EXECUTABLE_PATH_UNITS`] UTF-16 units.
///
/// Relative input is resolved against the process current directory, like the
/// legacy function. The store's public API additionally requires a fully
/// qualified path (see [`normalize_qualified_executable_path`]).
pub fn normalize_executable_path(input: &str) -> Result<String, PathError> {
    let trimmed = dotnet_trim(input);
    if trimmed.is_empty() {
        return Err(PathError::Required);
    }
    if trimmed.contains('\0') {
        return Err(PathError::InvalidCharacter);
    }
    if utf16_len(trimmed) > MAX_INPUT_PATH_UNITS {
        return Err(PathError::TooLong);
    }
    let full = if is_extended(trimmed) {
        trimmed.to_owned()
    } else {
        let resolved = full_path_name(trimmed)?;
        if resolved.contains('~') {
            expand_short_names(&resolved)
        } else {
            resolved
        }
    };
    if !eq_ordinal_ignore_case(extension(&full), ".exe") {
        return Err(PathError::NotExecutable);
    }
    let full = dotnet_trim(&full);
    if full.is_empty() {
        return Err(PathError::Required);
    }
    if utf16_len(full) > MAX_EXECUTABLE_PATH_UNITS {
        return Err(PathError::TooLong);
    }
    Ok(full.to_owned())
}

/// [`normalize_executable_path`] for the store's public API: the trimmed input
/// must be fully qualified (`X:\`, UNC, `\\?\` or `\\.\`), so the result never
/// depends on the broker's current directory.
pub fn normalize_qualified_executable_path(input: &str) -> Result<String, PathError> {
    let trimmed = dotnet_trim(input);
    if trimmed.is_empty() {
        return Err(PathError::Required);
    }
    if !is_fully_qualified(trimmed) {
        return Err(PathError::NotFullyQualified);
    }
    normalize_executable_path(trimmed)
}

/// .NET `Path.IsPathFullyQualified` on Windows.
pub fn is_fully_qualified(path: &str) -> bool {
    let bytes: Vec<char> = path.chars().take(3).collect();
    let sep = |c: char| c == '\\' || c == '/';
    match bytes.as_slice() {
        [a, b, ..] if sep(*a) && (sep(*b) || *b == '?') => true,
        [d, ':', s] if d.is_ascii_alphabetic() && sep(*s) => true,
        _ => false,
    }
}

/// .NET `Path.GetFileName` for a Windows path: the text after the last
/// separator (or after a `X:` drive prefix when there is no separator).
pub fn file_name(path: &str) -> &str {
    let after_sep = match path.rfind(['\\', '/']) {
        Some(index) => &path[index + 1..],
        None => path,
    };
    let mut chars = after_sep.chars();
    match (chars.next(), chars.next()) {
        (Some(d), Some(':')) if d.is_ascii_alphabetic() && after_sep.len() == path.len() => {
            &after_sep[2..]
        }
        _ => after_sep,
    }
}

/// .NET `Path.GetExtension`: from the last `.` after the last separator, or
/// empty when there is none or the `.` is the final character.
fn extension(path: &str) -> &str {
    for (index, c) in path.char_indices().rev() {
        if c == '.' {
            return if index + 1 == path.len() {
                ""
            } else {
                &path[index..]
            };
        }
        if c == '\\' || c == '/' {
            break;
        }
    }
    ""
}

/// `\\?\` or `\??\` (.NET `PathInternal.IsExtended`).
fn is_extended(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 4
        && b[0] == b'\\'
        && (b[1] == b'\\' || b[1] == b'?')
        && b[2] == b'?'
        && b[3] == b'\\'
}

fn full_path_name(path: &str) -> Result<String, PathError> {
    let wide = HSTRING::from(path);
    let mut buffer = vec![0u16; 260];
    for _ in 0..4 {
        // SAFETY: `wide` is a NUL-terminated HSTRING that outlives the call; the buffer
        // slice is valid for writes of its length, which the API receives.
        let written = unsafe { GetFullPathNameW(&wide, Some(&mut buffer), None) };
        let written = written as usize;
        if written == 0 {
            return Err(PathError::Unresolvable);
        }
        if written < buffer.len() {
            return String::from_utf16(&buffer[..written]).map_err(|_| PathError::Unresolvable);
        }
        // Too small: `written` is the required size including the terminator.
        buffer = vec![0u16; written + 1];
    }
    Err(PathError::Unresolvable)
}

fn long_path_name(path: &str) -> Option<String> {
    let wide = HSTRING::from(path);
    let mut buffer = vec![0u16; 260];
    for _ in 0..4 {
        // SAFETY: `wide` is a NUL-terminated HSTRING that outlives the call; the buffer
        // slice is valid for writes of its length, which the API receives.
        let written = unsafe { GetLongPathNameW(&wide, Some(&mut buffer)) };
        let written = written as usize;
        if written == 0 {
            return None;
        }
        if written < buffer.len() {
            return String::from_utf16(&buffer[..written]).ok();
        }
        buffer = vec![0u16; written + 1];
    }
    None
}

/// .NET `PathHelper.TryExpandShortFileName`: expand the longest existing
/// prefix with `GetLongPathNameW` and append the rest unchanged.
fn expand_short_names(full: &str) -> String {
    if let Some(expanded) = long_path_name(full) {
        return expanded;
    }
    let mut end = full.len();
    while let Some(index) = full[..end].rfind(['\\', '/']) {
        let prefix = &full[..index];
        if prefix.is_empty() {
            break;
        }
        // Keep the root's separator (`C:` alone would mean "current directory on C:").
        let (candidate, rest) = if prefix.ends_with(':') {
            (&full[..=index], &full[index + 1..])
        } else {
            (prefix, &full[index..])
        };
        if let Some(expanded) = long_path_name(candidate) {
            let mut result = expanded;
            if result.ends_with(['\\', '/']) && rest.starts_with(['\\', '/']) {
                result.pop();
            }
            result.push_str(rest);
            return result;
        }
        end = index;
    }
    full.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualification_matches_dotnet() {
        assert!(is_fully_qualified(r"C:\a.exe"));
        assert!(is_fully_qualified("C:/a.exe"));
        assert!(is_fully_qualified(r"\\server\share\a.exe"));
        assert!(is_fully_qualified("//server/share/a.exe"));
        assert!(is_fully_qualified(r"\\?\C:\a.exe"));
        assert!(is_fully_qualified(r"\\.\C:\a.exe"));
        assert!(!is_fully_qualified("C:a.exe"));
        assert!(!is_fully_qualified(r"\a.exe"));
        assert!(!is_fully_qualified("a.exe"));
        assert!(!is_fully_qualified(r".\a.exe"));
    }

    #[test]
    fn file_names_and_extensions() {
        assert_eq!(file_name(r"C:\Games\rally.exe"), "rally.exe");
        assert_eq!(file_name("C:/Games/rally.exe"), "rally.exe");
        assert_eq!(file_name("C:rally.exe"), "rally.exe");
        assert_eq!(file_name("rally.exe"), "rally.exe");
        assert_eq!(extension(r"C:\a\.exe"), ".exe");
        assert_eq!(extension(r"C:\a.b\c"), "");
        assert_eq!(extension(r"C:\a\b."), "");
    }

    #[test]
    fn qualified_api_rejects_relative_input() {
        assert_eq!(
            normalize_qualified_executable_path("game.exe"),
            Err(PathError::NotFullyQualified)
        );
        assert_eq!(
            normalize_qualified_executable_path("   "),
            Err(PathError::Required)
        );
        assert_eq!(
            normalize_qualified_executable_path(r"C:\Games\..\game.exe").as_deref(),
            Ok(r"C:\game.exe")
        );
    }
}
