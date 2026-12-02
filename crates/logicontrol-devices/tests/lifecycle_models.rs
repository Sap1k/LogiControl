// SPDX-License-Identifier: GPL-3.0-or-later

//! State-machine tests demanded by AGENTS.md (arrival, duplicate
//! notifications, timeout, removal, recovery) for each wheel model, plus the
//! failure paths and the deliberate fixes. Deterministic: InlineDriver on
//! manual time with the HID fakes.

mod common;

use common::*;
use logicontrol_common::Micros;
use logicontrol_devices::{DeviceEvent, DeviceOptions, SelectResult};
use logicontrol_hid::HidError;
use logicontrol_hid::testing::{
    CalibrationBehavior, DEFAULT_OBSERVATION, FakeCalibrationMonitor, FakeEnumerator, devices,
};
use logicontrol_protocol::{DeviceLifecycleState, LifecycleReason, RuntimeSettings, WheelModel};

/// Golden mode-switch reports from `fixtures/legacy/golden_reports.json`.
fn golden_switch(model: WheelModel) -> Vec<Vec<u8>> {
    let name = match model {
        WheelModel::DrivingForceGT => "driving_force_g_t_mode_switch_reports",
        WheelModel::G27 => "g27_mode_switch_reports",
        WheelModel::G25 => "g25_mode_switch_reports",
        WheelModel::DrivingForcePro => "driving_force_pro_mode_switch_reports",
    };
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/legacy/golden_reports.json"
    ))
    .expect("golden fixture");
    let json: serde_json::Value = serde_json::from_str(&text).expect("valid json");
    let vector = json["vectors"]
        .as_array()
        .and_then(|v| v.iter().find(|v| v["name"] == name))
        .expect("vector present");
    vector["bytes"]
        .as_array()
        .expect("bytes")
        .iter()
        .map(|hex| {
            let hex = hex.as_str().expect("hex string");
            (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex"))
                .collect()
        })
        .collect()
}

/// The expected native initialisation for default settings.
fn expected_init(model: WheelModel) -> Vec<Vec<u8>> {
    let mut reports = vec![STOP_ALL.to_vec(), DISABLE_AUTOCENTER.to_vec()];
    if model == WheelModel::DrivingForcePro {
        reports.push(vec![0, 0xF8, 0x03, 0, 0, 0, 0, 0]);
        reports.push(vec![0, 0x81, 0x0B, 0, 0, 0, 0, 0]);
    } else {
        reports.push(vec![0, 0xF8, 0x81, 0x84, 0x03, 0, 0, 0]);
    }
    reports.push(vec![0, 0xFE, 0x0D, 0, 0, 0, 0, 0]);
    reports.push(DISABLE_AUTOCENTER.to_vec()); // ready barrier, written by the link
    reports
}

#[test]
fn arrival_switch_and_attach_for_every_model() {
    for model in WheelModel::ALL {
        let compat = devices::compatibility(model, "w");
        let native = devices::native(model, "w");
        let fixture = Fixture::sequence(vec![vec![compat.clone()], vec![native.clone()]]);
        let mut driver = fixture.inline();

        driver.scan_once();

        let snap = driver.snapshot();
        assert_eq!(
            snap.lifecycle_state,
            DeviceLifecycleState::Attached,
            "{model:?}"
        );
        assert_eq!(snap.candidates[0].presented_product_id, native.product_id);
        assert_eq!(
            fixture.set_reports(&compat.path),
            golden_switch(model),
            "{model:?}"
        );
        assert!(
            fixture.writes(&compat.path).is_empty(),
            "{model:?}: no WriteFile to C294"
        );
        assert!(fixture.set_reports(&native.path).is_empty());
        assert_eq!(
            fixture.writes(&native.path),
            expected_init(model),
            "{model:?}"
        );
        assert_eq!(fixture.calibration.call_count(), 1);
    }
}

