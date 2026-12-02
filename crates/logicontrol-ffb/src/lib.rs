// SPDX-License-Identifier: GPL-3.0-or-later

//! LogiControl DirectInput force-feedback provider: the in-process COM server
//! DirectInput loads into a game (32- and 64-bit) as the wheel's effect driver.
//!
//! The DLL contains only COM/DirectInput ABI translation, validation and deep
//! copying; the broker owns effect state and HID output. Broker access goes
//! through [`backend::ProviderBackend`]; its IPC v2 implementation is
//! [`pipe::PipeBackend`], returned by [`backend::default_backend_factory`].
//!
//! Load-time behaviour: there is no `DllMain` logic and no static
//! initialisation. Nothing runs until DirectInput calls one of the two
//! exports, [`DllGetClassObject`] and [`DllCanUnloadNow`], which
//! `logicontrol_ffb.def` exports under their undecorated names on both x86 and
//! x64.
//!
//! Modules:
//! - [`com`]: class factory and effect-driver objects (`#[implement]`),
//!   object and lock counters.
//! - [`driver`]: `IDirectInputEffectDriver` semantics.
//! - [`marshal`]: `DIEFFECT` → `EffectDefinition` (the trust boundary).
//! - [`backend`]: the broker seam and the "not connected" fallback backend.
//! - [`pipe`]: the IPC v2 provider-pipe backend and its heartbeat thread.
//! - [`di`]: DirectInput structs and constants with layout assertions.
//! - [`hresult`]: every HRESULT returned, and `ResultCode` mapping.
//! - [`guard`]: the panic policy (no unwinding across the ABI).

pub mod backend;
pub mod com;
pub mod di;
pub mod driver;
pub mod guard;
pub mod hresult;
pub mod marshal;
pub mod pipe;

use core::ffi::c_void;
use hresult::HRESULT;
use windows::core::GUID;

/// COM entry point: returns the class factory for
/// [`com::CLSID_LOGICONTROL_FFB`], backed by
/// [`backend::default_backend_factory`].
///
/// # Safety
///
/// Called by COM/DirectInput: `clsid` and `iid` must be null or point to
/// readable GUIDs and `object` must be null or writable for one pointer.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    iid: *const GUID,
    object: *mut *mut c_void,
) -> HRESULT {
    // The one panic guard of this path: `get_class_object` has none of its own.
    guard::hresult(|| {
        // SAFETY: forwarded caller contract.
        unsafe { com::get_class_object(clsid, iid, object, backend::default_backend_factory) }
    })
}

/// COM entry point: `S_OK` when no class factory or effect-driver object is
/// alive and no server lock is held, otherwise `S_FALSE`.
///
/// # Safety
///
/// No preconditions; `unsafe` only because it is a foreign entry point.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllCanUnloadNow() -> HRESULT {
    guard::hresult(com::can_unload_now)
}
