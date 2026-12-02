// SPDX-License-Identifier: GPL-3.0-or-later

//! The in-process COM server: class factory, effect-driver object, and the
//! global object/lock counters behind `DllCanUnloadNow`. They replace the
//! legacy C++ provider's `ClassFactory`, `EffectDriver`, `DllGetClassObject`
//! and `DllCanUnloadNow`; deliberate differences are marked where they occur.
//!
//! Both COM objects are written with the `windows` crate's `#[implement]`
//! macro. The macro generates the vtables, `QueryInterface`, reference
//! counting and the heap allocation; the types here are thin adapters that
//! run each method body under [`guard::result`], delegate to [`DriverCore`],
//! and convert its [`DiResult`](crate::hresult::DiResult) once, with
//! [`from_result`].
//!
//! # Panic containment
//!
//! Unwinding out of an `extern "system"` frame aborts the host game. Every
//! `_Impl` method body below runs inside [`guard::result`], the exports run
//! inside [`guard::hresult`], and both `Drop` implementations catch panics
//! themselves. The macro-generated `QueryInterface`/`AddRef`/`Release` shims
//! contain no code of this crate apart from the `Drop` that the final
//! `Release` runs (guarded); see the note on [`Driver`] for the two places in
//! `windows-core` itself that can still abort.
//!
//! # What `QueryInterface` answers
//!
//! Both objects answer `IUnknown`, their own interface, `IInspectable`,
//! `IAgileObject`, `IMarshal` (a wrapper around the free-threaded marshaler)
//! and `IWeakReferenceSource`. The legacy provider answered only `IUnknown`
//! and its one interface. The objects are registered `ThreadingModel=Both`
//! and are internally synchronised, so being agile is accurate. Any other IID
//! is `E_NOINTERFACE` with a null out-pointer.

use crate::backend::BackendFactory;
use crate::di::{DIDEVICESTATE, DIDRIVERVERSIONS, DIEFFECT, DIEFFESCAPE, DIHIDFFINITINFO};
use crate::driver::DriverCore;
use crate::guard;
use crate::hresult::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_POINTER, HRESULT, S_FALSE, S_OK,
    from_result,
};
use core::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use windows::Win32::Devices::HumanInterfaceDevice::{
    IDirectInputEffectDriver, IDirectInputEffectDriver_Impl,
};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::core::{BOOL, GUID, IUnknown, Interface, Ref, Result, implement};

/// CLSID of the LogiControl effect driver, `{32FC17A4-0050-419A-BB41-59B228B5CFF4}`
/// (the legacy provider's CLSID, kept): the protocol crate's
/// [`PROVIDER_CLSID`](logicontrol_protocol::provider_registry::PROVIDER_CLSID),
/// the one the setup tool registers.
pub const CLSID_LOGICONTROL_FFB: GUID =
    GUID::from_u128(logicontrol_protocol::provider_registry::PROVIDER_CLSID.as_u128());
/// `IID_IUnknown`.
pub const IID_IUNKNOWN: GUID = IUnknown::IID;
/// `IID_IClassFactory`.
pub const IID_ICLASSFACTORY: GUID = IClassFactory::IID;
/// `IID_IDirectInputEffectDriver`.
pub const IID_IDIRECTINPUTEFFECTDRIVER: GUID = IDirectInputEffectDriver::IID;

/// Live COM objects of this DLL: class factories and effect drivers.
///
/// Incremented by the constructors and decremented by the `Drop` of the
/// implementation structs. (Deliberate difference: the legacy provider did
/// not count class factories, so the DLL could be unloaded while a caller
/// still held one.)
static OBJECTS: AtomicU32 = AtomicU32::new(0);
/// `IClassFactory::LockServer` balance, never below zero.
static LOCKS: AtomicU32 = AtomicU32::new(0);

