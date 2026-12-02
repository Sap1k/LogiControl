// SPDX-License-Identifier: GPL-3.0-or-later

//! In-process COM tests through real vtable calls: `DllGetClassObject` (or its
//! fake-backend twin `com::get_class_object`), `IClassFactory::CreateInstance`,
//! and every `IDirectInputEffectDriver` method with real `DIEFFECT`
//! structures, against a recording fake backend.
//!
//! Includes a port of `native/tests/ProviderIdentityTests.cpp`.
//!
//! The object and lock counters behind `DllCanUnloadNow` are process-global,
//! so every test in this binary holds `SERIAL` while it runs.

// Shared with the `it` binary; this binary uses part of it.
#[allow(dead_code)]
#[path = "it/common/mod.rs"]
mod common;

use common::{
    CLSID, Call, ConstantEffect, Driver, Fake, GuardedPage, driver_with, factory_with,
    iid_class_factory, iid_driver, poison,
};
use core::ffi::c_void;
use logicontrol_ffb::com::{self, counters};
use logicontrol_ffb::hresult::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, DIERR_INPUTLOST, DIERR_INVALIDPARAM,
    DIERR_UNSUPPORTED, E_FAIL, E_INVALIDARG, E_NOINTERFACE, E_POINTER, E_UNEXPECTED, HRESULT,
    S_FALSE, S_OK, map_result,
};
use logicontrol_ffb::{DllCanUnloadNow, DllGetClassObject};
use logicontrol_protocol::ipc::{ResultCode, StartFlags};
use logicontrol_protocol::model::{
    EffectParameters, EffectPlaybackState, EffectUpdateMask, ProviderDeviceCommand,
    ProviderDeviceState,
};
use std::sync::{Mutex, MutexGuard, PoisonError};
use windows::Win32::Devices::HumanInterfaceDevice::{
    DIDEVICESTATE, DIDRIVERVERSIONS, DIEFFECT, DIEP_ALLPARAMS, DIEP_GAIN, DIEP_NODOWNLOAD,
    DIEP_NORESTART, DIEP_START, DIES_NODOWNLOAD, DIES_SOLO, DIGFFS_ACTUATORSOFF, DIGFFS_PAUSED,
    DIGFFS_POWERON, DIGFFS_SAFETYSWITCHOFF, DIGFFS_USERFFSWITCHON, DIHIDFFINITINFO, DISFFC_RESET,
    DISFFC_STOPALL,
};
use windows::core::{GUID, IUnknown_Vtbl, PWSTR};

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The real exported `DllGetClassObject`; arguments may be null on purpose.
fn get_class_object(clsid: *const GUID, iid: *const GUID, object: *mut *mut c_void) -> HRESULT {
    // SAFETY: the tests pass null or valid pointers, which is the export's contract.
    unsafe { DllGetClassObject(clsid, iid, object) }
}

fn unload_now() -> HRESULT {
    // SAFETY: no preconditions.
    unsafe { DllCanUnloadNow() }
}

const PATH: &str = r"\\?\hid#vid_046d&pid_c29a#fake-provider-identity";

// --- ProviderIdentityTests.cpp --------------------------------------------

/// Port of `CheckCallbacks`: every broker-backed callback is either accepted
/// (S_OK and reaches the backend) or rejected with E_INVALIDARG without any
/// backend traffic.
fn check_callbacks(driver: &Driver, fake: &Fake, id: u32, accepted: bool) {
    let before = fake.calls().len();
    let connects_before = fake.lock().connects;
    let expected = if accepted { S_OK } else { E_INVALIDARG };
    let last = |label: &str, hr: HRESULT, matches: &dyn Fn(&Call) -> bool| {
        assert_eq!(hr, expected, "joystick {id}, {label}, accepted={accepted}");
        if accepted {
            let calls = fake.calls();
            let last = calls
                .last()
                .unwrap_or_else(|| panic!("{label}: no backend call"));
            assert!(matches(last), "{label}: last call {last:?}");
        }
    };
    last("SetGain", driver.set_gain(id, 1000), &|c| {
        *c == Call::SetGain(1000)
    });
    last(
        "SendForceFeedbackCommand",
        driver.command(id, DISFFC_RESET),
        &|c| *c == Call::Command(ProviderDeviceCommand::Reset),
    );
    let (hr, _) = driver.state(id);
    last("GetForceFeedbackState", hr, &|c| *c == Call::State);

    let mut effect = ConstantEffect::new(500, 0);
    let mut handle = 0;
    let hr = driver.download(id, 0, &mut handle, &mut effect.effect, DIEP_ALLPARAMS);
    last("DownloadEffect", hr, &|c| {
        matches!(c, Call::Upsert { handle: 0, .. })
    });
    if accepted {
        assert_eq!(
            handle, 1,
            "Download did not return the broker effect handle."
        );
    }
    last("StartEffect", driver.start(id, 1, 0, 1), &|c| {
        *c == Call::Start {
            handle: 1,
            iterations: 1,
            flags: StartFlags::RESTART.bits(),
        }
    });
    let (hr, _) = driver.status(id, 1);
    last("GetEffectStatus", hr, &|c| *c == Call::Status(1));
    last("StopEffect", driver.stop(id, 1), &|c| *c == Call::Stop(1));
    last("DestroyEffect", driver.destroy(id, 1), &|c| {
        *c == Call::Destroy(1)
    });

    let sends = fake
        .calls()
        .iter()
        .skip(before)
        .filter(|c| !matches!(c, Call::Connect(_) | Call::Close))
        .count();
    assert_eq!(
        sends,
        if accepted { 8 } else { 0 },
        "Unexpected callback IPC count."
    );
    if !accepted {
        assert_eq!(
            fake.lock().connects,
            connects_before,
            "An invalid identity opened IPC."
        );
    }
}