#[test]
fn duplicate_notifications_cause_one_debounced_scan_and_no_reopen() {
    for model in WheelModel::ALL {
        let native = devices::native(model, "w");
        let fixture = Fixture::new(FakeEnumerator::with_devices(vec![native.clone()]));
        let mut driver = fixture.inline();
        driver.scan_once();
        let calls = fixture.enumerator.call_count();

        for _ in 0..5 {
            driver.send(DeviceEvent::Rescan);
        }
        assert_eq!(fixture.enumerator.call_count(), calls, "debounced");
        driver.advance(Micros::from_millis(1));

        assert_eq!(fixture.enumerator.call_count(), calls + 1, "{model:?}");
        assert_eq!(fixture.factory.opened().len(), 1);
        assert!(driver.snapshot().ready);
    }
}

#[test]
fn calibration_timeout_waits_for_power_and_retries_exactly_once() {
    for model in WheelModel::ALL {
        let compat = devices::compatibility(model, "w");
        let native = devices::native(model, "w");
        let mut fixture = Fixture::new(FakeEnumerator::with_devices(vec![compat.clone()]));
        fixture.calibration = FakeCalibrationMonitor::timeout_then_success();
        let enumerator = fixture.enumerator.clone();
        let next = native.clone();
        fixture
            .calibration
            .set_on_success(move || enumerator.set_devices(vec![next.clone()]));
        let mut driver = fixture.inline_with(DeviceOptions::DEFAULT);

        driver.scan_once();
        assert_eq!(
            driver.snapshot().lifecycle_state,
            DeviceLifecycleState::WaitingForPower
        );
        // A notification before the retry time does not calibrate early.
        driver.send(DeviceEvent::Rescan);
        driver.advance(Micros::from_millis(200));
        assert_eq!(fixture.calibration.call_count(), 1);
        driver.advance(Micros::from_millis(800));
        driver.settle();

        assert_eq!(fixture.calibration.call_count(), 2, "{model:?}");
        assert_eq!(
            driver.snapshot().lifecycle_state,
            DeviceLifecycleState::Attached
        );
        assert_eq!(fixture.set_reports(&compat.path), golden_switch(model));
    }
}

#[test]
fn native_mode_timeout_faults_and_never_switches_twice() {
    for model in WheelModel::ALL {
        let compat = devices::compatibility(model, "w");
        let fixture = Fixture::new(FakeEnumerator::with_devices(vec![compat.clone()]));
        let mut driver = fixture.inline_with(DeviceOptions::DEFAULT);

        driver.scan_once();

        assert_eq!(
            driver.snapshot().lifecycle_state,
            DeviceLifecycleState::Faulted
        );
        assert_eq!(
            driver.snapshot().lifecycle_reason,
            LifecycleReason::NativeModeTimeout
        );
        assert!(driver.now() >= Micros::from_secs(10));
        let sent = fixture.set_reports(&compat.path).len();
        driver.scan_once();
        driver.scan_once();
        assert_eq!(fixture.set_reports(&compat.path).len(), sent, "{model:?}");
        assert_eq!(fixture.calibration.call_count(), 1);
    }
}

#[test]
fn removal_while_attached_resets_effects_and_recovery_reattaches() {
    for model in WheelModel::ALL {
        let native = devices::native(model, "w");
        let fixture = Fixture::new(FakeEnumerator::with_devices(vec![native.clone()]));
        let mut driver = fixture.inline();
        driver.scan_once();
        assert!(driver.snapshot().ready);

        fixture.enumerator.set_devices(vec![]);
        driver.send(DeviceEvent::Rescan);
        driver.advance(Micros::from_millis(1));

        assert_eq!(
            driver.snapshot().lifecycle_state,
            DeviceLifecycleState::Absent
        );
        assert_eq!(
            driver.snapshot().lifecycle_reason,
            LifecycleReason::NoSupportedWheel
        );
        assert_eq!(
            fixture.writes(&native.path).last(),
            Some(&STOP_ALL.to_vec())
        );
        assert!(fixture.link.events().contains(&LinkEvent::DeviceRemoved));
        assert_eq!(fixture.factory.live_count(), 0);

        fixture.enumerator.set_devices(vec![native.clone()]);
        driver.send(DeviceEvent::Rescan);
        driver.advance(Micros::from_millis(1));
        assert!(driver.snapshot().ready, "{model:?}");
        assert_eq!(fixture.factory.opened().len(), 2);
    }
}

