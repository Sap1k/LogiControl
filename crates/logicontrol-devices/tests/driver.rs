// SPDX-License-Identifier: GPL-3.0-or-later

//! Wiring tests for the threaded driver and `DeviceManagerHandle`, on a
//! `ManualClock` with the HID fakes. Real-time waits are bounded and only
//! cover thread hand-off.

mod common;

use common::*;
use logicontrol_common::{ConfigurationId, DeviceId, ManualClock, Micros};
use logicontrol_devices::SelectError;
use logicontrol_hid::testing::{FakeCalibrationMonitor, FakeEnumerator, OutputPath, devices};
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::{DeviceLifecycleState, RuntimeSettings, WheelModel};
use std::time::Duration;
use uuid::Uuid;

#[test]
fn native_wheel_is_initialised_in_order_and_shutdown_writes_stop_all_last() {
    let native = devices::native(WheelModel::DrivingForceGT, "w");
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![native.clone()]));
    let clock = ManualClock::new(Micros::ZERO);
    let handle = fixture.spawn(test_options(), &clock);

    assert!(wait_until(&handle, |s| s.ready));
    assert!(handle.can_bind(&native.path.to_uppercase()));
    assert!(!handle.can_bind("other"));
    let records = fixture.factory.log().for_device(&native.path);
    let summary: Vec<(OutputPath, Vec<u8>)> =
        records.into_iter().map(|r| (r.path, r.report)).collect();
    assert_eq!(
        summary,
        vec![
            (OutputPath::Write, vec![0, 0xF3, 0, 0, 0, 0, 0, 0]),
            (OutputPath::Write, vec![0, 0xF5, 0, 0, 0, 0, 0, 0]),
            (OutputPath::Write, vec![0, 0xF8, 0x81, 0x84, 0x03, 0, 0, 0]),
            (OutputPath::Write, vec![0, 0xFE, 0x0D, 0, 0, 0, 0, 0]),
            (OutputPath::Write, vec![0, 0xF5, 0, 0, 0, 0, 0, 0]),
        ]
    );
    assert!(fixture.link.events().contains(&LinkEvent::Ready(true)));

    handle.shutdown();
    assert!(!handle.is_running());
    assert_eq!(
        fixture.writes(&native.path).last(),
        Some(&STOP_ALL.to_vec())
    );
    assert_eq!(fixture.factory.live_count(), 0);
    assert!(fixture.link.events().contains(&LinkEvent::Ready(false)));
    assert_eq!(
        handle.snapshot().lifecycle_reason.to_string(),
        "broker-shutdown"
    );
    handle.shutdown(); // idempotent
}

#[test]
fn compatibility_wheel_is_switched_only_with_set_output_reports() {
    for model in WheelModel::ALL {
        let compat = devices::compatibility(model, "w");
        let native = devices::native(model, "w");
        let fixture = Fixture::new(FakeEnumerator::with_devices(vec![compat.clone()]));
        let next = native.clone();
        // The wheel re-enumerates as native after calibration (the fake
        // cannot hook the final switch step, so the enumerator flips early;
        // the switch still goes to the compatibility presentation).
        let calibration_hook_target = fixture.enumerator.clone();
        fixture
            .calibration
            .set_on_success(move || calibration_hook_target.set_devices(vec![next.clone()]));
        let clock = ManualClock::new(Micros::ZERO);
        let handle = fixture.spawn(test_options(), &clock);

        assert!(drive_until(&handle, &clock, |s| s.ready), "{model:?}");
        let records = fixture.factory.log().records();
        let switch: Vec<_> = records
            .iter()
            .filter(|r| r.device_path == compat.path)
            .collect();
        assert!(switch.iter().all(|r| r.path == OutputPath::SetOutput));
        let expected = match model {
            WheelModel::DrivingForceGT => vec![
                vec![0, 0xF8, 0x0A, 0, 0, 0, 0, 0],
                vec![0, 0xF8, 0x09, 3, 1, 0, 0, 0],
            ],
            WheelModel::G27 => vec![
                vec![0, 0xF8, 0x0A, 0, 0, 0, 0, 0],
                vec![0, 0xF8, 0x09, 4, 1, 0, 0, 0],
            ],
            WheelModel::G25 => vec![vec![0, 0xF8, 0x10, 0, 0, 0, 0, 0]],
            WheelModel::DrivingForcePro => vec![vec![0, 0xF8, 0x01, 0, 0, 0, 0, 0]],
        };
        assert_eq!(
            switch.iter().map(|r| r.report.clone()).collect::<Vec<_>>(),
            expected
        );
        let last_switch = switch.last().map_or(0, |r| r.index);
        assert!(
            records
                .iter()
                .filter(|r| r.device_path == native.path)
                .all(|r| r.path == OutputPath::Write && r.index > last_switch)
        );
        handle.shutdown();
        assert_eq!(fixture.factory.live_count(), 0);
    }
}