/// Port of `ProviderIdentityTests.cpp` `main`: joystick IDs 0, 1 and MAXDWORD
/// are all valid identities (none doubles as the "uninitialised" marker),
/// `DeviceID` stays lazy, a mismatched ID is rejected, and closing the device
/// closes its session.
#[test]
fn provider_identity_lifecycle_for_ids_0_1_and_maxdword() {
    let _serial = serial();
    let fake = Fake::new();
    let factory = factory_with(&fake);
    let driver = factory.create_driver();
    assert_eq!(factory.release(), 0);

    for id in [0u32, 1, u32::MAX] {
        check_callbacks(&driver, &fake, id, false);
        let connects = fake.lock().connects;
        assert_eq!(
            driver.device_id_raw(id, 1, core::ptr::null_mut()),
            E_INVALIDARG,
            "Missing initialization info was accepted."
        );
        check_callbacks(&driver, &fake, id, false);
        assert_eq!(
            driver.device_id(id, "fake-provider-identity"),
            S_OK,
            "DeviceID failed."
        );
        assert_eq!(
            fake.lock().connects,
            connects,
            "DeviceID must keep IPC lazy."
        );
        check_callbacks(&driver, &fake, id ^ 1, false);
        check_callbacks(&driver, &fake, id, true);
        assert_eq!(
            fake.lock().bound_path.as_deref(),
            Some("fake-provider-identity"),
            "The provider bound the wrong path."
        );
        let closes = fake.lock().closes;
        assert_eq!(driver.close_device(id), S_OK, "Device close failed.");
        assert_eq!(
            fake.lock().closes,
            closes + 1,
            "Closing the device did not close its IPC session."
        );
        check_callbacks(&driver, &fake, id, false);
        check_callbacks(&driver, &fake, 0, false);
    }
    assert_eq!(driver.release(), 0);
    assert_eq!(unload_now(), S_OK, "The provider leaked a COM object.");
    let violations = fake.lock().violations.clone();
    assert!(violations.is_empty(), "{violations:?}");
}

// --- Class factory, exports and reference counting ------------------------

#[test]
fn dll_get_class_object_and_can_unload_now_track_objects_and_locks() {
    let _serial = serial();
    assert_eq!(counters(), (0, 0));
    assert_eq!(unload_now(), S_OK);

    // The real export, with the default (provider-pipe) backend. Creating
    // drivers performs no I/O; nothing here calls a broker operation.
    let mut object = core::ptr::null_mut();
    // SAFETY: valid GUIDs and out slot.
    let hr = unsafe { DllGetClassObject(&CLSID, &iid_class_factory(), &mut object) };
    assert_eq!(hr, S_OK);
    let factory = common::Factory(object);
    // Deliberate difference: a live class factory now holds the DLL (the
    // legacy provider did not count factories and reported S_OK here).
    assert_eq!(counters(), (1, 0));
    assert_eq!(unload_now(), S_FALSE);

    assert_eq!(factory.lock_server(true), S_OK);
    assert_eq!(counters(), (1, 1));
    assert_eq!(factory.lock_server(true), S_OK);
    assert_eq!(factory.lock_server(false), S_OK);
    assert_eq!(counters(), (1, 1));
    assert_eq!(factory.lock_server(false), S_OK);
    assert_eq!(counters(), (1, 0));

    let first = factory.create_driver();
    let second = factory.create_driver();
    assert_eq!(counters(), (3, 0));
    assert_eq!(unload_now(), S_FALSE);
    assert_eq!(factory.release(), 0);
    assert_eq!(counters(), (2, 0));
    assert_eq!(unload_now(), S_FALSE, "drivers outlive the factory");

    assert_eq!(first.add_ref(), 2);
    assert_eq!(first.release_one(), 1);
    assert_eq!(first.release(), 0);
    assert_eq!(unload_now(), S_FALSE);
    assert_eq!(second.release(), 0);
    assert_eq!(counters(), (0, 0));
    assert_eq!(unload_now(), S_OK);
}

/// A class factory alone keeps `DllCanUnloadNow` at `S_FALSE` until its last
/// reference is released, including references obtained through
/// `QueryInterface`.
#[test]
fn class_factories_are_counted_by_dll_can_unload_now() {
    let _serial = serial();
    assert_eq!(unload_now(), S_OK);
    let fake = Fake::new();
    let first = factory_with(&fake);
    let second = factory_with(&fake);
    assert_eq!(counters(), (2, 0));
    assert_eq!(unload_now(), S_FALSE);
    let (hr, unknown) = first.query_interface(&com::IID_IUNKNOWN);
    assert_eq!(hr, S_OK);
    assert_eq!(first.release(), 1, "the IUnknown reference keeps it alive");
    assert_eq!(second.release(), 0);
    assert_eq!(counters(), (1, 0));
    assert_eq!(unload_now(), S_FALSE);
    assert_eq!(common::Factory(unknown).release(), 0);
    assert_eq!(counters(), (0, 0));
    assert_eq!(unload_now(), S_OK);
    // No backend is created by a factory that never creates a driver.
    assert_eq!(fake.lock().created, 0);
}

/// Deliberate difference: an unbalanced `LockServer(FALSE)` is ignored. The
/// legacy counter went negative, which made `DllCanUnloadNow` report `S_FALSE`
/// for the rest of the process.
#[test]
fn unbalanced_lock_server_false_does_not_go_negative() {
    let _serial = serial();
    let fake = Fake::new();
    let factory = factory_with(&fake);
    for _ in 0..3 {
        assert_eq!(factory.lock_server(false), S_OK);
    }
    assert_eq!(counters(), (1, 0));
    assert_eq!(factory.lock_server(true), S_OK);
    assert_eq!(counters(), (1, 1));
    assert_eq!(factory.lock_server(false), S_OK);
    assert_eq!(factory.lock_server(false), S_OK);
    assert_eq!(counters(), (1, 0));
    assert_eq!(factory.release(), 0);
    assert_eq!(
        unload_now(),
        S_OK,
        "one lock and one unlock leave the DLL idle"
    );
}

#[test]
fn default_backend_reports_input_lost() {
    let _serial = serial();
    let mut object = core::ptr::null_mut();
    assert_eq!(
        get_class_object(&CLSID, &iid_class_factory(), &mut object),
        S_OK
    );
    let factory = common::Factory(object);
    let driver = factory.create_driver();
    assert_eq!(factory.release(), 0);
    assert_eq!(driver.device_id(1, PATH), S_OK);
    assert_eq!(driver.set_gain(1, 5000), DIERR_INPUTLOST);
    assert_eq!(driver.command(1, DISFFC_STOPALL), DIERR_INPUTLOST);
    let mut effect = ConstantEffect::new(500, 1);
    let mut handle = 0;
    assert_eq!(
        driver.download(1, 0, &mut handle, &mut effect.effect, DIEP_ALLPARAMS),
        DIERR_INPUTLOST
    );
    assert_eq!(handle, 0);
    assert_eq!(driver.escape(1), DIERR_UNSUPPORTED);
    assert_eq!(driver.close_device(1), S_OK);
    assert_eq!(driver.release(), 0);
    assert_eq!(unload_now(), S_OK);
}

