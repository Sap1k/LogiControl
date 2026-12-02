// SPDX-License-Identifier: GPL-3.0-or-later

//! Every HRESULT the provider returns, as one Rust type, and the mapping from
//! IPC v2 [`ResultCode`] to DirectInput results.
//!
//! Values are written out here (instead of re-exported from the `windows`
//! crate, which types the DirectInput ones inconsistently as `i32` or
//! `HRESULT`) and pinned against both the `windows` crate and the MSVC values
//! in `fixtures/legacy/di_layout.*.json` by tests.

use logicontrol_protocol::ipc::ResultCode;
pub use windows::core::HRESULT;

/// Builds an [`HRESULT`] from its documented unsigned hexadecimal form.
const fn hr(value: u32) -> HRESULT {
    HRESULT(value as i32)
}

pub const S_OK: HRESULT = hr(0x0000_0000);
pub const S_FALSE: HRESULT = hr(0x0000_0001);
pub const E_FAIL: HRESULT = hr(0x8000_4005);
pub const E_INVALIDARG: HRESULT = hr(0x8007_0057);
pub const E_POINTER: HRESULT = hr(0x8000_4003);
pub const E_NOINTERFACE: HRESULT = hr(0x8000_4002);
pub const E_OUTOFMEMORY: HRESULT = hr(0x8007_000E);
/// Returned when a panic was caught inside the provider.
pub const E_UNEXPECTED: HRESULT = hr(0x8000_FFFF);
pub const CLASS_E_NOAGGREGATION: HRESULT = hr(0x8004_0110);
pub const CLASS_E_CLASSNOTAVAILABLE: HRESULT = hr(0x8004_0111);

/// Numerically identical to [`E_INVALIDARG`].
pub const DIERR_INVALIDPARAM: HRESULT = hr(0x8007_0057);
pub const DIERR_UNSUPPORTED: HRESULT = hr(0x8000_4001);
pub const DIERR_DEVICEFULL: HRESULT = hr(0x8004_0201);
pub const DIERR_OTHERAPPHASPRIO: HRESULT = hr(0x8007_0005);
pub const DIERR_INPUTLOST: HRESULT = hr(0x8007_001E);
pub const DIERR_NOTDOWNLOADED: HRESULT = hr(0x8004_0203);
pub const DIERR_NOTINITIALIZED: HRESULT = hr(0x8007_0015);

/// Every constant above with its C name, for the fixture tests.
pub const ALL: &[(&str, HRESULT)] = &[
    ("S_OK", S_OK),
    ("S_FALSE", S_FALSE),
    ("E_FAIL", E_FAIL),
    ("E_INVALIDARG", E_INVALIDARG),
    ("E_POINTER", E_POINTER),
    ("E_NOINTERFACE", E_NOINTERFACE),
    ("E_OUTOFMEMORY", E_OUTOFMEMORY),
    ("E_UNEXPECTED", E_UNEXPECTED),
    ("CLASS_E_NOAGGREGATION", CLASS_E_NOAGGREGATION),
    ("CLASS_E_CLASSNOTAVAILABLE", CLASS_E_CLASSNOTAVAILABLE),
    ("DIERR_INVALIDPARAM", DIERR_INVALIDPARAM),
    ("DIERR_UNSUPPORTED", DIERR_UNSUPPORTED),
    ("DIERR_DEVICEFULL", DIERR_DEVICEFULL),
    ("DIERR_OTHERAPPHASPRIO", DIERR_OTHERAPPHASPRIO),
    ("DIERR_INPUTLOST", DIERR_INPUTLOST),
    ("DIERR_NOTDOWNLOADED", DIERR_NOTDOWNLOADED),
    ("DIERR_NOTINITIALIZED", DIERR_NOTINITIALIZED),
];

/// Maps a broker result to the DirectInput result the game sees.
///
/// The codes that existed in IPC v1 keep the legacy provider's `MapResult`
/// mapping (pinned by `fixtures/legacy/provider_mapping.json`). v1's
/// `InputLost` (5) is v2's `SessionLost`. Codes new in v2 that mean "the
/// broker cannot serve this session right now" (`VersionMismatch`, `Timeout`,
/// `EmergencyStopLatched`, `WrongRole`) map to `DIERR_INPUTLOST`, like
/// `DeviceNotReady`. The control-plane-only codes `Conflict` and
/// `StorageError` fall into the legacy default branch, `E_FAIL`.
pub const fn map_result(code: ResultCode) -> HRESULT {
    match code {
        ResultCode::Ok => S_OK,
        ResultCode::InvalidArgument => DIERR_INVALIDPARAM,
        ResultCode::Unsupported => DIERR_UNSUPPORTED,
        ResultCode::DeviceFull => DIERR_DEVICEFULL,
        ResultCode::OtherApplicationHasPriority => DIERR_OTHERAPPHASPRIO,
        ResultCode::SessionLost => DIERR_INPUTLOST,
        ResultCode::NotFound => DIERR_NOTDOWNLOADED,
        ResultCode::DeviceNotReady => DIERR_INPUTLOST,
        ResultCode::ProtocolError | ResultCode::InternalError => E_FAIL,
        ResultCode::VersionMismatch
        | ResultCode::Timeout
        | ResultCode::EmergencyStopLatched
        | ResultCode::WrongRole => DIERR_INPUTLOST,
        ResultCode::Conflict | ResultCode::StorageError => E_FAIL,
    }
}

