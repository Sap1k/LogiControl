// SPDX-License-Identifier: GPL-3.0-or-later

//! The text and executable-path rules of a game profile.
//!
//! The broker's profile store enforces them; the control panel applies the
//! same functions while the user types, so the two cannot disagree.
//!
//! Lengths are counted in characters (Unicode scalar values).
//!
//! Executable paths: the trimmed input must be an absolute Windows path
//! ([`Path::is_absolute`]: `X:\...`, `\\server\share\...`, `\\?\...`) with an
//! `.exe` extension (ASCII case-insensitive). It is normalised with
//! [`std::path::absolute`] (separators unified, `.`/`..` resolved, trailing
//! dots and spaces dropped; verbatim `\\?\` paths are kept as given) and may be
//! at most [`MAX_EXECUTABLE_PATH_CHARS`] characters long. Two normalised paths
//! name the same executable when their [`str::to_lowercase`] forms are equal.
//! Normalising reads no file and, because relative paths are refused first,
//! does not depend on the current directory.

use crate::ipc::ErrorKind;
use std::path::Path;

/// Longest profile name or wheel display name, in characters.
pub const MAX_NAME_CHARS: usize = 128;
/// Longest product name or publisher, in characters.
pub const MAX_PRODUCT_CHARS: usize = 256;
/// Longest normalised executable path, in characters.
pub const MAX_EXECUTABLE_PATH_CHARS: usize = 1024;

/// Number of characters (Unicode scalar values) in `value`.
pub fn char_len(value: &str) -> usize {
    value.chars().count()
}

/// Why a profile name or wheel display name is refused.
#[derive(Copy, Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum NameError {
    /// Empty after trimming.
    #[error("A name is required.")]
    Required,
    /// More than [`MAX_NAME_CHARS`] characters after trimming.
    #[error("Text cannot exceed 128 characters.")]
    TooLong,
}

impl NameError {
    /// The error kind reported to control clients.
    pub const fn error_kind(self) -> ErrorKind {
        match self {
            NameError::Required => ErrorKind::NameRequired,
            NameError::TooLong => ErrorKind::TextTooLong,
        }
    }
}

/// Trims `input` and checks it as a profile name or wheel display name:
/// not empty and at most [`MAX_NAME_CHARS`] characters.
pub fn normalize_name(input: &str) -> Result<&str, NameError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        Err(NameError::Required)
    } else if char_len(trimmed) > MAX_NAME_CHARS {
        Err(NameError::TooLong)
    } else {
        Ok(trimmed)
    }
}

/// Why an executable path is refused.
#[derive(Copy, Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PathError {
    /// Empty after trimming.
    #[error("An executable path is required.")]
    Required,
    /// Contains a null character.
    #[error("The executable path contains a null character.")]
    InvalidCharacter,
    /// Not an absolute path.
    #[error("The executable path must be fully qualified.")]
    NotFullyQualified,
    /// Does not name a file with an `.exe` extension.
    #[error("A profile executable must have an .exe extension.")]
    NotExecutable,
    /// More than [`MAX_EXECUTABLE_PATH_CHARS`] characters once normalised.
    #[error("The executable path cannot exceed 1024 characters.")]
    TooLong,
    /// Could not be made absolute, or is not valid Unicode once it is.
    #[error("The executable path could not be resolved.")]
    Unresolvable,
}

impl PathError {
    /// The error kind reported to control clients.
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

    /// The message reported to control clients (the `Display` text).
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

/// Validates and normalises an executable path (see the module rules).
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_trimmed_and_counted_in_characters() {
        assert_eq!(normalize_name("  Rally  "), Ok("Rally"));
        assert_eq!(normalize_name(" \t "), Err(NameError::Required));
        // 128 characters that are 256 UTF-16 units: counted as characters.
        let wide = "🚗".repeat(MAX_NAME_CHARS);
        assert_eq!(normalize_name(&wide), Ok(wide.as_str()));
        let too_long = "a".repeat(MAX_NAME_CHARS + 1);
        assert_eq!(normalize_name(&too_long), Err(NameError::TooLong));
        assert_eq!(NameError::Required.error_kind(), ErrorKind::NameRequired);
        assert_eq!(NameError::TooLong.error_kind(), ErrorKind::TextTooLong);
    }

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
    fn path_errors_keep_their_kind_and_text() {
        for error in [
            PathError::Required,
            PathError::InvalidCharacter,
            PathError::NotFullyQualified,
            PathError::NotExecutable,
            PathError::TooLong,
            PathError::Unresolvable,
        ] {
            assert_eq!(error.to_string(), error.message());
        }
        assert_eq!(PathError::Required.error_kind(), ErrorKind::PathRequired);
        assert_eq!(PathError::TooLong.error_kind(), ErrorKind::PathTooLong);
        assert_eq!(
            PathError::NotFullyQualified.error_kind(),
            ErrorKind::PathNotExecutable
        );
    }

    #[test]
    fn comparison_is_lowercase_equality() {
        assert!(same_executable(
            r"C:\Hry\Kůň\hra.exe",
            r"C:\HRY\KŮŇ\HRA.EXE"
        ));
        assert!(!same_executable(r"C:\a.exe", r"C:\b.exe"));
    }
}