#[test]
fn class_object_rejects_wrong_clsid_null_pointers_and_other_interfaces() {
    let _serial = serial();
    let wrong = GUID::from_u128(0x32fc17a4_0050_419a_bb41_59b228b5cff5);
    let mut object = poison::<c_void>();
    // SAFETY: valid pointers.
    let hr = unsafe { DllGetClassObject(&wrong, &iid_class_factory(), &mut object) };
    assert_eq!(hr, CLASS_E_CLASSNOTAVAILABLE);
    assert!(object.is_null(), "out pointer must be cleared on failure");

    assert_eq!(
        get_class_object(core::ptr::null(), &iid_class_factory(), &mut object),
        E_POINTER
    );
    assert_eq!(
        get_class_object(&CLSID, &iid_class_factory(), core::ptr::null_mut()),
        E_POINTER
    );
    assert_eq!(
        get_class_object(&CLSID, core::ptr::null(), &mut object),
        E_POINTER
    );
    assert!(object.is_null());

    // The factory does not answer the driver interface.
    let mut object = poison::<c_void>();
    assert_eq!(
        get_class_object(&CLSID, &iid_driver(), &mut object),
        E_NOINTERFACE
    );
    assert!(object.is_null());
    assert_eq!(counters(), (0, 0), "the rejected factory was destroyed");
    let fake = Fake::new();
    let factory = factory_with(&fake);
    check_query_interface(factory.0, iid_class_factory(), iid_driver());

    // Aggregation is refused and creates nothing.
    let (hr, out) = factory.create_instance(poison(), &iid_driver());
    assert_eq!(hr, CLASS_E_NOAGGREGATION);
    assert!(out.is_null());
    // An unsupported interface destroys the new object again; only the
    // factory itself stays counted.
    let (hr, out) = factory.create_instance(core::ptr::null_mut(), &iid_class_factory());
    assert_eq!(hr, E_NOINTERFACE);
    assert!(out.is_null());
    assert_eq!(counters(), (1, 0));
    let (dropped, created) = {
        let state = fake.lock();
        (state.dropped, state.created)
    };
    assert_eq!(dropped, created);
    // Null IID and null out pointer.
    let mut out = poison::<c_void>();
    // SAFETY: live factory; null pointers are part of the contract.
    let hr = unsafe {
        (factory.vtbl().CreateInstance)(
            factory.0,
            core::ptr::null_mut(),
            core::ptr::null(),
            &mut out,
        )
    };
    assert_eq!(hr, E_POINTER);
    assert!(out.is_null());
    let (dropped, created) = {
        let state = fake.lock();
        (state.dropped, state.created)
    };
    assert_eq!(dropped, created);
    // IUnknown is a valid CreateInstance interface.
    let (hr, out) = factory.create_instance(core::ptr::null_mut(), &com::IID_IUNKNOWN);
    assert_eq!(hr, S_OK);
    assert_eq!(counters(), (2, 0));
    assert_eq!(Driver(out).release(), 0);
    assert_eq!(
        factory.add_ref(),
        2,
        "error paths left the factory balanced"
    );
    assert_eq!(factory.release_one(), 1);
    assert_eq!(factory.release(), 0);
    assert_eq!(unload_now(), S_OK);
}

/// `IUnknown::QueryInterface` through the object's vtable.
fn query(this: *mut c_void, iid: *const GUID) -> (HRESULT, *mut c_void) {
    let mut out = poison::<c_void>();
    // SAFETY: `this` is a live COM pointer held by the caller; `iid` is null
    // or valid, `out` is a valid slot.
    let hr = unsafe { (unknown_vtbl(this).QueryInterface)(this, iid, &mut out) };
    (hr, out)
}

/// `IUnknown::AddRef` and `Release` through the object's vtable.
fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: live COM pointer held by the caller.
    unsafe { (unknown_vtbl(this).AddRef)(this) }
}

fn release(this: *mut c_void) -> u32 {
    // SAFETY: the caller owns the reference it gives up here.
    unsafe { (unknown_vtbl(this).Release)(this) }
}

fn unknown_vtbl<'a>(this: *mut c_void) -> &'a IUnknown_Vtbl {
    // SAFETY: every COM vtable starts with the IUnknown slots.
    unsafe { &**this.cast::<*const IUnknown_Vtbl>() }
}

const IID_IINSPECTABLE: GUID = GUID::from_u128(0xaf86e2e0_b12d_4c6a_9c5a_d7aa65101e90);
const IID_IAGILEOBJECT: GUID = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);
const IID_IMARSHAL: GUID = GUID::from_u128(0x00000003_0000_0000_c000_000000000046);
const IID_IWEAKREFERENCESOURCE: GUID = GUID::from_u128(0x00000038_0000_0000_c000_000000000046);
const IID_ARBITRARY: GUID = GUID::from_u128(0xae49a2b8_e1bc_4c2f_9b86_fcbf0f0a6b6d);