#[test]
fn removal_mid_transition_while_awaiting_native_mode() {
    let compat = devices::compatibility(WheelModel::G27, "w");
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![compat.clone()]));
    let mut driver = fixture.inline_with(DeviceOptions::DEFAULT);
    driver.send(DeviceEvent::ScanNow);
    assert_eq!(
        driver.snapshot().lifecycle_state,
        DeviceLifecycleState::AwaitingNativeMode
    );
    assert_eq!(
        driver.snapshot().lifecycle_reason.to_string(),
        "waiting-for-C29B"
    );
    // The wheel is unplugged during re-enumeration: nothing correlates.
    fixture.enumerator.set_devices(vec![]);
    driver.settle();
    assert_eq!(
        driver.snapshot().lifecycle_reason,
        LifecycleReason::NativeModeTimeout
    );
    driver.scan_once();
    assert_eq!(
        driver.snapshot().lifecycle_state,
        DeviceLifecycleState::Absent
    );
    // Re-plugging starts a fresh attempt.
    fixture.enumerator.set_devices(vec![compat.clone()]);
    driver.send(DeviceEvent::ScanNow);
    assert_eq!(fixture.set_reports(&compat.path).len(), 4);
}

#[test]
fn calibration_failure_faults_without_reports() {
    let compat = devices::compatibility(WheelModel::DrivingForceGT, "w");
    let mut fixture = Fixture::new(FakeEnumerator::with_devices(vec![compat]));
    fixture.calibration = FakeCalibrationMonitor::failing(HidError::NotConnected);
    let mut driver = fixture.inline();
    driver.scan_once();
    assert_eq!(
        driver.snapshot().lifecycle_state,
        DeviceLifecycleState::Faulted
    );
    assert_eq!(
        driver.snapshot().lifecycle_reason.to_string(),
        "power-on-calibration-failed:NotConnected"
    );
    driver.scan_once();
    assert_eq!(
        fixture.calibration.call_count(),
        1,
        "suppressed until removal"
    );
    assert!(fixture.factory.log().is_empty());
}

#[test]
fn mode_switch_errors_are_tolerated_only_where_a_detach_is_expected() {
    // Device gone on the final (detach-expected) step: success.
    let compat = devices::compatibility(WheelModel::DrivingForceGT, "w");
    let native = devices::native(WheelModel::DrivingForceGT, "w");
    let fixture = Fixture::sequence(vec![vec![compat.clone()], vec![native]]);
    let control = fixture.factory.control(&compat.path);
    control.push_result(logicontrol_hid::testing::OutputPath::SetOutput, Ok(()));
    control.fail_next_set_output(HidError::NotConnected);
    let mut driver = fixture.inline();
    driver.scan_once();
    assert_eq!(
        driver.snapshot().lifecycle_state,
        DeviceLifecycleState::Attached
    );

    // Device gone on the first step: a failure, and the attempt stays committed.
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![compat.clone()]));
    fixture
        .factory
        .control(&compat.path)
        .fail_next_set_output(HidError::NotConnected);
    let mut driver = fixture.inline();
    driver.scan_once();
    assert_eq!(
        driver.snapshot().lifecycle_state,
        DeviceLifecycleState::Faulted
    );
    assert_eq!(
        driver.snapshot().lifecycle_reason.to_string(),
        "mode-switch-failed:NotConnected"
    );
    driver.scan_once();
    assert_eq!(fixture.factory.control(&compat.path).set_output_count(), 1);
}

#[test]
fn ambiguous_native_correlation_faults() {
    let compat = devices::compatibility(WheelModel::DrivingForceGT, "w");
    let native_a = devices::native(WheelModel::DrivingForceGT, "w");
    let mut native_b = devices::native(WheelModel::DrivingForceGT, "x");
    native_b.location_paths = native_a.location_paths.clone();
    let fixture = Fixture::sequence(vec![vec![compat], vec![native_a, native_b]]);
    let mut driver = fixture.inline();
    driver.scan_once();
    assert_eq!(
        driver.snapshot().lifecycle_reason,
        LifecycleReason::AmbiguousNativeCorrelation
    );
    assert_eq!(
        fixture.factory.opened().len(),
        1,
        "only the switch transport"
    );
}

