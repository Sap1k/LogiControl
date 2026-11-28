// SPDX-License-Identifier: GPL-3.0-or-later

//! The hardware guard.
//!
//! Every entry point of the real implementation that would enumerate, open or
//! subscribe to a device calls [`check_hardware_access`] first and returns
//! [`HidError::Forbidden`] without touching any device API when the guard is
//! set. Every cargo command in this workspace runs with
//! `LOGICONTROL_FORBID_HID=1`.

use crate::api::HidError;
use std::ffi::OsStr;

/// Name of the environment variable that forbids real HID access.
pub const FORBID_HID_ENV: &str = "LOGICONTROL_FORBID_HID";

/// Decides whether a value of [`FORBID_HID_ENV`] forbids hardware access.
///
/// `None` (unset), an empty value and `0` allow access. Every other value,
/// including `1`, forbids it. Erring towards "forbidden" is deliberate: a typo
/// such as `true` or `yes` must never re-enable hardware access.
pub fn is_forbidding_value(value: Option<&OsStr>) -> bool {
    match value {
        None => false,
        Some(value) => {
            let text = value.to_string_lossy();
            let text = text.trim();
            !(text.is_empty() || text == "0")
        }
    }
}

/// Returns `true` when this process must not touch real HID devices.
pub fn hardware_access_forbidden() -> bool {
    is_forbidding_value(std::env::var_os(FORBID_HID_ENV).as_deref())
}

/// Returns [`HidError::Forbidden`] when [`hardware_access_forbidden`] is `true`.
pub fn check_hardware_access() -> Result<(), HidError> {
    if hardware_access_forbidden() {
        Err(HidError::Forbidden)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn one_and_other_values_forbid_access() {
        for value in ["1", " 1 ", "true", "yes", "2"] {
            assert!(
                is_forbidding_value(Some(OsString::from(value).as_os_str())),
                "{value:?} must forbid access"
            );
        }
    }

    #[test]
    fn unset_empty_and_zero_allow_access() {
        assert!(!is_forbidding_value(None));
        for value in ["", "  ", "0", " 0"] {
            assert!(
                !is_forbidding_value(Some(OsString::from(value).as_os_str())),
                "{value:?} must allow access"
            );
        }
    }

    #[test]
    fn check_agrees_with_the_process_environment() {
        // Reads the real environment without modifying it (the DoD runs with
        // LOGICONTROL_FORBID_HID=1, but the assertion holds either way).
        let forbidden = is_forbidding_value(std::env::var_os(FORBID_HID_ENV).as_deref());
        assert_eq!(hardware_access_forbidden(), forbidden);
        assert_eq!(
            check_hardware_access(),
            if forbidden {
                Err(HidError::Forbidden)
            } else {
                Ok(())
            }
        );
    }
}