/// Documents what `QueryInterface` answers on an `#[implement]` object that
/// the caller holds exactly one reference to, and checks that every query
/// leaves the reference count balanced.
///
/// Deliberate difference from the legacy provider (which answered only
/// `IUnknown` and its own interface): the `windows` crate's objects also
/// answer `IInspectable`, `IAgileObject`, `IMarshal` (free-threaded
/// marshaler wrapper) and `IWeakReferenceSource`. The `IUnknown` identity is
/// a separate vtable slot of the same object, so it is not equal to the
/// interface pointer, but it is the same from every interface (COM identity
/// rule).
fn check_query_interface(this: *mut c_void, own: GUID, other: GUID) {
    let (hr, identity) = query(this, &com::IID_IUNKNOWN);
    assert_eq!(hr, S_OK);
    assert!(!identity.is_null());
    let (hr, again) = query(identity, &com::IID_IUNKNOWN);
    assert_eq!((hr, again), (S_OK, identity), "stable IUnknown identity");
    assert_eq!(release(again), 2);
    let (hr, own_ptr) = query(identity, &own);
    assert_eq!((hr, own_ptr), (S_OK, this), "own interface from IUnknown");
    assert_eq!(release(own_ptr), 2);
    assert_eq!(release(identity), 1);

    let (hr, own_ptr) = query(this, &own);
    assert_eq!((hr, own_ptr), (S_OK, this));
    assert_eq!(release(own_ptr), 1);

    for iid in [IID_IINSPECTABLE, IID_IAGILEOBJECT] {
        let (hr, out) = query(this, &iid);
        assert_eq!((hr, out), (S_OK, identity), "{iid:?}");
        assert_eq!(release(out), 1, "{iid:?}");
    }
    // IMarshal: a separately counted wrapper (holding one object reference)
    // around the free-threaded marshaler.
    let (hr, out) = query(this, &IID_IMARSHAL);
    assert_eq!(hr, S_OK);
    assert!(!out.is_null() && out != this && out != identity);
    assert_eq!(release(out), 0, "marshaler wrapper released");
    // IWeakReferenceSource: a tear-off whose strong Release is forwarded to
    // the object, so it reports the object's remaining count.
    let (hr, out) = query(this, &IID_IWEAKREFERENCESOURCE);
    assert_eq!(hr, S_OK);
    assert!(!out.is_null() && out != this && out != identity);
    assert_eq!(release(out), 1, "weak-reference source released");

    for iid in [IID_ARBITRARY, other] {
        let (hr, out) = query(this, &iid);
        assert_eq!(hr, E_NOINTERFACE, "{iid:?}");
        assert!(out.is_null(), "{iid:?}: out pointer cleared");
    }
    // Null out pointer.
    // SAFETY: live object; a null out pointer is part of the contract.
    let hr = unsafe {
        (unknown_vtbl(this).QueryInterface)(this, &com::IID_IUNKNOWN, core::ptr::null_mut())
    };
    assert_eq!(hr, E_POINTER);
    // Null IID: E_POINTER. Deviation from the previous hand-written shim: the
    // generated QueryInterface returns before touching the out pointer, so it
    // is not cleared in this one case.
    let (hr, out) = query(this, core::ptr::null());
    assert_eq!(hr, E_POINTER);
    assert_eq!(out, poison::<c_void>());

    // Every query above, successful or not, left the count where it was.
    assert_eq!(add_ref(this), 2);
    assert_eq!(release(this), 1);
}

#[test]
fn driver_query_interface_answers_iunknown_its_interface_and_agile_interfaces() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = driver_with(&fake);
    check_query_interface(driver.0, iid_driver(), iid_class_factory());
    assert_eq!(counters(), (1, 0), "tear-offs do not count as objects");
    assert_eq!(driver.release(), 0);
    assert_eq!(fake.lock().dropped, 1);
    assert_eq!(unload_now(), S_OK);
}

// --- Driver methods --------------------------------------------------------

fn bound_driver(fake: &Fake) -> Driver {
    let driver = driver_with(fake);
    assert_eq!(driver.device_id(7, PATH), S_OK);
    driver
}

#[test]
fn connection_is_lazy_and_reused_and_released_on_final_release() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    assert!(
        fake.calls().is_empty(),
        "DeviceID must not contact the broker"
    );
    assert_eq!(driver.escape(7), DIERR_UNSUPPORTED);
    let mut versions = DIDRIVERVERSIONS {
        dwSize: size_of::<DIDRIVERVERSIONS>() as u32,
        ..Default::default()
    };
    assert_eq!(driver.get_versions_raw(&mut versions), S_OK);
    assert!(fake.calls().is_empty(), "Escape/GetVersions need no broker");

    assert_eq!(driver.set_gain(7, 0), S_OK);
    assert_eq!(driver.set_gain(7, 10_000), S_OK);
    assert_eq!(
        fake.take_calls(),
        vec![
            Call::Connect(PATH.to_owned()),
            Call::SetGain(0),
            Call::SetGain(10_000)
        ]
    );

    // A dropped session (backend reports disconnected) reconnects on the next call.
    fake.lock().connected = false;
    assert_eq!(driver.set_gain(7, 1), S_OK);
    assert_eq!(
        fake.take_calls(),
        vec![Call::Connect(PATH.to_owned()), Call::SetGain(1)]
    );

    // The final Release closes the session and drops the backend.
    assert_eq!(driver.release(), 0);
    assert_eq!(fake.take_calls(), vec![Call::Close]);
    assert_eq!(fake.lock().dropped, 1);
    assert_eq!(unload_now(), S_OK);
}

#[test]
fn connect_failures_map_and_retry_on_every_call() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    for (code, expected) in [
        (ResultCode::SessionLost, DIERR_INPUTLOST),
        (ResultCode::VersionMismatch, DIERR_INPUTLOST),
        (ResultCode::DeviceNotReady, DIERR_INPUTLOST),
        (ResultCode::InvalidArgument, DIERR_INVALIDPARAM),
        (ResultCode::ProtocolError, E_FAIL),
        (ResultCode::Ok, E_FAIL),
    ] {
        fake.lock().connect_result = Err(code);
        assert_eq!(driver.set_gain(7, 1), expected, "{code:?}");
        assert_eq!(driver.stop(7, 3), expected, "{code:?}");
    }
    let calls = fake.take_calls();
    assert!(
        calls.iter().all(|c| matches!(c, Call::Connect(_))),
        "{calls:?}"
    );
    assert_eq!(calls.len(), 12);
    assert_eq!(driver.release(), 0);
    let violations = fake.lock().violations.clone();
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn device_path_is_converted_and_bounded_at_bind_time() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = driver_with(&fake);

    // Exactly 512 UTF-8 bytes binds.
    let longest = "a".repeat(512);
    assert_eq!(driver.device_id(1, &longest), S_OK);
    assert_eq!(driver.set_gain(1, 1), S_OK);
    assert_eq!(fake.lock().bound_path.as_deref(), Some(longest.as_str()));
    assert_eq!(driver.close_device(1), S_OK);

    // 513 bytes (here 171 three-byte characters) is refused without contacting the broker.
    let too_long = "\u{20AC}".repeat(171);
    assert_eq!(too_long.len(), 513);
    fake.take_calls();
    assert_eq!(
        driver.device_id(1, &too_long),
        S_OK,
        "DeviceID itself stays lazy"
    );
    assert_eq!(driver.set_gain(1, 1), DIERR_INVALIDPARAM);
    assert!(fake.take_calls().is_empty());

    // Unpaired surrogates are refused (legacy: WC_ERR_INVALID_CHARS).
    let mut lone = vec![u16::from(b'x'), 0xD800, 0];
    let mut init = DIHIDFFINITINFO {
        dwSize: size_of::<DIHIDFFINITINFO>() as u32,
        pwszDeviceInterface: PWSTR(lone.as_mut_ptr()),
        GuidInstance: GUID::zeroed(),
    };
    assert_eq!(driver.device_id_raw(1, 1, (&raw mut init).cast()), S_OK);
    assert_eq!(driver.set_gain(1, 1), DIERR_INVALIDPARAM);
    assert!(fake.take_calls().is_empty());

    // An unterminated path is read only up to the bound: 513 units end at a
    // guard page and nothing after them is touched.
    let mut page = GuardedPage::new();
    let units = vec![u16::from(b'z'); 513];
    let text = page.place_slice(&units);
    let mut init = DIHIDFFINITINFO {
        dwSize: size_of::<DIHIDFFINITINFO>() as u32,
        pwszDeviceInterface: PWSTR(text),
        GuidInstance: GUID::zeroed(),
    };
    assert_eq!(driver.device_id_raw(1, 1, (&raw mut init).cast()), S_OK);
    assert_eq!(driver.set_gain(1, 1), DIERR_INVALIDPARAM);
    assert!(fake.take_calls().is_empty());

    assert_eq!(driver.release(), 0);
}