#[test]
fn output_report_length_mismatch_faults_without_writing() {
    let compat = devices::wheel(WheelModel::G25, devices::Presentation::Compatibility, "w")
        .report_lengths(8, 9, 9)
        .build();
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![compat]));
    let mut driver = fixture.inline();
    driver.scan_once();
    assert_eq!(
        driver.snapshot().lifecycle_reason,
        LifecycleReason::UnexpectedPresentationLength
    );
    assert_eq!(fixture.calibration.call_count(), 0);
    assert!(fixture.factory.opened().is_empty());

    let native = devices::wheel(WheelModel::G25, devices::Presentation::Native, "w")
        .report_lengths(9, 16, 9)
        .build();
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![native]));
    let mut driver = fixture.inline();
    driver.scan_once();
    assert_eq!(
        driver.snapshot().lifecycle_state,
        DeviceLifecycleState::Faulted
    );
    assert_eq!(
        driver.snapshot().lifecycle_reason,
        LifecycleReason::UnexpectedNativeLength
    );
    assert!(fixture.factory.opened().is_empty());
}

#[test]
fn remembered_unsupported_range_faults_before_opening() {
    let dfp = devices::native(WheelModel::DrivingForcePro, "w");
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![dfp]));
    fixture.resolver.set_default(
        WheelModel::DrivingForcePro,
        RuntimeSettings {
            range_degrees: 540,
            ..RuntimeSettings::DEFAULT
        },
    );
    let mut driver = fixture.inline();
    driver.scan_once();
    assert_eq!(
        driver.snapshot().lifecycle_state,
        DeviceLifecycleState::Faulted
    );
    assert_eq!(
        driver.snapshot().lifecycle_reason,
        LifecycleReason::RememberedRangeUnsupported
    );
    assert!(fixture.factory.opened().is_empty());
}

#[test]
fn remembered_settings_are_reapplied_on_reattach() {
    let native = devices::native(WheelModel::G27, "w");
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![native.clone()]));
    let mut driver = fixture.inline();
    driver.scan_once();
    let narrow = RuntimeSettings {
        range_degrees: 540,
        idle_autocenter: 2_000,
        ..RuntimeSettings::DEFAULT
    };
    assert_eq!(driver.set_settings(narrow), Ok(()));
    fixture.enumerator.set_devices(vec![]);
    driver.scan_once();
    fixture.enumerator.set_devices(vec![native.clone()]);
    driver.scan_once();
    let writes = fixture.writes(&native.path);
    // Second initialisation: StopAll, F5, range 540, autocenter 2000, enable.
    let tail = &writes[writes.len() - 5..];
    assert_eq!(tail[0], STOP_ALL.to_vec());
    assert_eq!(tail[2], vec![0, 0xF8, 0x81, 0x1C, 0x02, 0, 0, 0]);
    assert_eq!(tail[3][1..3], [0xFE, 0x0D]);
    assert_eq!(tail[4], vec![0, 0x14, 0, 0, 0, 0, 0, 0]);
    assert_eq!(fixture.link.settings(), narrow);
}

#[test]
fn output_fault_faults_then_recovers_on_rescan() {
    let native = devices::native(WheelModel::DrivingForceGT, "w");
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![native.clone()]));
    let mut driver = fixture.inline();
    driver.scan_once();
    let narrow = RuntimeSettings {
        range_degrees: 540,
        ..RuntimeSettings::DEFAULT
    };
    assert_eq!(driver.set_settings(narrow), Ok(()));
    let fault = fixture.link.inject_pump_fault().expect("attached");
    let writes_before = fixture.writes(&native.path).len();

    driver.report_output_fault(fault);

    assert_eq!(
        driver.snapshot().lifecycle_state,
        DeviceLifecycleState::Faulted
    );
    assert_eq!(
        driver.snapshot().lifecycle_reason,
        LifecycleReason::OutputFault
    );
    assert!(!driver.snapshot().ready);
    assert_eq!(
        fixture.writes(&native.path).len(),
        writes_before,
        "no StopAll to a failed transport"
    );
    assert!(fixture.link.events().contains(&LinkEvent::DeviceRemoved));
    driver.advance(Micros::from_millis(1));
    driver.settle();
    assert!(driver.snapshot().ready);
    assert_eq!(fixture.factory.opened().len(), 2);
    // The settings in effect at the fault were remembered and re-applied.
    assert_eq!(fixture.link.settings().range_degrees, 540);
}

