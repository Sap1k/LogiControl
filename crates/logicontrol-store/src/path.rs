// SPDX-License-Identifier: GPL-3.0-or-later

//! Executable paths. The rules are shared with the control panel and live in
//! [`logicontrol_protocol::profile_rules`]; this module re-exports them.

use std::path::Path;

pub use logicontrol_protocol::profile_rules::{
    MAX_EXECUTABLE_PATH_CHARS, PathError, executable_key, normalize_executable_path,
    same_executable,
};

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
    fn file_name_is_the_last_component() {
        assert_eq!(file_name(r"C:\Games\rally.exe"), "rally.exe");
        assert_eq!(file_name(""), "");
    }
}