#[test]
fn device_id_validates_init_info() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = driver_with(&fake);
    let mut page = GuardedPage::new();
    // dwSize short: only the size field exists before the guard page.
    for size in [0u32, size_of::<DIHIDFFINITINFO>() as u32 - 1] {
        let pointer = page.place(&size);
        assert_eq!(
            driver.device_id_raw(1, 1, pointer.cast()),
            E_INVALIDARG,
            "dwSize {size}"
        );
    }
    let mut empty = [0u16];
    for interface in [core::ptr::null_mut(), empty.as_mut_ptr()] {
        let mut init = DIHIDFFINITINFO {
            dwSize: size_of::<DIHIDFFINITINFO>() as u32,
            pwszDeviceInterface: PWSTR(interface),
            GuidInstance: GUID::zeroed(),
        };
        assert_eq!(
            driver.device_id_raw(1, 1, (&raw mut init).cast()),
            E_INVALIDARG
        );
    }
    // A failed DeviceID leaves no identity behind.
    assert_eq!(driver.set_gain(1, 1), E_INVALIDARG);
    // DeviceID(begin=0) succeeds even without an identity or init info.
    assert_eq!(driver.close_device(99), S_OK);
    assert!(fake.calls().is_empty());
    assert_eq!(driver.release(), 0);
}

#[test]
fn set_gain_and_commands_validate_arguments() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    assert_eq!(driver.set_gain(7, 10_001), E_INVALIDARG);
    assert_eq!(driver.set_gain(7, u32::MAX), E_INVALIDARG);
    for invalid in [0u32, 3, 6, 64, 0x3F, u32::MAX] {
        assert_eq!(driver.command(7, invalid), E_INVALIDARG, "{invalid:#x}");
    }
    assert!(fake.calls().is_empty());
    for (disffc, command) in [
        (1, ProviderDeviceCommand::Reset),
        (2, ProviderDeviceCommand::StopAll),
        (4, ProviderDeviceCommand::Pause),
        (8, ProviderDeviceCommand::Continue),
        (16, ProviderDeviceCommand::ActuatorsOn),
        (32, ProviderDeviceCommand::ActuatorsOff),
    ] {
        assert_eq!(driver.command(7, disffc), S_OK);
        assert_eq!(fake.calls().last(), Some(&Call::Command(command)));
    }
    assert_eq!(driver.release(), 0);
}

#[test]
fn every_result_code_maps_through_the_vtable() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    for value in 0..=15 {
        let code = ResultCode::try_from(value).expect("code");
        fake.lock().unit_result = if code == ResultCode::Ok {
            Ok(())
        } else {
            Err(code)
        };
        let expected = if code == ResultCode::Ok {
            S_OK
        } else {
            map_result(code)
        };
        assert_eq!(driver.set_gain(7, 1), expected, "{code:?}");
        assert_eq!(driver.destroy(7, 1), expected, "{code:?}");
        assert_eq!(driver.start(7, 1, 0, 1), expected, "{code:?}");
    }
    assert_eq!(map_result(ResultCode::NotFound).0 as u32, 0x8004_0203);
    assert_eq!(driver.release(), 0);
}

#[test]
fn force_feedback_state_composition_and_validation() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    fake.lock().state_result = Ok(ProviderDeviceState {
        paused: true,
        actuators_enabled: false,
        has_active_effects: true,
        ready: true,
        emergency_stop_latched: false,
        downloaded_effect_count: 3,
    });
    let (hr, state) = driver.state(7);
    assert_eq!(hr, S_OK);
    assert_eq!(
        state.dwState,
        DIGFFS_POWERON
            | DIGFFS_SAFETYSWITCHOFF
            | DIGFFS_USERFFSWITCHON
            | DIGFFS_PAUSED
            | DIGFFS_ACTUATORSOFF
    );
    assert_eq!(state.dwLoad, 18);
    assert_eq!(
        state.dwSize,
        size_of::<DIDEVICESTATE>() as u32,
        "dwSize untouched"
    );

    // Errors leave the structure untouched.
    fake.lock().state_result = Err(ResultCode::DeviceNotReady);
    let (hr, state) = driver.state(7);
    assert_eq!(hr, DIERR_INPUTLOST);
    assert_eq!((state.dwState, state.dwLoad), (0xDEAD, 0xBEEF));

    // Null and short structures, without touching the broker.
    fake.take_calls();
    assert_eq!(driver.state_raw(7, core::ptr::null_mut()), E_INVALIDARG);
    let mut page = GuardedPage::new();
    let short = page.place(&(size_of::<DIDEVICESTATE>() as u32 - 1));
    assert_eq!(driver.state_raw(7, short.cast()), E_INVALIDARG);
    // An exactly sized structure at a guard page is written in bounds.
    let exact = page.place(&DIDEVICESTATE {
        dwSize: size_of::<DIDEVICESTATE>() as u32,
        dwState: 0,
        dwLoad: 0,
    });
    fake.lock().state_result = Ok(ProviderDeviceState {
        actuators_enabled: true,
        downloaded_effect_count: 16,
        ..Default::default()
    });
    assert_eq!(driver.state_raw(7, exact), S_OK);
    // SAFETY: `exact` points into the guarded page, still mapped.
    let written = unsafe { exact.read() };
    assert_eq!(written.dwLoad, 100);
    assert_eq!(fake.calls(), vec![Call::State]);
    assert_eq!(driver.release(), 0);
}

