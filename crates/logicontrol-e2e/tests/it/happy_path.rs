// SPDX-License-Identifier: GPL-3.0-or-later

//! Scenarios 1 and 2: a game drives each supported wheel through the real
//! provider DLL and the real broker, in native mode and after a
//! compatibility-mode switch. Every report the wheel would receive is
//! asserted, in order, against the protocol encoder and the legacy golden
//! vectors (constant forces with the recorded sign deviation, see
//! `golden_constant_report`).

mod common;

use common::*;
use logicontrol_hid::testing::{
    CalibrationBehavior, FakeCalibrationMonitor, FakeEnumerator, FakeHid, devices,
};
use logicontrol_protocol::{FirmwareSlotOperation, WheelModel};
use std::time::Duration;
use windows::Win32::Devices::HumanInterfaceDevice::DIEP_TYPESPECIFICPARAMS;

/// One native-mode wheel.
fn native_hid(model: WheelModel) -> (FakeHid, String) {
    let device = devices::native(model, "e2e-wheel");
    let path = device.path.clone();
    (
        FakeHid {
            enumerator: FakeEnumerator::with_devices(vec![device]),
            ..FakeHid::new()
        },
        path,
    )
}

/// Bind, download and start a constant force, update its magnitude, stop,
/// destroy and release; returns the write-log index after the attach.
fn play_constant_lifecycle(broker: &TestBroker, dll: &Dll, wheel: &Wheel, path: &str) {
    assert!(eventually(|| broker.host().open_connections() == 0));
    let game = dll.game();
    assert_eq!(game.bind(path), S_OK);
    // The DLL connects lazily: DeviceID alone opens no pipe.
    assert_eq!(broker.host().open_connections(), 0);

    // Download + start: autocenter off, then slot 0 starts at +5000.
    let mark = broker.writes().len();
    let mut effect = Effect::constant(5_000);
    let handle = game.create(&mut effect).expect("download");
    assert_ne!(handle, 0);
    assert_eq!(
        broker.writes().len(),
        mark,
        "a download alone writes nothing"
    );
    assert_eq!(game.start(handle), S_OK);
    let start = wheel.constant(FirmwareSlotOperation::Start, 5_000);
    assert_eq!(
        hex(&start),
        golden_constant_report(wheel.model, "start", 5_000)
    );
    // A positive force turns the wheel right: a byte below 0x80.
    assert!(start[3] < 0x80, "{start:02x?}");
    broker.expect_changes(mark, "start", &[wheel.disable_autocenter(), start.clone()]);
    assert_eq!(game.status(handle), Ok(DIEGES_PLAYING));

    // Magnitude update (type-specific parameters only): slot-0 update.
    let mark = broker.writes().len();
    let mut update = Effect::constant(-5_000);
    let mut same = handle;
    assert_eq!(
        game.download(&mut update, &mut same, DIEP_TYPESPECIFICPARAMS),
        S_OK
    );
    assert_eq!(same, handle);
    let updated = wheel.constant(FirmwareSlotOperation::Update, -5_000);
    assert_eq!(
        hex(&updated),
        golden_constant_report(wheel.model, "update", -5_000)
    );
    assert!(updated[3] > 0x80, "{updated:02x?}");
    broker.expect_changes(mark, "update", std::slice::from_ref(&updated));

    // Stop: slot 0 stopped, idle autocenter restored (strength 0, off).
    let mark = broker.writes().len();
    assert_eq!(game.stop(handle), S_OK);
    let stopped = [
        wheel.slot0_stop(),
        wheel.autocenter(0),
        wheel.disable_autocenter(),
    ];
    broker.expect_changes(mark, "stop", &stopped);
    assert_eq!(game.status(handle), Ok(0));

    // Destroy and release (Goodbye): nothing more reaches the wheel.
    let mark = broker.records().len();
    assert_eq!(game.destroy(handle), S_OK);
    assert_eq!(game.status(handle), Err(DIERR_NOTDOWNLOADED));
    assert_eq!(game.unbind(), S_OK);
    assert_eq!(game.release(), 0);
    broker.wait_no_sessions();
    assert!(
        !broker
            .hid
            .transports
            .log()
            .wait_until(Duration::from_millis(100), |r| r.len() > mark),
        "written after release: {:02x?}",
        &broker.records()[mark..]
    );
    assert!(has_diagnostic(broker.host(), "sessions", "Goodbye"));
}

