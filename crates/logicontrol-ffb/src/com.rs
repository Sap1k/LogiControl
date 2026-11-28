// SPDX-License-Identifier: GPL-3.0-or-later

//! The in-process COM server: class factory, effect-driver object, global
//! object/lock counters (port of `ClassFactory`, `EffectDriver` refcounting,
//! `DllGetClassObject` and `DllCanUnloadNow` in `LogiControlFfb.cpp`).
//!
//! # Why hand-written vtables instead of `#[implement]`
//!
//! The vtables below are the `windows` crate's own `IClassFactory_Vtbl` and
//! `IDirectInputEffectDriver_Vtbl` structs (so their layout and function
//! signatures are exactly the crate's, generated from the Windows metadata),
//! filled with functions written here. `windows`' `#[implement]` macro was not
//! used because, inside a game process, it would:
//!
//! - answer `QueryInterface` for `IInspectable`, `IAgileObject` and `IMarshal`
//!   (the latter calling `CoCreateFreeThreadedMarshaler`) and for weak
//!   reference tear-offs, where the legacy provider answered only `IUnknown`
//!   and its one interface;
//! - answer a private `DYNAMIC_CAST_IID` by writing a two-pointer value into
//!   the caller's one-pointer out parameter;
//! - run the generated `QueryInterface`/`AddRef`/`Release` shims, and the
//!   `Drop` that `Release` triggers, outside any panic guard;
//! - route failures through `windows_core::Error`, which reads and sets the
//!   thread's COM error object (`GetErrorInfo`/`SetErrorInfo` in oleaut32).
//!
//! Here every vtable entry runs inside [`guard`], answers exactly what the
//! legacy object answered, and the DLL imports no COM runtime function.

use crate::backend::BackendFactory;
use crate::di::{DIDEVICESTATE, DIDRIVERVERSIONS, DIEFFECT, DIEFFESCAPE, DIHIDFFINITINFO};
use crate::driver::DriverCore;
use crate::guard;
use crate::hresult::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_NOINTERFACE, E_OUTOFMEMORY, E_POINTER,
    E_UNEXPECTED, HRESULT, S_FALSE, S_OK,
};
use core::ffi::c_void;
use std::alloc::{Layout, alloc};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering, fence};
use windows::Win32::Devices::HumanInterfaceDevice::IDirectInputEffectDriver_Vtbl;
use windows::Win32::System::Com::IClassFactory_Vtbl;
use windows::core::{BOOL, GUID, IUnknown_Vtbl};

/// CLSID of the LogiControl effect driver, `{32FC17A4-0050-419A-BB41-59B228B5CFF4}`
/// (`LogiControlFfb.cpp:28-30`).
///
/// This must equal the provider CLSID in the protocol crate's provider
/// registration table (and `registration_plan.json`); the two are unified
/// into one constant by a later package.
pub const CLSID_LOGICONTROL_FFB: GUID = GUID::from_u128(0x32fc17a4_0050_419a_bb41_59b228b5cff4);
/// `IID_IUnknown`.
pub const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
/// `IID_IClassFactory`.
pub const IID_ICLASSFACTORY: GUID = GUID::from_u128(0x00000001_0000_0000_c000_000000000046);
/// `IID_IDirectInputEffectDriver`.
pub const IID_IDIRECTINPUTEFFECTDRIVER: GUID =
    GUID::from_u128(0x02538130_898f_11d0_9ad0_00a0c9a06e35);

/// Live effect-driver objects (`g_objects`). Class factories are not counted,
/// exactly as in the legacy provider.
static OBJECTS: AtomicI32 = AtomicI32::new(0);
/// `IClassFactory::LockServer` balance (`g_locks`).
static LOCKS: AtomicI32 = AtomicI32::new(0);