#[test]
fn get_versions_validates_its_structure() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = driver_with(&fake);
    assert_eq!(driver.get_versions_raw(core::ptr::null_mut()), E_INVALIDARG);
    let mut page = GuardedPage::new();
    let short = page.place(&(size_of::<DIDRIVERVERSIONS>() as u32 - 1));
    assert_eq!(driver.get_versions_raw(short.cast()), E_INVALIDARG);
    let exact = page.place(&DIDRIVERVERSIONS {
        dwSize: size_of::<DIDRIVERVERSIONS>() as u32,
        ..Default::default()
    });
    assert_eq!(driver.get_versions_raw(exact), S_OK);
    // SAFETY: still mapped.
    let written = unsafe { exact.read() };
    assert_eq!(written.dwFFDriverVersion, 0x0002_0000);
    assert_eq!(driver.release(), 0);
}

#[test]
fn download_upserts_and_writes_the_handle_back() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    fake.lock().upsert_result = Ok(9);
    let mut effect = ConstantEffect::new(-2500, -1);
    let mut handle = 0;
    assert_eq!(
        driver.download(7, 0, &mut handle, &mut effect.effect, DIEP_ALLPARAMS),
        S_OK
    );
    assert_eq!(handle, 9);
    let calls = fake.take_calls();
    let Call::Upsert {
        handle: 0,
        mask,
        definition,
    } = &calls[1]
    else {
        panic!("{calls:?}");
    };
    assert_eq!(*mask, EffectUpdateMask::ALL);
    assert_eq!(
        definition.parameters,
        EffectParameters::Constant { magnitude: -2500 }
    );
    assert_eq!(definition.common.direction, -10_000);
    assert_eq!(definition.common.duration_us, 250_000);
    assert_eq!(definition.common.axis, 3);

    // A partial update sends the existing handle and only the masked bits.
    effect.effect.dwGain = 4000;
    assert_eq!(
        driver.download(7, 0, &mut handle, &mut effect.effect, DIEP_GAIN),
        S_OK
    );
    let calls = fake.take_calls();
    assert!(
        matches!(&calls[..], [Call::Upsert { handle: 9, mask, definition }]
            if *mask == EffectUpdateMask::GAIN && definition.common.gain == 4000),
        "{calls:?}"
    );
    assert_eq!(driver.release(), 0);
}

#[test]
fn download_with_start_and_norestart() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    let mut effect = ConstantEffect::new(100, 1);
    let mut handle = 0;
    assert_eq!(
        driver.download(
            7,
            0,
            &mut handle,
            &mut effect.effect,
            DIEP_ALLPARAMS | DIEP_START
        ),
        S_OK
    );
    assert_eq!(
        fake.take_calls()[2..],
        [Call::Start {
            handle: 1,
            iterations: 1,
            flags: StartFlags::RESTART.bits()
        }]
    );
    let flags = DIEP_ALLPARAMS | DIEP_START | DIEP_NORESTART;
    assert_eq!(
        driver.download(7, 0, &mut handle, &mut effect.effect, flags),
        S_OK
    );
    assert_eq!(
        fake.take_calls()[1..],
        [Call::Start {
            handle: 1,
            iterations: 1,
            flags: 0
        }]
    );
    // NORESTART alone does not start anything.
    assert_eq!(
        driver.download(
            7,
            0,
            &mut handle,
            &mut effect.effect,
            DIEP_ALLPARAMS | DIEP_NORESTART
        ),
        S_OK
    );
    assert!(matches!(&fake.take_calls()[..], [Call::Upsert { .. }]));
    // A failing start is the result of the download, handle already written.
    fake.lock().unit_result = Err(ResultCode::OtherApplicationHasPriority);
    handle = 0;
    assert_eq!(
        driver.download(
            7,
            0,
            &mut handle,
            &mut effect.effect,
            DIEP_ALLPARAMS | DIEP_START
        ),
        map_result(ResultCode::OtherApplicationHasPriority)
    );
    assert_eq!(handle, 1);
    assert_eq!(driver.release(), 0);
}

#[test]
fn download_nodownload_validates_only() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    let mut effect = ConstantEffect::new(100, 1);
    let mut handle = 5;
    let flags = DIEP_ALLPARAMS | DIEP_NODOWNLOAD | DIEP_START;
    assert_eq!(
        driver.download(7, 0, &mut handle, &mut effect.effect, flags),
        S_OK
    );
    assert_eq!(handle, 5, "NODOWNLOAD leaves the handle alone");
    let calls = fake.take_calls();
    assert!(
        matches!(
            &calls[..],
            [Call::Connect(_), Call::Validate { handle: 5, .. }]
        ),
        "{calls:?}"
    );
    fake.lock().unit_result = Err(ResultCode::InvalidArgument);
    assert_eq!(
        driver.download(7, 0, &mut handle, &mut effect.effect, flags),
        DIERR_INVALIDPARAM
    );
    assert_eq!(driver.release(), 0);
}

#[test]
fn download_handle_failures() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    let mut effect = ConstantEffect::new(100, 1);
    // The broker returning handle 0 is E_FAIL; the 0 is still written back.
    fake.lock().upsert_result = Ok(0);
    let mut handle = 77;
    assert_eq!(
        driver.download(
            7,
            0,
            &mut handle,
            &mut effect.effect,
            DIEP_ALLPARAMS | DIEP_START
        ),
        E_FAIL
    );
    assert_eq!(handle, 0);
    assert!(!fake.calls().iter().any(|c| matches!(c, Call::Start { .. })));
    // An upsert error leaves the handle untouched.
    fake.lock().upsert_result = Err(ResultCode::DeviceFull);
    handle = 77;
    assert_eq!(
        driver.download(7, 0, &mut handle, &mut effect.effect, DIEP_ALLPARAMS),
        map_result(ResultCode::DeviceFull)
    );
    assert_eq!(handle, 77);
    assert_eq!(driver.release(), 0);
}