fn happy_path(model: WheelModel) {
    let _serial = serial();
    let (hid, path) = native_hid(model);
    let broker = Builder::new(hid).start_for_dll();
    broker.wait_ready();
    let wheel = Wheel::new(model);

    // Attach, in the documented order, on the interrupt OUT path only.
    let attach = wheel.attach_sequence(900);
    assert_eq!(broker.writes_to(&path), attach, "attach sequence");
    assert!(
        broker.set_outputs().is_empty(),
        "a native wheel is never mode-switched"
    );
    // Ported from the legacy ManagedPathIntegrationTests: an already-native
    // wheel is not calibration-gated again and is opened exactly once.
    assert_eq!(broker.hid.calibration.call_count(), 0);
    assert_eq!(broker.hid.transports.opened().len(), 1);
    let gm = golden_model(model);
    assert_eq!(hex(&attach[0]), golden_report(&format!("{gm}_stop_all")));
    let range: Vec<String> = wheel.range(900).iter().map(|r| hex(r)).collect();
    assert_eq!(range, golden(&format!("{gm}_range_900")));

    let dll = Dll::load();
    play_constant_lifecycle(&broker, &dll, &wheel, &path);
    dll.unload();
    broker.finish();
}

#[test]
fn driving_force_gt_happy_path() {
    happy_path(WheelModel::DrivingForceGT);
}

#[test]
fn g27_happy_path() {
    happy_path(WheelModel::G27);
}

#[test]
fn g25_happy_path() {
    happy_path(WheelModel::G25);
}

#[test]
fn driving_force_pro_happy_path() {
    happy_path(WheelModel::DrivingForcePro);
}

/// Scenario 2: the wheel powers up in the C294 compatibility presentation
/// with the DFGT revision. Calibration is awaited, the two mode-switch
/// reports go out on the `HidD_SetOutputReport` path with the golden bytes,
/// the native presentation appears (same USB location), is attached, and the
/// game can then bind and play.
fn compatibility_arrival(model: WheelModel) {
    let _serial = serial();
    let compat = devices::compatibility(model, "e2e-compat");
    let native = devices::native(model, "e2e-compat");
    let hid = FakeHid {
        enumerator: FakeEnumerator::with_devices(vec![compat.clone()]),
        calibration: FakeCalibrationMonitor::succeeding(),
        ..FakeHid::new()
    };
    let broker = Builder::new(hid).start_for_dll();
    let wheel = Wheel::new(model);

    // Calibration first, then the switch on SetOutput only.
    let switch: Vec<String> = golden(&format!("{}_mode_switch_reports", golden_model(model)));
    assert!(
        eventually(|| broker.set_outputs().len() == switch.len()),
        "mode switch not sent: {:02x?}",
        broker.records()
    );
    assert_eq!(broker.hid.calibration.call_count(), 1);
    assert_eq!(broker.hid.calibration.devices(), vec![compat.clone()]);
    let sent: Vec<String> = broker.set_outputs().iter().map(|r| hex(r)).collect();
    assert_eq!(sent, switch, "mode-switch reports");
    assert!(
        broker.records().iter().all(|r| r.device_path == compat.path
            && r.path == logicontrol_hid::testing::OutputPath::SetOutput),
        "only the switch goes to the compatibility presentation"
    );
    assert!(!broker.host().device_snapshot().ready);

    // The wheel re-enumerates in native mode.
    broker.hid.enumerator.set_devices(vec![native.clone()]);
    let _ = broker.hid.notifications.trigger();
    let ready = (0..2_000).any(|_| {
        if broker.host().device_snapshot().ready {
            return true;
        }
        broker.advance(logicontrol_common::Micros::from_millis(1));
        let _ = broker.hid.notifications.trigger();
        broker
            .host()
            .wait_for_devices(Duration::from_millis(5), |s| s.ready)
    });
    assert!(
        ready,
        "native presentation not attached: {:?}",
        broker.host().device_snapshot()
    );
    assert_eq!(broker.writes_to(&native.path), wheel.attach_sequence(900));
    assert_eq!(broker.writes_to(&compat.path), Vec::<Vec<u8>>::new());
    let snapshot = broker.host().device_snapshot();
    let selected = snapshot.selected().expect("selected");
    assert_eq!(selected.device_path, native.path);
    assert_eq!(selected.definition.model, model);

    let dll = Dll::load();
    // The compatibility path is not bindable; the native one is.
    {
        let game = dll.game();
        assert_eq!(game.bind(&compat.path), S_OK);
        let mut effect = Effect::constant(5_000);
        assert_eq!(game.create(&mut effect), Err(DIERR_INPUTLOST));
        assert_eq!(game.release(), 0);
    }
    play_constant_lifecycle(&broker, &dll, &wheel, &native.path);
    dll.unload();
    broker.finish();
}

