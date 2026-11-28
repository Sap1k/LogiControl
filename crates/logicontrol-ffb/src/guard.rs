// SPDX-License-Identifier: GPL-3.0-or-later

//! The panic and unwind policy.
//!
//! Unwinding out of an `extern "system"` function aborts the host process, and
//! the host process is somebody's game. Every exported function, every COM
//! method body and every `Drop` that runs from `Release` therefore runs
//! through one of these helpers, which catch a Rust panic and turn it into
//! [`E_UNEXPECTED`] (or a neutral value).
//!
//! The panic payload is deliberately leaked instead of dropped: dropping an
//! arbitrary `Box<dyn Any>` could itself panic, and that second panic would
//! escape. A panic is a bug, so the leak is bounded by the number of bugs hit.
//!
//! These helpers do not (and cannot) catch structured exceptions such as an
//! access violation caused by a pointer the caller lied about.

use crate::hresult::{E_UNEXPECTED, HRESULT, into_result};
use std::panic::{AssertUnwindSafe, catch_unwind};

/// Runs `body`, converting a panic into `E_UNEXPECTED`. Used by the exports.
pub fn hresult<F: FnOnce() -> HRESULT>(body: F) -> HRESULT {
    value(E_UNEXPECTED, body)
}

/// Runs a COM method body, converting a panic into `E_UNEXPECTED`, and turns
/// the HRESULT into the `windows::core::Result<()>` that the `#[implement]`
/// `_Impl` traits return (see [`into_result`] for the cost). Every `_Impl`
/// method of the crate goes through this helper.
pub fn result<F: FnOnce() -> HRESULT>(body: F) -> windows::core::Result<()> {
    into_result(hresult(body))
}

/// Runs `body`, returning `on_panic` if it panics.
pub fn value<T, F: FnOnce() -> T>(on_panic: T, body: F) -> T {
    // AssertUnwindSafe: after a panic the provider only touches state behind
    // poison-tolerant mutexes and atomics, both of which stay memory-safe.
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(result) => result,
        Err(payload) => {
            std::mem::forget(payload);
            on_panic
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hresult::S_OK;

    #[test]
    fn converts_panics_and_passes_results_through() {
        assert_eq!(hresult(|| S_OK), S_OK);
        assert_eq!(hresult(|| panic!("boom")), E_UNEXPECTED);
        assert_eq!(value(7u32, || -> u32 { panic!("boom") }), 7);
        assert_eq!(value(7u32, || 3), 3);
        assert_eq!(result(|| S_OK), Ok(()));
        assert_eq!(
            result(|| panic!("boom")).map_err(|e| e.code()),
            Err(E_UNEXPECTED)
        );
    }
}