#[test]
fn download_rejects_hostile_input_before_contacting_the_broker() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    let mut effect = ConstantEffect::new(100, 1);
    let mut handle = 0;
    assert_eq!(
        driver.download_raw(
            7,
            0,
            core::ptr::null_mut(),
            &mut effect.effect,
            DIEP_ALLPARAMS
        ),
        E_INVALIDARG
    );
    assert_eq!(
        driver.download_raw(7, 0, &mut handle, core::ptr::null_mut(), DIEP_ALLPARAMS),
        E_INVALIDARG
    );
    assert_eq!(
        driver.download(8, 0, &mut handle, &mut effect.effect, DIEP_ALLPARAMS),
        E_INVALIDARG
    );
    for flags in [0x400, 0x0800_0000, u32::MAX] {
        assert_eq!(
            driver.download(7, 0, &mut handle, &mut effect.effect, flags),
            DIERR_INVALIDPARAM
        );
    }
    for id in [11, 0xFF, 0x101, u32::MAX] {
        assert_eq!(
            driver.download(7, id, &mut handle, &mut effect.effect, DIEP_ALLPARAMS),
            DIERR_UNSUPPORTED
        );
    }
    effect.effect.dwSize -= 1;
    assert_eq!(
        driver.download(7, 0, &mut handle, &mut effect.effect, DIEP_ALLPARAMS),
        DIERR_INVALIDPARAM
    );
    effect.effect.dwSize += 1;
    effect.effect.cbTypeSpecificParams += 1;
    assert_eq!(
        driver.download(7, 0, &mut handle, &mut effect.effect, DIEP_ALLPARAMS),
        DIERR_INVALIDPARAM
    );
    effect.effect.cbTypeSpecificParams -= 1;
    effect.effect.cAxes = 2;
    assert_eq!(
        driver.download(7, 0, &mut handle, &mut effect.effect, DIEP_ALLPARAMS),
        DIERR_INVALIDPARAM
    );
    // A DIEFFECT whose dwSize field is the last readable thing.
    let mut page = GuardedPage::new();
    let short = page
        .place(&(size_of::<DIEFFECT>() as u32 - 1))
        .cast::<DIEFFECT>();
    assert_eq!(
        driver.download_raw(7, 0, &mut handle, short, DIEP_ALLPARAMS),
        DIERR_INVALIDPARAM
    );
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    assert_eq!(handle, 0);
    assert_eq!(driver.release(), 0);
}

#[test]
fn start_stop_destroy_validate_arguments() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    assert_eq!(driver.start(7, 0, 0, 1), E_INVALIDARG);
    assert_eq!(driver.start(7, 1, 0, 0), E_INVALIDARG);
    assert_eq!(driver.start(7, 1, 2, 1), E_INVALIDARG);
    assert_eq!(driver.start(7, 1, 0x4000_0000, 1), E_INVALIDARG);
    assert_eq!(driver.stop(7, 0), E_INVALIDARG);
    assert_eq!(driver.destroy(7, 0), E_INVALIDARG);
    let (hr, status) = driver.status(7, 0);
    assert_eq!((hr, status), (E_INVALIDARG, 0xDEAD_BEEF));
    assert_eq!(driver.status_raw(7, 1, core::ptr::null_mut()), E_INVALIDARG);
    assert!(fake.calls().is_empty());

    assert_eq!(
        driver.start(7, 4, DIES_SOLO | DIES_NODOWNLOAD, u32::MAX),
        S_OK
    );
    assert_eq!(driver.start(7, 4, DIES_NODOWNLOAD, 3), S_OK);
    assert_eq!(
        fake.take_calls()[1..],
        [
            Call::Start {
                handle: 4,
                iterations: u32::MAX,
                flags: (StartFlags::SOLO | StartFlags::RESTART).bits()
            },
            Call::Start {
                handle: 4,
                iterations: 3,
                flags: StartFlags::RESTART.bits()
            }
        ]
    );
    assert_eq!(driver.release(), 0);
}

#[test]
fn effect_status_reports_playing_for_delayed_playing_and_paused() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    for (state, expected) in [
        (EffectPlaybackState::Downloaded, 0),
        (EffectPlaybackState::Delayed, 1),
        (EffectPlaybackState::Playing, 1),
        (EffectPlaybackState::Paused, 1),
        (EffectPlaybackState::Stopped, 0),
        (EffectPlaybackState::Completed, 0),
    ] {
        fake.lock().status_result = Ok(state);
        assert_eq!(driver.status(7, 2), (S_OK, expected), "{state:?}");
    }
    fake.lock().status_result = Err(ResultCode::NotFound);
    assert_eq!(
        driver.status(7, 2),
        (map_result(ResultCode::NotFound), 0xDEAD_BEEF)
    );
    assert_eq!(driver.release(), 0);
}

// --- Panic policy ----------------------------------------------------------

#[test]
fn a_panic_inside_a_method_is_e_unexpected_and_the_object_stays_usable() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    assert_eq!(counters(), (1, 0));

    fake.lock().panic_on = Some("set_gain");
    assert_eq!(driver.set_gain(7, 10), E_UNEXPECTED);
    // The process is alive, the counters are consistent, and the object (whose
    // mutex the panic poisoned) keeps working.
    assert_eq!(counters(), (1, 0));
    assert_eq!(unload_now(), S_FALSE);
    fake.lock().panic_on = None;
    assert_eq!(driver.set_gain(7, 10), S_OK);

    // A panic during a download leaves the caller's handle untouched.
    fake.lock().panic_on = Some("upsert");
    let mut effect = ConstantEffect::new(1, 1);
    let mut handle = 42;
    assert_eq!(
        driver.download(7, 0, &mut handle, &mut effect.effect, DIEP_ALLPARAMS),
        E_UNEXPECTED
    );
    assert_eq!(handle, 42);

    // A panic in close during DeviceID(0) and during the final Release is
    // contained; the identity is still cleared and the object still freed.
    fake.lock().panic_on = Some("close");
    assert_eq!(driver.close_device(7), S_OK);
    assert_eq!(driver.set_gain(7, 1), E_INVALIDARG);
    assert_eq!(driver.release(), 0);
    assert_eq!(counters(), (0, 0));
    assert_eq!(unload_now(), S_OK);
    assert_eq!(fake.lock().dropped, 1);
}

#[test]
fn a_panic_while_creating_the_backend_is_e_unexpected() {
    let _serial = serial();
    let fake = Fake::new();
    fake.lock().panic_in_create = true;
    let factory = factory_with(&fake);
    let (hr, out) = factory.create_instance(core::ptr::null_mut(), &iid_driver());
    assert_eq!(hr, E_UNEXPECTED);
    assert!(out.is_null());
    // Only the factory is alive (it is counted now); no driver was created.
    assert_eq!(counters(), (1, 0));
    assert_eq!(factory.add_ref(), 2, "the panic left the factory balanced");
    assert_eq!(factory.release_one(), 1);
    assert_eq!(factory.release(), 0);
    assert_eq!(counters(), (0, 0));
    assert_eq!(unload_now(), S_OK);
}