/// Maps the error half of a backend `Result`.
///
/// A backend that reports `Err(ResultCode::Ok)` has broken its contract; that
/// is treated as an internal failure (`E_FAIL`) rather than success, so that,
/// for example, a download is never reported as successful without a handle.
pub const fn map_error(code: ResultCode) -> HRESULT {
    match code {
        ResultCode::Ok => E_FAIL,
        other => map_result(other),
    }
}

/// What an `IDirectInputEffectDriver` method computes: `Ok` is `S_OK`, `Err`
/// a failure HRESULT (never a success code).
///
/// `S_OK` is the only success code an effect-driver method returns, as in
/// the legacy driver, so `Ok` needs no payload. The non-`S_OK` success code
/// this DLL returns (`S_FALSE` from `DllCanUnloadNow`) belongs to an export
/// that returns a bare [`HRESULT`].
pub type DiResult<T = ()> = Result<T, HRESULT>;

/// Collapses a [`DiResult`] into the HRESULT the method returns.
pub const fn from_result(result: DiResult) -> HRESULT {
    match result {
        Ok(()) => S_OK,
        Err(hr) => hr,
    }
}

/// Converts an HRESULT into the `Result<()>` returned by `#[implement]`
/// methods; the generated shim turns it back into the same HRESULT.
///
/// Failures use `Error::from_hresult`, which in `windows-result` 0.4 only
/// stores the code with an empty error-info slot: no allocation, no
/// `GetErrorInfo`, and on the way back out the shim's `SetErrorInfo` is
/// skipped because the slot is empty. (`From<HRESULT> for Error` and
/// `HRESULT::ok()` would call `GetErrorInfo` from oleaut32 instead.)
///
/// Success codes other than `S_OK` cannot pass through `Result<()>` and come
/// out as `S_OK`. None are produced: like the legacy driver, every method
/// returns `S_OK` or a failure (see [`DiResult`]).
pub fn into_result(hr: HRESULT) -> windows::core::Result<()> {
    if hr.is_ok() {
        Ok(())
    } else {
        Err(windows::core::Error::from_hresult(hr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn into_result_round_trips_failures_without_error_info() {
        assert_eq!(into_result(S_OK), Ok(()));
        for &(name, hr) in ALL {
            if hr.is_err() {
                let error = into_result(hr).expect_err(name);
                assert_eq!(error.code(), hr, "{name}");
                assert!(error.as_ptr().is_null(), "{name}: no IErrorInfo");
                assert_eq!(HRESULT::from(error), hr, "{name}");
            }
        }
    }

    #[test]
    fn hresult_constants_match_the_windows_crate() {
        use windows::Win32::Devices::HumanInterfaceDevice as di;
        use windows::Win32::Foundation as f;
        assert_eq!(S_OK, f::S_OK);
        assert_eq!(S_FALSE, f::S_FALSE);
        assert_eq!(E_FAIL, f::E_FAIL);
        assert_eq!(E_INVALIDARG, f::E_INVALIDARG);
        assert_eq!(E_POINTER, f::E_POINTER);
        assert_eq!(E_NOINTERFACE, f::E_NOINTERFACE);
        assert_eq!(E_OUTOFMEMORY, f::E_OUTOFMEMORY);
        assert_eq!(E_UNEXPECTED, f::E_UNEXPECTED);
        assert_eq!(CLASS_E_NOAGGREGATION, f::CLASS_E_NOAGGREGATION);
        assert_eq!(CLASS_E_CLASSNOTAVAILABLE, f::CLASS_E_CLASSNOTAVAILABLE);
        assert_eq!(DIERR_INVALIDPARAM.0, di::DIERR_INVALIDPARAM);
        assert_eq!(DIERR_UNSUPPORTED.0, di::DIERR_UNSUPPORTED);
        assert_eq!(DIERR_DEVICEFULL.0, di::DIERR_DEVICEFULL);
        assert_eq!(DIERR_OTHERAPPHASPRIO.0, di::DIERR_OTHERAPPHASPRIO);
        assert_eq!(DIERR_INPUTLOST, di::DIERR_INPUTLOST);
        assert_eq!(DIERR_NOTDOWNLOADED.0, di::DIERR_NOTDOWNLOADED);
        assert_eq!(DIERR_NOTINITIALIZED, di::DIERR_NOTINITIALIZED);
        assert_eq!(DIERR_INVALIDPARAM, E_INVALIDARG);
    }

    #[test]
    fn new_v2_codes_map_to_input_lost_and_control_codes_to_e_fail() {
        for code in [
            ResultCode::SessionLost,
            ResultCode::DeviceNotReady,
            ResultCode::Timeout,
            ResultCode::VersionMismatch,
            ResultCode::EmergencyStopLatched,
            ResultCode::WrongRole,
        ] {
            assert_eq!(map_result(code), DIERR_INPUTLOST, "{code:?}");
        }
        assert_eq!(map_result(ResultCode::Conflict), E_FAIL);
        assert_eq!(map_result(ResultCode::StorageError), E_FAIL);
        assert_eq!(map_error(ResultCode::Ok), E_FAIL);
        assert_eq!(from_result(Ok(())), S_OK);
        assert_eq!(
            from_result(Err(map_error(ResultCode::NotFound))),
            DIERR_NOTDOWNLOADED
        );
    }
}