#[test]
fn driving_force_gt_compatibility_mode_arrival() {
    compatibility_arrival(WheelModel::DrivingForceGT);
}

#[test]
fn g27_compatibility_mode_arrival() {
    compatibility_arrival(WheelModel::G27);
}

#[test]
fn g25_compatibility_mode_arrival() {
    compatibility_arrival(WheelModel::G25);
}

#[test]
fn driving_force_pro_compatibility_mode_arrival() {
    compatibility_arrival(WheelModel::DrivingForcePro);
}

/// An unknown C294 revision is never written to (no calibration, no
/// transport, no report) and the game's bind is refused.
#[test]
fn unknown_compatibility_revision_is_read_only_and_refuses_the_game() {
    let _serial = serial();
    let unknown = devices::unknown_compatibility("e2e-unknown");
    let hid = FakeHid {
        enumerator: FakeEnumerator::with_devices(vec![unknown.clone()]),
        calibration: FakeCalibrationMonitor::with_default(CalibrationBehavior::Fail(
            logicontrol_hid::HidError::Timeout,
        )),
        ..FakeHid::new()
    };
    let broker = Builder::new(hid).start_for_dll();
    assert!(eventually(|| has_diagnostic(
        broker.host(),
        "devices",
        "unknown-c294-revision"
    ) || broker
        .host()
        .diagnostics()
        .iter()
        .any(|e| e.message.contains("unknown-c294-revision"))));
    // Rescans do not change that.
    for _ in 0..3 {
        let _ = broker.hid.notifications.trigger();
        broker.advance(logicontrol_common::Micros::from_millis(10));
    }

    let dll = Dll::load();
    let game = dll.game();
    assert_eq!(game.bind(&unknown.path), S_OK);
    let mut effect = Effect::constant(5_000);
    // BindDevice is refused (DeviceNotReady), which the game sees as input lost.
    assert_eq!(game.create(&mut effect), Err(DIERR_INPUTLOST));
    assert_eq!(game.set_gain(5_000), DIERR_INPUTLOST);
    assert_eq!(game.release(), 0);
    dll.unload();

    assert!(!broker.host().device_snapshot().ready);
    assert_eq!(
        broker.hid.calibration.call_count(),
        0,
        "calibration is a read, but not even that"
    );
    assert!(
        broker.hid.transports.opened().is_empty(),
        "never opened for output"
    );
    assert!(
        broker.records().is_empty(),
        "never written: {:02x?}",
        broker.records()
    );
    broker.finish();
}