/// `DllCanUnloadNow`: `S_OK` when no COM object of this DLL is alive and no
/// server lock is held, otherwise `S_FALSE`, as in the legacy provider.
pub fn can_unload_now() -> HRESULT {
    if OBJECTS.load(Ordering::SeqCst) == 0 && LOCKS.load(Ordering::SeqCst) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

/// Current `(objects, locks)` counters, for tests and diagnostics. `objects`
/// counts class factories and effect drivers.
pub fn counters() -> (u32, u32) {
    (OBJECTS.load(Ordering::SeqCst), LOCKS.load(Ordering::SeqCst))
}

fn object_created() {
    OBJECTS.fetch_add(1, Ordering::SeqCst);
}

fn object_destroyed() {
    // Saturating: a counter bug must not make the DLL look busy forever, nor
    // wrap to "idle" while objects are alive.
    let _ = OBJECTS.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
}

/// Clears a caller-supplied out pointer if it is non-null (COM requires a
/// null out-pointer on failure).
///
/// # Safety
///
/// `out` must be null or valid for writes of one pointer (no alignment
/// requirement).
unsafe fn clear(out: *mut *mut c_void) {
    if !out.is_null() {
        // SAFETY: non-null and writable by the caller contract.
        unsafe { out.write_unaligned(core::ptr::null_mut()) };
    }
}

// ---------------------------------------------------------------------------
// Effect driver object.

/// The COM object behind an `IDirectInputEffectDriver` pointer.
///
/// Every method locks the [`DriverCore`] (one mutex for binding and
/// backend), runs the legacy semantics and converts the result. Positive
/// success codes cannot be returned through `Result<()>`; none are needed,
/// because the legacy driver returned only `S_OK` or failures, and so does
/// `DriverCore` (`Ok` of a [`DiResult`](crate::hresult::DiResult) is `S_OK`).
///
/// Panics: method bodies run under [`guard::result`]; the generated
/// `IUnknown` shims contain no user code that can panic except the `Drop`
/// run by the final `Release`, which catches panics itself. Two paths inside
/// `windows-core` can still abort the process and are outside this crate's
/// control: the heap allocation when an object is created (Rust aborts on
/// out-of-memory, where the legacy C++ used `new (std::nothrow)`), and the
/// `IMarshal` query, which asserts that `CoCreateFreeThreadedMarshaler`
/// succeeded.
#[implement(IDirectInputEffectDriver)]
struct Driver {
    core: DriverCore,
}

impl Driver {
    /// A counted driver object with no device identity.
    fn new(core: DriverCore) -> Self {
        object_created();
        Self { core }
    }
}

impl Drop for Driver {
    /// Runs on the final `Release`: closes the broker session (legacy
    /// destructor) and drops the backend, with any panic contained here.
    fn drop(&mut self) {
        guard::value((), || self.core.shutdown());
        object_destroyed();
    }
}

impl IDirectInputEffectDriver_Impl for Driver_Impl {
    fn DeviceID(
        &self,
        _direct_input_version: u32,
        external_id: u32,
        begin: u32,
        _internal_id: u32,
        init_info: *mut c_void,
    ) -> Result<()> {
        guard::result(|| {
            // SAFETY: DirectInput passes null or a DIHIDFFINITINFO (dinputd.h).
            from_result(unsafe {
                self.core.device_id(
                    external_id,
                    begin,
                    init_info.cast_const().cast::<DIHIDFFINITINFO>(),
                )
            })
        })
    }

    fn GetVersions(&self, versions: *mut DIDRIVERVERSIONS) -> Result<()> {
        // SAFETY: the caller passes null or a sized DIDRIVERVERSIONS.
        guard::result(|| from_result(unsafe { self.core.get_versions(versions) }))
    }

    fn Escape(&self, _external_id: u32, _effect: u32, _escape: *mut DIEFFESCAPE) -> Result<()> {
        // The escape block is never touched.
        guard::result(|| from_result(self.core.escape()))
    }

    fn SetGain(&self, external_id: u32, gain: u32) -> Result<()> {
        guard::result(|| from_result(self.core.set_gain(external_id, gain)))
    }

    fn SendForceFeedbackCommand(&self, external_id: u32, command: u32) -> Result<()> {
        guard::result(|| from_result(self.core.send_force_feedback_command(external_id, command)))
    }

    fn GetForceFeedbackState(&self, external_id: u32, state: *mut DIDEVICESTATE) -> Result<()> {
        guard::result(|| {
            // SAFETY: the caller passes null or a sized DIDEVICESTATE.
            from_result(unsafe { self.core.get_force_feedback_state(external_id, state) })
        })
    }

    fn DownloadEffect(
        &self,
        external_id: u32,
        effect_id: u32,
        handle: *mut u32,
        effect: *mut DIEFFECT,
        flags: u32,
    ) -> Result<()> {
        guard::result(|| {
            // SAFETY: DirectInput's contract: the effect is an `LPCDIEFFECT`
            // (only read) and the handle is an in/out DWORD.
            from_result(unsafe {
                self.core.download_effect(
                    external_id,
                    effect_id,
                    handle,
                    effect.cast_const(),
                    flags,
                )
            })
        })
    }

    fn DestroyEffect(&self, external_id: u32, handle: u32) -> Result<()> {
        guard::result(|| from_result(self.core.destroy_effect(external_id, handle)))
    }

    fn StartEffect(&self, external_id: u32, handle: u32, mode: u32, iterations: u32) -> Result<()> {
        guard::result(|| {
            from_result(
                self.core
                    .start_effect(external_id, handle, mode, iterations),
            )
        })
    }

    fn StopEffect(&self, external_id: u32, handle: u32) -> Result<()> {
        guard::result(|| from_result(self.core.stop_effect(external_id, handle)))
    }

    fn GetEffectStatus(&self, external_id: u32, handle: u32, status: *mut u32) -> Result<()> {
        guard::result(|| {
            // SAFETY: the caller passes null or a writable DWORD.
            from_result(unsafe { self.core.get_effect_status(external_id, handle, status) })
        })
    }
}

// ---------------------------------------------------------------------------
// Class factory object.

/// The COM object behind an `IClassFactory` pointer. Panics: as for
/// [`Driver`].
#[implement(IClassFactory)]
struct ClassFactory {
    backends: Arc<dyn BackendFactory>,
}

impl ClassFactory {
    /// A counted class factory.
    fn new(backends: Arc<dyn BackendFactory>) -> Self {
        object_created();
        Self { backends }
    }
}

impl Drop for ClassFactory {
    fn drop(&mut self) {
        object_destroyed();
    }
}

impl IClassFactory_Impl for ClassFactory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        object: *mut *mut c_void,
    ) -> Result<()> {
        guard::result(|| {
            // Deliberate difference: COM requires failed calls to null the out
            // pointer; the legacy factory left it untouched on aggregation.
            // SAFETY: null or writable (COM out-parameter contract).
            unsafe { clear(object) };
            if !outer.is_null() {
                return CLASS_E_NOAGGREGATION;
            }
            let driver: IDirectInputEffectDriver =
                Driver::new(DriverCore::new(self.backends.create())).into();
            // As legacy: QueryInterface for the requested interface, then drop
            // the creation reference (destroying the object if QI failed).
            // SAFETY: `iid` and `object` are forwarded under the caller's COM
            // contract; the generated QueryInterface rejects null pointers.
            unsafe { driver.query(iid, object) }
        })
    }

    fn LockServer(&self, lock: BOOL) -> Result<()> {
        guard::result(|| {
            if lock.as_bool() {
                LOCKS.fetch_add(1, Ordering::SeqCst);
            } else {
                // Deliberate difference: an unbalanced unlock is ignored
                // instead of driving the legacy counter negative (which made
                // DllCanUnloadNow report "busy" forever).
                let _ = LOCKS.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
            }
            S_OK
        })
    }
}