/// A panic in the backend's `close()` during the final `Release` is contained
/// inside the driver's `Drop`: the caller sees a normal `Release`, the backend
/// is still dropped and the object is no longer counted.
#[test]
fn a_panic_in_close_during_final_release_is_contained() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    assert_eq!(driver.set_gain(7, 1), S_OK);
    fake.lock().panic_on = Some("close");
    assert_eq!(driver.release(), 0);
    assert_eq!(counters(), (0, 0));
    assert_eq!(unload_now(), S_OK);
    assert_eq!(fake.lock().dropped, 1);
}

// --- Legacy defects fixed --------------------------------------------------

/// Deliberate difference: `DeviceID(begin = 1)` with a different path while a
/// session is bound closes that session first, so the next call binds the new
/// device. The legacy driver kept talking to the old binding.
#[test]
fn device_id_with_a_new_path_closes_the_old_session() {
    let _serial = serial();
    const OTHER: &str = r"\\?\hid#vid_046d&pid_c29a#other-device";
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    assert_eq!(driver.set_gain(7, 1), S_OK);
    assert_eq!(fake.lock().bound_path.as_deref(), Some(PATH));
    fake.take_calls();

    // Same path again: the session stays open.
    assert_eq!(driver.device_id(7, PATH), S_OK);
    assert!(fake.take_calls().is_empty());
    assert!(fake.lock().connected);

    // A different path closes the old session inside DeviceID, lazily
    // binding the new path on the next call.
    assert_eq!(driver.device_id(8, OTHER), S_OK);
    assert_eq!(fake.take_calls(), vec![Call::Close]);
    assert!(!fake.lock().connected);
    assert_eq!(driver.set_gain(7, 1), E_INVALIDARG, "old identity is gone");
    assert_eq!(driver.set_gain(8, 2), S_OK);
    assert_eq!(
        fake.take_calls(),
        vec![Call::Connect(OTHER.to_owned()), Call::SetGain(2)]
    );
    assert_eq!(fake.lock().closes, 1);

    // A different path while not connected closes nothing.
    assert_eq!(driver.close_device(8), S_OK);
    fake.take_calls();
    assert_eq!(driver.device_id(7, PATH), S_OK);
    assert!(fake.take_calls().is_empty());
    assert_eq!(driver.release(), 0);
    let violations = fake.lock().violations.clone();
    assert!(violations.is_empty(), "{violations:?}");
}

/// Failing calls, rejected queries and panics never leak or drop a
/// reference: after each, AddRef/Release report the same counts as before.
#[test]
fn reference_counts_stay_balanced_after_error_paths() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = driver_with(&fake);
    let balanced = |label: &str| {
        assert_eq!(driver.add_ref(), 2, "{label}");
        assert_eq!(driver.release_one(), 1, "{label}");
    };
    balanced("fresh");
    assert_eq!(driver.set_gain(7, 1), E_INVALIDARG);
    balanced("identity mismatch");
    assert_eq!(
        driver.device_id_raw(7, 1, core::ptr::null_mut()),
        E_INVALIDARG
    );
    balanced("DeviceID without init info");
    assert_eq!(driver.device_id(7, PATH), S_OK);
    fake.lock().connect_result = Err(ResultCode::SessionLost);
    assert_eq!(driver.set_gain(7, 1), DIERR_INPUTLOST);
    balanced("connect failure");
    fake.lock().connect_result = Ok(());
    fake.lock().unit_result = Err(ResultCode::NotFound);
    assert_eq!(driver.stop(7, 1), map_result(ResultCode::NotFound));
    balanced("backend failure");
    fake.lock().panic_on = Some("stop");
    assert_eq!(driver.stop(7, 1), E_UNEXPECTED);
    balanced("panic");
    fake.lock().panic_on = None;
    let (hr, out) = driver.query_interface(&iid_class_factory());
    assert_eq!((hr, out), (E_NOINTERFACE, core::ptr::null_mut()));
    balanced("E_NOINTERFACE");
    assert_eq!(driver.escape(7), DIERR_UNSUPPORTED);
    balanced("Escape");
    assert_eq!(counters(), (1, 0));
    assert_eq!(driver.release(), 0);
    assert_eq!(counters(), (0, 0));
    assert_eq!(unload_now(), S_OK);
}

// --- Concurrency -----------------------------------------------------------

/// The object is registered `Both`: hammer one driver from several threads
/// while another thread repeatedly closes and re-establishes the identity.
/// The backend must never see overlapping calls, nor an operation while
/// disconnected, and every result must be one of the legal outcomes.
#[test]
fn concurrent_calls_are_serialised_and_identity_stays_consistent() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    std::thread::scope(|scope| {
        for worker in 0..6u32 {
            let driver = &driver;
            scope.spawn(move || {
                for i in 0..300u32 {
                    let mut effect = ConstantEffect::new((i % 100) as i32, 1);
                    let mut handle = 0;
                    let results = [
                        driver.set_gain(7, i % 10_001),
                        driver.download(7, 0, &mut handle, &mut effect.effect, DIEP_ALLPARAMS),
                        driver.status(7, 1).0,
                        driver.command(7, DISFFC_STOPALL),
                        driver.start(7, 1, 0, 1 + worker),
                    ];
                    for hr in results {
                        assert!(hr == S_OK || hr == E_INVALIDARG, "{hr:?}");
                    }
                }
            });
        }
        let driver = &driver;
        scope.spawn(move || {
            for _ in 0..200 {
                assert_eq!(driver.close_device(7), S_OK);
                assert_eq!(driver.device_id(7, PATH), S_OK);
            }
        });
    });
    let violations = fake.lock().violations.clone();
    assert!(violations.is_empty(), "{violations:?}");
    assert_eq!(driver.release(), 0);
    assert_eq!(unload_now(), S_OK);
}

#[test]
fn driver_survives_release_from_another_thread() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = bound_driver(&fake);
    assert_eq!(driver.set_gain(7, 1), S_OK);
    let remaining = std::thread::spawn(move || driver.release())
        .join()
        .expect("thread");
    assert_eq!(remaining, 0);
    assert_eq!(fake.lock().closes, 1);
    assert_eq!(unload_now(), S_OK);
}