/// `DllCanUnloadNow`: `S_OK` when no driver object is alive and no server
/// lock is held, otherwise `S_FALSE` (`LogiControlFfb.cpp:443-445`).
pub fn can_unload_now() -> HRESULT {
    if OBJECTS.load(Ordering::SeqCst) == 0 && LOCKS.load(Ordering::SeqCst) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

/// Current `(objects, locks)` counters, for tests and diagnostics.
pub fn counters() -> (i32, i32) {
    (OBJECTS.load(Ordering::SeqCst), LOCKS.load(Ordering::SeqCst))
}

/// Allocates without aborting the host on out-of-memory (the legacy code used
/// `new (std::nothrow)`).
fn try_box<T>(value: T) -> Option<Box<T>> {
    let layout = Layout::new::<T>();
    if layout.size() == 0 {
        return Some(Box::new(value));
    }
    // SAFETY: the layout has a non-zero size.
    let memory = unsafe { alloc(layout) }.cast::<T>();
    if memory.is_null() {
        return None;
    }
    // SAFETY: `memory` is a fresh allocation with `T`'s layout; writing the
    // value initialises it, after which `Box` owns it with the same layout.
    unsafe {
        memory.write(value);
        Some(Box::from_raw(memory))
    }
}

/// Writes `value` to a caller-supplied out pointer if it is non-null.
///
/// # Safety
///
/// `out` must be null or valid for writes of one pointer.
unsafe fn store(out: *mut *mut c_void, value: *mut c_void) {
    if !out.is_null() {
        // SAFETY: non-null and writable by the caller contract.
        unsafe { out.write_unaligned(value) };
    }
}

/// Reads an interface ID, or `None` for a null pointer.
///
/// # Safety
///
/// `iid` must be null or valid for reads of a `GUID`.
unsafe fn read_guid(iid: *const GUID) -> Option<GUID> {
    if iid.is_null() {
        None
    } else {
        // SAFETY: non-null and readable by the caller contract.
        Some(unsafe { iid.read_unaligned() })
    }
}

/// Shared `AddRef`.
fn add_ref(count: &AtomicU32) -> u32 {
    count.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

/// Shared `Release`: returns the remaining count; `true` when the caller must
/// destroy the object.
fn release(count: &AtomicU32) -> (u32, bool) {
    let remaining = count.fetch_sub(1, Ordering::Release).wrapping_sub(1);
    if remaining == 0 {
        fence(Ordering::Acquire);
        (0, true)
    } else {
        (remaining, false)
    }
}

// ---------------------------------------------------------------------------
// Effect driver object.

/// Keeps [`OBJECTS`] in step with the driver object's lifetime. Declared last
/// in [`DriverObject`] so the count drops after the backend has been closed.
struct ObjectCount;

impl ObjectCount {
    fn new() -> Self {
        OBJECTS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for ObjectCount {
    fn drop(&mut self) {
        OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The COM object behind an `IDirectInputEffectDriver` pointer. The vtable
/// pointer is the first field, so the object's address is the interface
/// pointer (and its `IUnknown` identity).
#[repr(C)]
struct DriverObject {
    vtbl: &'static IDirectInputEffectDriver_Vtbl,
    references: AtomicU32,
    core: DriverCore,
    _count: ObjectCount,
}

static DRIVER_VTBL: IDirectInputEffectDriver_Vtbl = IDirectInputEffectDriver_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: driver_query_interface,
        AddRef: driver_add_ref,
        Release: driver_release,
    },
    DeviceID: driver_device_id,
    GetVersions: driver_get_versions,
    Escape: driver_escape,
    SetGain: driver_set_gain,
    SendForceFeedbackCommand: driver_send_force_feedback_command,
    GetForceFeedbackState: driver_get_force_feedback_state,
    DownloadEffect: driver_download_effect,
    DestroyEffect: driver_destroy_effect,
    StartEffect: driver_start_effect,
    StopEffect: driver_stop_effect,
    GetEffectStatus: driver_get_effect_status,
};

/// Recovers the object from an interface pointer.
///
/// # Safety
///
/// `this` must be a live `DriverObject` interface pointer (COM contract: a
/// caller may only invoke methods on a pointer it holds a reference to).
unsafe fn driver<'a>(this: *mut c_void) -> &'a DriverObject {
    // SAFETY: caller contract; the object stays alive while the caller holds
    // its reference, and all mutation goes through atomics and a mutex.
    unsafe { &*this.cast::<DriverObject>() }
}

/// Runs a driver method body inside the panic guard, rejecting a null `this`.
///
/// # Safety
///
/// `this` must be null or a live `DriverObject` interface pointer.
unsafe fn with_driver(this: *mut c_void, body: impl FnOnce(&DriverCore) -> HRESULT) -> HRESULT {
    guard::hresult(|| {
        if this.is_null() {
            return E_POINTER;
        }
        // SAFETY: non-null live interface pointer by the caller contract.
        body(&unsafe { driver(this) }.core)
    })
}

unsafe extern "system" fn driver_query_interface(
    this: *mut c_void,
    iid: *const GUID,
    object: *mut *mut c_void,
) -> HRESULT {
    guard::hresult(|| {
        if object.is_null() {
            return E_POINTER;
        }
        // SAFETY: `object` is non-null and writable (COM out-parameter contract).
        unsafe { store(object, core::ptr::null_mut()) };
        // SAFETY: `iid` is null or readable (COM contract).
        let Some(iid) = (unsafe { read_guid(iid) }) else {
            return E_POINTER;
        };
        if this.is_null() {
            return E_POINTER;
        }
        if iid == IID_IUNKNOWN || iid == IID_IDIRECTINPUTEFFECTDRIVER {
            // SAFETY: `this` is a live driver interface pointer (COM contract).
            add_ref(&unsafe { driver(this) }.references);
            // SAFETY: as above for `object`.
            unsafe { store(object, this) };
            S_OK
        } else {
            E_NOINTERFACE
        }
    })
}

unsafe extern "system" fn driver_add_ref(this: *mut c_void) -> u32 {
    guard::value(0, || {
        if this.is_null() {
            return 0;
        }
        // SAFETY: live driver interface pointer (COM contract).
        add_ref(&unsafe { driver(this) }.references)
    })
}

unsafe extern "system" fn driver_release(this: *mut c_void) -> u32 {
    guard::value(0, || {
        if this.is_null() {
            return 0;
        }
        // SAFETY: live driver interface pointer (COM contract).
        let (remaining, destroy) = release(&unsafe { driver(this) }.references);
        if destroy {
            // SAFETY: the last reference is gone, so nothing else can reach
            // the object; it was created by `Box::into_raw` in `create_driver`.
            drop(unsafe { Box::from_raw(this.cast::<DriverObject>()) });
        }
        remaining
    })
}

unsafe extern "system" fn driver_device_id(
    this: *mut c_void,
    _direct_input_version: u32,
    external_id: u32,
    begin: u32,
    _internal_id: u32,
    init_info: *mut c_void,
) -> HRESULT {
    // SAFETY: COM contract for `this`; DirectInput passes a DIHIDFFINITINFO.
    unsafe {
        with_driver(this, |core| {
            core.device_id(
                external_id,
                begin,
                init_info.cast_const().cast::<DIHIDFFINITINFO>(),
            )
        })
    }
}

unsafe extern "system" fn driver_get_versions(
    this: *mut c_void,
    versions: *mut DIDRIVERVERSIONS,
) -> HRESULT {
    // SAFETY: COM contract for `this` and the out structure.
    unsafe { with_driver(this, |core| core.get_versions(versions)) }
}

unsafe extern "system" fn driver_escape(
    this: *mut c_void,
    _external_id: u32,
    _effect: u32,
    _escape: *mut DIEFFESCAPE,
) -> HRESULT {
    // SAFETY: COM contract for `this`; the escape block is never touched.
    unsafe { with_driver(this, |core| core.escape()) }
}

unsafe extern "system" fn driver_set_gain(
    this: *mut c_void,
    external_id: u32,
    gain: u32,
) -> HRESULT {
    // SAFETY: COM contract for `this`.
    unsafe { with_driver(this, |core| core.set_gain(external_id, gain)) }
}

unsafe extern "system" fn driver_send_force_feedback_command(
    this: *mut c_void,
    external_id: u32,
    command: u32,
) -> HRESULT {
    // SAFETY: COM contract for `this`.
    unsafe {
        with_driver(this, |core| {
            core.send_force_feedback_command(external_id, command)
        })
    }
}

unsafe extern "system" fn driver_get_force_feedback_state(
    this: *mut c_void,
    external_id: u32,
    state: *mut DIDEVICESTATE,
) -> HRESULT {
    // SAFETY: COM contract for `this` and the out structure.
    unsafe {
        with_driver(this, |core| {
            core.get_force_feedback_state(external_id, state)
        })
    }
}

unsafe extern "system" fn driver_download_effect(
    this: *mut c_void,
    external_id: u32,
    effect_id: u32,
    handle: *mut u32,
    effect: *mut DIEFFECT,
    flags: u32,
) -> HRESULT {
    // SAFETY: COM contract for `this`; DirectInput's contract for the effect
    // (`LPCDIEFFECT`: only read) and the in/out handle.
    unsafe {
        with_driver(this, |core| {
            core.download_effect(external_id, effect_id, handle, effect.cast_const(), flags)
        })
    }
}

unsafe extern "system" fn driver_destroy_effect(
    this: *mut c_void,
    external_id: u32,
    handle: u32,
) -> HRESULT {
    // SAFETY: COM contract for `this`.
    unsafe { with_driver(this, |core| core.destroy_effect(external_id, handle)) }
}

unsafe extern "system" fn driver_start_effect(
    this: *mut c_void,
    external_id: u32,
    handle: u32,
    mode: u32,
    iterations: u32,
) -> HRESULT {
    // SAFETY: COM contract for `this`.
    unsafe {
        with_driver(this, |core| {
            core.start_effect(external_id, handle, mode, iterations)
        })
    }
}

unsafe extern "system" fn driver_stop_effect(
    this: *mut c_void,
    external_id: u32,
    handle: u32,
) -> HRESULT {
    // SAFETY: COM contract for `this`.
    unsafe { with_driver(this, |core| core.stop_effect(external_id, handle)) }
}

unsafe extern "system" fn driver_get_effect_status(
    this: *mut c_void,
    external_id: u32,
    handle: u32,
    status: *mut u32,
) -> HRESULT {
    // SAFETY: COM contract for `this` and the out value.
    unsafe {
        with_driver(this, |core| {
            core.get_effect_status(external_id, handle, status)
        })
    }
}

/// Creates a driver object with one reference.
fn create_driver(factory: &dyn BackendFactory) -> Result<*mut DriverObject, HRESULT> {
    let backend = factory.create();
    let object = try_box(DriverObject {
        vtbl: &DRIVER_VTBL,
        references: AtomicU32::new(1),
        core: DriverCore::new(backend),
        _count: ObjectCount::new(),
    })
    .ok_or(E_OUTOFMEMORY)?;
    Ok(Box::into_raw(object))
}

// ---------------------------------------------------------------------------
// Class factory object.

/// The COM object behind an `IClassFactory` pointer.
#[repr(C)]
struct FactoryObject {
    vtbl: &'static IClassFactory_Vtbl,
    references: AtomicU32,
    backends: Arc<dyn BackendFactory>,
}

static FACTORY_VTBL: IClassFactory_Vtbl = IClassFactory_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: factory_query_interface,
        AddRef: factory_add_ref,
        Release: factory_release,
    },
    CreateInstance: factory_create_instance,
    LockServer: factory_lock_server,
};

/// # Safety
///
/// `this` must be a live `FactoryObject` interface pointer.
unsafe fn factory<'a>(this: *mut c_void) -> &'a FactoryObject {
    // SAFETY: caller contract, as for `driver`.
    unsafe { &*this.cast::<FactoryObject>() }
}

unsafe extern "system" fn factory_query_interface(
    this: *mut c_void,
    iid: *const GUID,
    object: *mut *mut c_void,
) -> HRESULT {
    guard::hresult(|| {
        if object.is_null() {
            return E_POINTER;
        }
        // SAFETY: `object` is non-null and writable (COM out-parameter contract).
        unsafe { store(object, core::ptr::null_mut()) };
        // SAFETY: `iid` is null or readable (COM contract).
        let Some(iid) = (unsafe { read_guid(iid) }) else {
            return E_POINTER;
        };
        if this.is_null() {
            return E_POINTER;
        }
        if iid == IID_IUNKNOWN || iid == IID_ICLASSFACTORY {
            // SAFETY: live factory interface pointer (COM contract).
            add_ref(&unsafe { factory(this) }.references);
            // SAFETY: as above for `object`.
            unsafe { store(object, this) };
            S_OK
        } else {
            E_NOINTERFACE
        }
    })
}

unsafe extern "system" fn factory_add_ref(this: *mut c_void) -> u32 {
    guard::value(0, || {
        if this.is_null() {
            return 0;
        }
        // SAFETY: live factory interface pointer (COM contract).
        add_ref(&unsafe { factory(this) }.references)
    })
}

unsafe extern "system" fn factory_release(this: *mut c_void) -> u32 {
    guard::value(0, || {
        if this.is_null() {
            return 0;
        }
        // SAFETY: live factory interface pointer (COM contract).
        let (remaining, destroy) = release(&unsafe { factory(this) }.references);
        if destroy {
            // SAFETY: last reference gone; created by `Box::into_raw` in
            // `get_class_object`.
            drop(unsafe { Box::from_raw(this.cast::<FactoryObject>()) });
        }
        remaining
    })
}

unsafe extern "system" fn factory_create_instance(
    this: *mut c_void,
    outer: *mut c_void,
    iid: *const GUID,
    object: *mut *mut c_void,
) -> HRESULT {
    guard::hresult(|| {
        // Deliberate difference: COM requires failed calls to null the out
        // pointer; the legacy factory left it untouched on aggregation.
        // SAFETY: null or writable (COM out-parameter contract).
        unsafe { store(object, core::ptr::null_mut()) };
        if !outer.is_null() {
            return CLASS_E_NOAGGREGATION;
        }
        if this.is_null() {
            return E_POINTER;
        }
        // SAFETY: live factory interface pointer (COM contract).
        let backends = &unsafe { factory(this) }.backends;
        let driver = match create_driver(backends.as_ref()) {
            Ok(driver) => driver,
            Err(error) => return error,
        };
        // As legacy: QueryInterface for the requested interface, then drop
        // the creation reference (destroying the object if QI failed).
        // SAFETY: `driver` is a live object we hold a reference to; `iid`
        // and `object` are forwarded under the caller's COM contract.
        unsafe {
            let result = driver_query_interface(driver.cast(), iid, object);
            driver_release(driver.cast());
            result
        }
    })
}

unsafe extern "system" fn factory_lock_server(_this: *mut c_void, lock: BOOL) -> HRESULT {
    guard::hresult(|| {
        if lock.as_bool() {
            LOCKS.fetch_add(1, Ordering::SeqCst);
        } else {
            LOCKS.fetch_sub(1, Ordering::SeqCst);
        }
        S_OK
    })
}

/// `DllGetClassObject` with an explicit backend factory. The exported entry
/// point calls this with [`crate::backend::default_backend_factory`]; tests
/// call it with a fake.
///
/// Returns `CLASS_E_CLASSNOTAVAILABLE` for any CLSID other than
/// [`CLSID_LOGICONTROL_FFB`]; otherwise a new class factory queried for `iid`
/// (`IUnknown` or `IClassFactory`).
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
    guard::hresult(|| {
        // Deliberate difference: the legacy code left `*object` untouched on
        // failure and dereferenced a null CLSID.
        // SAFETY: null or writable (caller contract).
        unsafe { store(object, core::ptr::null_mut()) };
        // SAFETY: null or readable (caller contract).
        let Some(clsid) = (unsafe { read_guid(clsid) }) else {
            return E_POINTER;
        };
        if clsid != CLSID_LOGICONTROL_FFB {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        let Some(factory) = try_box(FactoryObject {
            vtbl: &FACTORY_VTBL,
            references: AtomicU32::new(1),
            backends: backends(),
        }) else {
            return E_OUTOFMEMORY;
        };
        let factory = Box::into_raw(factory).cast::<c_void>();
        // SAFETY: `factory` is a live object we hold the creation reference
        // to; `iid` and `object` are forwarded under the caller contract.
        unsafe {
            let result = factory_query_interface(factory, iid, object);
            factory_release(factory);
            result
        }
    })
}

// ---------------------------------------------------------------------------
// Compile-time checks.

// The objects start with their vtable pointer.
const _: () = assert!(core::mem::offset_of!(DriverObject, vtbl) == 0);
const _: () = assert!(core::mem::offset_of!(FactoryObject, vtbl) == 0);
// Eleven methods after the three IUnknown slots, as in dinputd.h.
const _: () = assert!(size_of::<IDirectInputEffectDriver_Vtbl>() == 14 * size_of::<usize>());
const _: () = assert!(size_of::<IClassFactory_Vtbl>() == 5 * size_of::<usize>());
// A panic is reported as E_UNEXPECTED, which must stay distinct from success.
const _: () = assert!(E_UNEXPECTED.0 < 0);