#[test]
fn enumeration_errors_do_not_stop_device_management() {
    let native = devices::native(WheelModel::G25, "w");
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![native]));
    fixture.enumerator.fail_next(HidError::AccessDenied);
    let mut driver = fixture.inline();
    driver.scan_once();
    assert_eq!(
        driver.snapshot().lifecycle_state,
        DeviceLifecycleState::Absent
    );
    driver.scan_once();
    assert!(driver.snapshot().ready);
}

#[test]
fn reselecting_after_a_superseded_calibration_calibrates_again() {
    // Deliberate fix: the legacy manager left the attempt "Calibrating" and
    // never calibrated this wheel again until it was unplugged.
    let compat = devices::compatibility(WheelModel::DrivingForceGT, "a");
    let g27 = devices::native(WheelModel::G27, "b");
    let mut g27 = g27;
    g27.location_paths = vec!["OTHER".into()];
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![compat.clone(), g27]));
    let mut driver = fixture.inline();
    driver.scan_once();
    let dfgt = id_of(driver.snapshot(), WheelModel::DrivingForceGT);
    let g27_id = id_of(driver.snapshot(), WheelModel::G27);
    driver.set_hold(true);
    driver.start_select(Some(dfgt));
    driver.run_next(); // scan
    assert!(matches!(
        driver.held().next(),
        Some(logicontrol_devices::DeviceAction::Calibrate { .. })
    ));
    driver.start_select(Some(g27_id));
    driver.complete_next(|action| DeviceEvent::CalibrationDone {
        op: action.operation().expect("operation"),
        result: Err(HidError::Cancelled),
    });
    driver.set_hold(false);
    driver.settle();
    assert!(driver.snapshot().ready);
    assert_eq!(fixture.calibration.call_count(), 0);

    fixture
        .calibration
        .set_default(CalibrationBehavior::Succeed(DEFAULT_OBSERVATION));
    assert_eq!(driver.select(Some(dfgt)), Some(SelectResult::Applied));
    assert_eq!(fixture.calibration.call_count(), 1);
}

#[test]
fn shutdown_from_attached_writes_stop_all_last_and_closes_everything() {
    let native = devices::native(WheelModel::DrivingForceGT, "w");
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![native.clone()]));
    let mut driver = fixture.inline();
    driver.scan_once();
    assert!(driver.shutdown());
    assert_eq!(
        fixture.writes(&native.path).last(),
        Some(&STOP_ALL.to_vec())
    );
    assert_eq!(fixture.factory.live_count(), 0);
    assert_eq!(
        driver.snapshot().lifecycle_reason,
        LifecycleReason::Shutdown
    );
    assert!(fixture.link.attached().is_none());
}

#[test]
fn shutdown_from_every_transition_step_leaves_nothing_open() {
    // Hold operations, stop after N operations, then shut down.
    for steps in 0..12 {
        let compat = devices::compatibility(WheelModel::G27, "w");
        let native = devices::native(WheelModel::G27, "w");
        let fixture = Fixture::sequence(vec![vec![compat.clone()], vec![native.clone()]]);
        let mut driver = fixture.inline();
        driver.set_hold(true);
        driver.send(DeviceEvent::ScanNow);
        for _ in 0..steps {
            if !driver.run_next() {
                driver.advance(Micros::from_millis(1));
            }
        }
        driver.set_hold(false);
        assert!(driver.shutdown(), "step {steps}");
        assert_eq!(fixture.factory.live_count(), 0, "step {steps}");
        assert!(fixture.link.attached().is_none(), "step {steps}");
        if let Some(last) = fixture.writes(&native.path).last() {
            assert_eq!(last, &STOP_ALL.to_vec(), "step {steps}");
        }
    }
}
