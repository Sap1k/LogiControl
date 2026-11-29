// SPDX-License-Identifier: GPL-3.0-or-later

//! Executable paths.
//!
//! Rules: the trimmed input must be an absolute Windows path
//! ([`Path::is_absolute`]: `X:\...`, `\\server\share\...`, `\\?\...`) with an
//! `.exe` extension (ASCII case-insensitive). It is normalised with
//! [`std::path::absolute`] (separators unified, `.`/`..` resolved, trailing
//! dots and spaces dropped; verbatim `\\?\` paths are kept as given) and may be
//! at most [`MAX_EXECUTABLE_PATH_CHARS`] characters long. Two normalised paths
//! name the same executable when their [`str::to_lowercase`] forms are equal.

use crate::text::char_len;
use logicontrol_protocol::ipc::ErrorKind;
use std::path::Path;

/// Longest stored executable path, in characters.
pub const MAX_EXECUTABLE_PATH_CHARS: usize = 1024;

/// Why a path was rejected.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PathError {
    /// Empty or whitespace only.
    Required,
    /// Contains a NUL character.
    InvalidCharacter,
    /// Not an absolute path.
    NotFullyQualified,
    /// The extension is not `.exe`.
    NotExecutable,
    /// Longer than [`MAX_EXECUTABLE_PATH_CHARS`] after normalisation.
    TooLong,
    /// The operating system could not make the path absolute.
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
            PathError::TooLong => "The executable path cannot exceed 1024 characters.",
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

/// Validates and normalises an executable path (see the module docs).
pub fn normalize_executable_path(input: &str) -> Result<String, PathError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(PathError::Required);
    }
    if trimmed.contains('\0') {
        return Err(PathError::InvalidCharacter);
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err(PathError::NotFullyQualified);
    }
    let absolute = std::path::absolute(path).map_err(|_| PathError::Unresolvable)?;
    // `Path::extension` ignores a trailing separator; a directory-shaped path
    // is never an executable.
    let ends_with_separator = absolute
        .as_os_str()
        .to_string_lossy()
        .ends_with(['\\', '/']);
    let is_exe = !ends_with_separator
        && absolute
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return Err(PathError::NotExecutable);
    }
    let text = absolute
        .into_os_string()
        .into_string()
        .map_err(|_| PathError::Unresolvable)?;
    if char_len(&text) > MAX_EXECUTABLE_PATH_CHARS {
        return Err(PathError::TooLong);
    }
    Ok(text)
}

/// The comparison key of a normalised path: its lowercase form.
pub fn executable_key(normalized: &str) -> String {
    normalized.to_lowercase()
}

/// Whether two normalised paths name the same executable.
pub fn same_executable(a: &str, b: &str) -> bool {
    a == b || executable_key(a) == executable_key(b)
}

/// The file-name part of a path (empty when there is none).
pub fn file_name(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalisation_rules() {
        let ok = |input: &str| normalize_executable_path(input).unwrap();
        assert_eq!(ok(r"C:\Games\game.exe"), r"C:\Games\game.exe");
        assert_eq!(ok("  C:/Games/Example/../game.EXE "), r"C:\Games\game.EXE");
        assert_eq!(ok(r"C:\Games\.\x\\game.exe"), r"C:\Games\x\game.exe");
        assert_eq!(ok(r"\\server\share\game.exe"), r"\\server\share\game.exe");
        assert_eq!(ok(r"\\?\C:\Games\..\game.exe"), r"\\?\C:\Games\..\game.exe");
        let err = |input: &str| normalize_executable_path(input).unwrap_err();
        assert_eq!(err("   "), PathError::Required);
        assert_eq!(err("game.exe"), PathError::NotFullyQualified);
        assert_eq!(err("C:game.exe"), PathError::NotFullyQualified);
        assert_eq!(err(r"\Games\game.exe"), PathError::NotFullyQualified);
        assert_eq!(err(r"C:\Games\game.bat"), PathError::NotExecutable);
        assert_eq!(err(r"C:\Games\game.exe\"), PathError::NotExecutable);
        assert_eq!(err("C:\\a\0b.exe"), PathError::InvalidCharacter);
        let long = format!(r"C:\{}.exe", "a".repeat(1020));
        assert_eq!(err(&long), PathError::TooLong);
        let limit = format!(r"C:\{}.exe", "a".repeat(1017));
        assert_eq!(char_len(&ok(&limit)), 1024);
    }

    #[test]
    fn comparison_is_lowercase_equality() {
        assert!(same_executable(
            r"C:\Hry\Kůň\hra.exe",
            r"C:\HRY\KŮŇ\HRA.EXE"
        ));
        assert!(!same_executable(r"C:\a.exe", r"C:\b.exe"));
        assert_eq!(file_name(r"C:\Games\rally.exe"), "rally.exe");
        assert_eq!(file_name(""), "");
    }
}
