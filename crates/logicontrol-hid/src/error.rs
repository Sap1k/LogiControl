// SPDX-License-Identifier: GPL-3.0-or-later

//! Mapping of Win32 error codes to [`HidError`].
//!
//! | Win32 code | Name | [`HidError`] |
//! |---|---|---|
//! | 2 | `ERROR_FILE_NOT_FOUND` | `NotConnected` (interface path vanished before open) |
//! | 3 | `ERROR_PATH_NOT_FOUND` | `NotConnected` |
//! | 6 | `ERROR_INVALID_HANDLE` | `NotConnected` (legacy expected-detach code) |
//! | 31 | `ERROR_GEN_FAILURE` | `NotConnected` (legacy expected-detach code) |
//! | 55 | `ERROR_DEV_NOT_EXIST` | `NotConnected` |
//! | 433 | `ERROR_NO_SUCH_DEVICE` | `NotConnected` |
//! | 995 | `ERROR_OPERATION_ABORTED` | `NotConnected` (legacy expected-detach code) unless this crate cancelled the I/O itself: then `Cancelled` or `Timeout` |
//! | 1167 | `ERROR_DEVICE_NOT_CONNECTED` | `NotConnected` (legacy expected-detach code) |
//! | 5 | `ERROR_ACCESS_DENIED` | `AccessDenied` |
//! | 32 | `ERROR_SHARING_VIOLATION` | `AccessDenied` (another process holds the device exclusively) |
//! | 121 | `ERROR_SEM_TIMEOUT` | `Timeout` |
//! | 1460 | `ERROR_TIMEOUT` | `Timeout` |
//! | 1223 | `ERROR_CANCELLED` | `Cancelled` |
//! | anything else | | `Io(code)` |
//!
//! The legacy broker treats 6, 31, 995 and 1167 as "the device detached" while
//! a mode switch is in flight (`BrokerDeviceManager.IsExpectedDetachError`), so
//! all four map to [`HidError::NotConnected`].

use crate::api::HidError;

/// `ERROR_FILE_NOT_FOUND`.
pub const ERROR_FILE_NOT_FOUND: u32 = 2;
/// `ERROR_PATH_NOT_FOUND`.
pub const ERROR_PATH_NOT_FOUND: u32 = 3;
/// `ERROR_ACCESS_DENIED`.
pub const ERROR_ACCESS_DENIED: u32 = 5;
/// `ERROR_INVALID_HANDLE`.
pub const ERROR_INVALID_HANDLE: u32 = 6;
/// `ERROR_GEN_FAILURE`.
pub const ERROR_GEN_FAILURE: u32 = 31;
/// `ERROR_SHARING_VIOLATION`.
pub const ERROR_SHARING_VIOLATION: u32 = 32;
/// `ERROR_DEV_NOT_EXIST`.
pub const ERROR_DEV_NOT_EXIST: u32 = 55;
/// `ERROR_SEM_TIMEOUT`.
pub const ERROR_SEM_TIMEOUT: u32 = 121;
/// `ERROR_NO_SUCH_DEVICE`.
pub const ERROR_NO_SUCH_DEVICE: u32 = 433;
/// `ERROR_OPERATION_ABORTED`.
pub const ERROR_OPERATION_ABORTED: u32 = 995;
/// `ERROR_DEVICE_NOT_CONNECTED`.
pub const ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;
/// `ERROR_CANCELLED`.
pub const ERROR_CANCELLED: u32 = 1223;
/// `ERROR_TIMEOUT`.
pub const ERROR_TIMEOUT: u32 = 1460;

/// Maps a Win32 error code to a [`HidError`] (see the module table).
///
/// [`ERROR_OPERATION_ABORTED`] maps to [`HidError::NotConnected`] here; callers
/// that cancelled the I/O themselves must use [`map_aborted_io`] instead.
pub fn hid_error_from_win32(code: u32) -> HidError {
    match code {
        ERROR_FILE_NOT_FOUND
        | ERROR_PATH_NOT_FOUND
        | ERROR_INVALID_HANDLE
        | ERROR_GEN_FAILURE
        | ERROR_DEV_NOT_EXIST
        | ERROR_NO_SUCH_DEVICE
        | ERROR_OPERATION_ABORTED
        | ERROR_DEVICE_NOT_CONNECTED => HidError::NotConnected,
        ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION => HidError::AccessDenied,
        ERROR_SEM_TIMEOUT | ERROR_TIMEOUT => HidError::Timeout,
        ERROR_CANCELLED => HidError::Cancelled,
        other => HidError::Io(other),
    }
}

/// Why an overlapped operation that ended with [`ERROR_OPERATION_ABORTED`] was aborted.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum AbortCause {
    /// Nobody in this process cancelled it: the device went away.
    External,
    /// The operation's own timeout cancelled it.
    TimedOut,
    /// A canceller handle cancelled it.
    Cancelled,
}

/// Maps the completion code of an overlapped operation, taking into account
/// whether this process cancelled it.
pub fn map_aborted_io(code: u32, cause: AbortCause) -> HidError {
    if code == ERROR_OPERATION_ABORTED {
        match cause {
            AbortCause::External => HidError::NotConnected,
            AbortCause::TimedOut => HidError::Timeout,
            AbortCause::Cancelled => HidError::Cancelled,
        }
    } else {
        hid_error_from_win32(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_detach_codes_are_not_connected() {
        for code in [6, 31, 995, 1167] {
            assert_eq!(hid_error_from_win32(code), HidError::NotConnected, "{code}");
        }
        for code in [2, 3, 55, 433] {
            assert_eq!(hid_error_from_win32(code), HidError::NotConnected, "{code}");
        }
    }

    #[test]
    fn access_timeout_cancel_and_other_codes() {
        assert_eq!(hid_error_from_win32(5), HidError::AccessDenied);
        assert_eq!(hid_error_from_win32(32), HidError::AccessDenied);
        assert_eq!(hid_error_from_win32(121), HidError::Timeout);
        assert_eq!(hid_error_from_win32(1460), HidError::Timeout);
        assert_eq!(hid_error_from_win32(1223), HidError::Cancelled);
        assert_eq!(hid_error_from_win32(87), HidError::Io(87));
        assert_eq!(hid_error_from_win32(0xE000_020B), HidError::Io(0xE000_020B));
    }

    #[test]
    fn aborted_io_depends_on_who_aborted_it() {
        assert_eq!(
            map_aborted_io(995, AbortCause::External),
            HidError::NotConnected
        );
        assert_eq!(map_aborted_io(995, AbortCause::TimedOut), HidError::Timeout);
        assert_eq!(
            map_aborted_io(995, AbortCause::Cancelled),
            HidError::Cancelled
        );
        assert_eq!(
            map_aborted_io(1167, AbortCause::Cancelled),
            HidError::NotConnected
        );
        assert_eq!(map_aborted_io(87, AbortCause::TimedOut), HidError::Io(87));
    }
}