#[test]
fn output_fault_from_the_pump_faults_and_recovers_after_the_debounce() {
    let native = devices::native(WheelModel::G27, "w");
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![native.clone()]));
    let clock = ManualClock::new(Micros::ZERO);
    let handle = fixture.spawn(test_options(), &clock);
    assert!(wait_until(&handle, |s| s.ready));

    let narrow = RuntimeSettings {
        range_degrees: 540,
        ..RuntimeSettings::DEFAULT
    };
    assert_eq!(handle.set_settings(narrow), Ok(()));
    // The pump fails; the link reports it through the handle.
    assert!(fixture.link.inject_pump_fault().is_some());
    assert!(wait_until(&handle, |s| s.lifecycle_reason.to_string()
        == "continuous-output-fault"));
    assert_eq!(
        handle.snapshot().lifecycle_state,
        DeviceLifecycleState::Faulted
    );

    assert!(drive_until(&handle, &clock, |s| s.ready));
    assert_eq!(fixture.factory.opened().len(), 2);
    assert_eq!(fixture.link.settings().range_degrees, 540);
    handle.shutdown();
}

#[test]
fn notifications_cause_a_debounced_rescan() {
    let native = devices::native(WheelModel::G25, "w");
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![native.clone()]));
    let clock = ManualClock::new(Micros::ZERO);
    let handle = fixture.spawn(test_options(), &clock);
    assert!(wait_until(&handle, |s| s.ready));
    let calls = fixture.enumerator.call_count();

    fixture.enumerator.set_devices(vec![]);
    for _ in 0..50 {
        if fixture.notifications.trigger() > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(drive_until(&handle, &clock, |s| s.lifecycle_state
        == DeviceLifecycleState::Absent));
    assert!(fixture.enumerator.call_count() > calls);
    assert_eq!(
        fixture.writes(&native.path).last(),
        Some(&STOP_ALL.to_vec())
    );
    handle.shutdown();
}

#[test]
fn shutdown_cancels_a_blocked_calibration() {
    let compat = devices::compatibility(WheelModel::DrivingForcePro, "w");
    let mut fixture = Fixture::new(FakeEnumerator::with_devices(vec![compat]));
    fixture.calibration = FakeCalibrationMonitor::blocking();
    let clock = ManualClock::new(Micros::ZERO);
    let handle = fixture.spawn(test_options(), &clock);
    assert!(fixture.calibration.wait_blocked(Duration::from_secs(10)));

    handle.shutdown();

    assert!(!handle.is_running());
    assert!(fixture.factory.opened().is_empty());
    assert_eq!(
        handle.select(DeviceId::AUTOMATIC),
        Err(SelectError::ShutDown)
    );
}

#[test]
fn requests_are_answered_and_revisions_advance() {
    let native = devices::native(WheelModel::DrivingForcePro, "w");
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![native]));
    let clock = ManualClock::new(Micros::ZERO);
    let handle = fixture.spawn(test_options(), &clock);
    assert!(wait_until(&handle, |s| s.ready));
    let revision = handle.revision();
    assert!(revision > 1);
    assert_eq!(handle.snapshot().revision, revision);

    assert_eq!(handle.select(DeviceId(77)), Err(SelectError::UnknownDevice));
    let id = handle.snapshot().candidates[0].device_id;
    assert_eq!(handle.select(id), Ok(()));
    assert!(!handle.snapshot().automatic_selection);
    let wide = RuntimeSettings {
        range_degrees: 540,
        ..RuntimeSettings::DEFAULT
    };
    assert_eq!(handle.set_settings(wide), Err(ResultCode::InvalidArgument));
    let invalid = RuntimeSettings {
        master_gain: 20_000,
        ..RuntimeSettings::DEFAULT
    };
    assert_eq!(
        handle.set_settings(invalid),
        Err(ResultCode::InvalidArgument)
    );
    assert_eq!(
        handle.remove_configuration(handle.snapshot().candidates[0].configuration_id),
        Err(ResultCode::InvalidArgument),
        "present wheel"
    );
    assert_eq!(
        handle.remove_configuration(ConfigurationId(Uuid::from_u128(42))),
        Ok(()),
        "a saved wheel never seen this session is removed from the store"
    );
    handle.request_rescan();
    assert!(handle.wait_for_change(0, Duration::ZERO) >= revision);
    handle.shutdown();
}