/// `DllGetClassObject` with an explicit backend factory. The exported entry
/// point calls this with [`crate::backend::default_backend_factory`]; tests
/// call it with a fake.
///
/// Returns `CLASS_E_CLASSNOTAVAILABLE` for any CLSID other than
/// [`CLSID_LOGICONTROL_FFB`]; otherwise a new class factory queried for `iid`.
///
/// Not panic-guarded itself: the export runs it inside [`guard::hresult`].
///
/// # Safety
///
/// `clsid` and `iid` must be null or readable `GUID`s; `object` must be null or
/// writable for one pointer.
pub unsafe fn get_class_object(
    clsid: *const GUID,
    iid: *const GUID,
    object: *mut *mut c_void,
    backends: impl FnOnce() -> Arc<dyn BackendFactory>,
) -> HRESULT {
    // Deliberate difference: the legacy code left `*object` untouched on
    // failure and dereferenced a null CLSID.
    // SAFETY: null or writable (caller contract).
    unsafe { clear(object) };
    if clsid.is_null() {
        return E_POINTER;
    }
    // SAFETY: non-null and readable (caller contract); unaligned read.
    if unsafe { clsid.read_unaligned() } != CLSID_LOGICONTROL_FFB {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory: IClassFactory = ClassFactory::new(backends()).into();
    // SAFETY: `iid` and `object` are forwarded under the caller contract;
    // the generated QueryInterface rejects null pointers.
    unsafe { factory.query(iid, object) }
}

// ---------------------------------------------------------------------------
// Compile-time checks.

// Eleven methods after the three IUnknown slots, as in dinputd.h; two after
// IUnknown for IClassFactory, as in unknwn.h.
const _: () = assert!(
    size_of::<windows::Win32::Devices::HumanInterfaceDevice::IDirectInputEffectDriver_Vtbl>()
        == 14 * size_of::<usize>()
);
const _: () =
    assert!(size_of::<windows::Win32::System::Com::IClassFactory_Vtbl>() == 5 * size_of::<usize>());
// A panic is reported as E_UNEXPECTED, which must stay distinct from success.
const _: () = assert!(crate::hresult::E_UNEXPECTED.0 < 0);
