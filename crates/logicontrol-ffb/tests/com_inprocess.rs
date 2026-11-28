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
use logicontrol_protocol::ipc::{ResultCode, start_flags};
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
use windows::core::{GUID, PWSTR};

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
            flags: start_flags::RESTART,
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

    // The real export, with the default ("not connected") backend.
    let mut object = core::ptr::null_mut();
    // SAFETY: valid GUIDs and out slot.
    let hr = unsafe { DllGetClassObject(&CLSID, &iid_class_factory(), &mut object) };
    assert_eq!(hr, S_OK);
    let factory = common::Factory(object);
    // Class factories do not hold the DLL (legacy behaviour).
    assert_eq!(unload_now(), S_OK);

    assert_eq!(factory.lock_server(true), S_OK);
    assert_eq!(unload_now(), S_FALSE);
    assert_eq!(factory.lock_server(true), S_OK);
    assert_eq!(factory.lock_server(false), S_OK);
    assert_eq!(unload_now(), S_FALSE);
    assert_eq!(factory.lock_server(false), S_OK);
    assert_eq!(unload_now(), S_OK);

    let first = factory.create_driver();
    let second = factory.create_driver();
    assert_eq!(counters(), (2, 0));
    assert_eq!(unload_now(), S_FALSE);
    assert_eq!(factory.release(), 0);
    assert_eq!(unload_now(), S_FALSE, "drivers outlive the factory");

    assert_eq!(first.add_ref(), 2);
    assert_eq!(first.release_one(), 1);
    assert_eq!(first.release(), 0);
    assert_eq!(unload_now(), S_FALSE);
    assert_eq!(second.release(), 0);
    assert_eq!(counters(), (0, 0));
    assert_eq!(unload_now(), S_OK);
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

    // The factory answers IUnknown and IClassFactory only.
    let mut object = poison::<c_void>();
    assert_eq!(
        get_class_object(&CLSID, &iid_driver(), &mut object),
        E_NOINTERFACE
    );
    assert!(object.is_null());
    let fake = Fake::new();
    let factory = factory_with(&fake);
    let (hr, unknown_ptr) = factory.query_interface(&com::IID_IUNKNOWN);
    assert_eq!(hr, S_OK);
    assert_eq!(unknown_ptr, factory.0);
    assert_eq!(factory.release_one(), 1);
    for iid in foreign_iids() {
        let (hr, out) = factory.query_interface(&iid);
        assert_eq!(hr, E_NOINTERFACE, "{iid:?}");
        assert!(out.is_null());
    }
    // QueryInterface with a null out pointer.
    // SAFETY: live factory; null out pointer is part of the contract.
    let hr = unsafe {
        (factory.unknown().QueryInterface)(factory.0, &com::IID_IUNKNOWN, core::ptr::null_mut())
    };
    assert_eq!(hr, E_POINTER);

    // Aggregation is refused and creates nothing.
    let (hr, out) = factory.create_instance(poison(), &iid_driver());
    assert_eq!(hr, CLASS_E_NOAGGREGATION);
    assert!(out.is_null());
    // An unsupported interface destroys the new object again.
    let (hr, out) = factory.create_instance(core::ptr::null_mut(), &iid_class_factory());
    assert_eq!(hr, E_NOINTERFACE);
    assert!(out.is_null());
    assert_eq!(counters(), (0, 0));
    let (dropped, created) = {
        let state = fake.lock();
        (state.dropped, state.created)
    };
    assert_eq!(dropped, created);
    // IUnknown is a valid CreateInstance interface.
    let (hr, out) = factory.create_instance(core::ptr::null_mut(), &com::IID_IUNKNOWN);
    assert_eq!(hr, S_OK);
    assert_eq!(Driver(out).release(), 0);
    assert_eq!(factory.release(), 0);
    assert_eq!(unload_now(), S_OK);
}

/// Interfaces `windows`' `#[implement]` would have answered but the legacy
/// provider (and this one) does not.
fn foreign_iids() -> [GUID; 5] {
    [
        GUID::from_u128(0xaf86e2e0_b12d_4c6a_9c5a_d7aa65101e90), // IInspectable
        GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90), // IAgileObject
        GUID::from_u128(0x00000003_0000_0000_c000_000000000046), // IMarshal
        GUID::from_u128(0x00000038_0000_0000_c000_000000000046), // IWeakReferenceSource
        GUID::from_u128(0xae49a2b8_e1bc_4c2f_9b86_fcbf0f0a6b6d), // arbitrary
    ]
}

#[test]
fn driver_query_interface_answers_only_iunknown_and_its_interface() {
    let _serial = serial();
    let fake = Fake::new();
    let driver = driver_with(&fake);
    for iid in [com::IID_IUNKNOWN, iid_driver()] {
        let (hr, out) = driver.query_interface(&iid);
        assert_eq!(hr, S_OK);
        assert_eq!(out, driver.0);
        assert_eq!(driver.release_one(), 1);
    }
    for iid in foreign_iids().into_iter().chain([iid_class_factory()]) {
        let (hr, out) = driver.query_interface(&iid);
        assert_eq!(hr, E_NOINTERFACE, "{iid:?}");
        assert!(out.is_null());
    }
    // SAFETY: live driver; null pointers are part of the contract.
    unsafe {
        let qi = driver.vtbl().base__.QueryInterface;
        assert_eq!(
            qi(driver.0, &iid_driver(), core::ptr::null_mut()),
            E_POINTER
        );
        let mut out = poison::<c_void>();
        assert_eq!(qi(driver.0, core::ptr::null(), &mut out), E_POINTER);
        assert!(out.is_null());
    }
    assert_eq!(driver.release(), 0);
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
        let code = ResultCode::from_i32(value).expect("code");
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
            flags: start_flags::RESTART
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
                flags: start_flags::SOLO | start_flags::RESTART
            },
            Call::Start {
                handle: 4,
                iterations: 3,
                flags: start_flags::RESTART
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
    assert_eq!(counters(), (0, 0));
    assert_eq!(factory.release(), 0);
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
