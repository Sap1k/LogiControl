// SPDX-License-Identifier: GPL-3.0-or-later

//! Ports of `tests/LogiControl.Broker.Tests/BrokerDeviceManagerTests.cs`, by
//! name. Most run the machine through [`InlineDriver`] (deterministic, manual
//! time, real executor and HID fakes); the ones about blocking HID calls run
//! the threaded driver on a `ManualClock`.

mod common;

use common::*;
use logicontrol_common::{ConfigurationId, ManualClock, Micros};
use logicontrol_devices::{DeviceOptions, SelectResult, WheelConfigResolution};
use logicontrol_hid::HidError;
use logicontrol_hid::testing::{FakeCalibrationMonitor, FakeEnumerator, GateMode};
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::{DeviceLifecycleState, LifecycleReason, RuntimeSettings, WheelModel};
use std::time::Duration;
use uuid::Uuid;

const LONG: Duration = Duration::from_secs(10);

#[test]
fn already_native_device_is_initialized_and_made_ready_before_binding() {
    let native = snapshot(0xC29A, "native", new_container());
    let fixture = Fixture::sequence(vec![vec![native.clone()]]);
    let mut driver = fixture.inline();

    driver.scan_once();

    let snap = driver.snapshot();
    assert!(snap.ready);
    assert_eq!(snap.lifecycle_state, DeviceLifecycleState::Attached);
    assert_eq!(fixture.opened_paths(), vec![native.path.clone()]);
    let reports = fixture.writes(&native.path);
    assert!(reports.len() >= 5);
    assert_eq!(reports[0], vec![0, 0xF3, 0, 0, 0, 0, 0, 0]);
    assert_eq!(reports[1], vec![0, 0xF5, 0, 0, 0, 0, 0, 0]);
    assert_eq!(reports[2], vec![0, 0xF8, 0x81, 0x84, 0x03, 0, 0, 0]);
    assert_eq!(reports[3], vec![0, 0xFE, 0x0D, 0, 0, 0, 0, 0]);
    assert!(reports[4..].contains(&DISABLE_AUTOCENTER.to_vec()));
    assert!(fixture.set_reports(&native.path).is_empty());
    assert!(snap.can_bind(&native.path.to_uppercase()));
}

#[test]
fn reattach_while_emergency_stop_is_latched_never_enables_idle_autocenter() {
    let native = snapshot(0xC29A, "native", new_container());
    let fixture = Fixture::sequence(vec![vec![native.clone()]]);
    // Stronger than the legacy test: the wheel's saved default also asks for
    // an idle autocenter, so only the latch can keep it disabled.
    let idle = RuntimeSettings {
        idle_autocenter: 3_000,
        ..RuntimeSettings::DEFAULT
    };
    fixture
        .resolver
        .set_default(WheelModel::DrivingForceGT, idle);
    let mut driver = fixture.inline();
    assert_eq!(driver.set_settings(idle), Ok(()));
    fixture.link.set_emergency_stop(true);

    driver.scan_once();

    assert!(driver.snapshot().ready);
    let reports = fixture.writes(&native.path);
    assert!(reports.len() >= 5);
    assert!(reports.iter().all(|r| r[1] != 0x14));
    assert!(reports.iter().any(|r| r[1] == 0xF5));
}

#[test]
fn removing_disconnected_wheel_clears_identity_before_reconnection() {
    let native = snapshot(0xC29A, "native", new_container());
    let fixture = Fixture::sequence(vec![vec![native.clone()], vec![], vec![native]]);
    let mut driver = fixture.inline();
    driver.scan_once();
    let original = driver.snapshot().candidates[0].clone();
    assert_eq!(
        driver.remove_configuration(original.configuration_id),
        Err(ResultCode::InvalidArgument)
    );
    assert!(fixture.resolver.removed().is_empty());
    driver.scan_once();
    assert!(!driver.snapshot().ready);
    assert_eq!(
        driver.remove_configuration(original.configuration_id),
        Ok(())
    );
    assert_eq!(fixture.resolver.removed(), vec![original.configuration_id]);
    driver.scan_once();
    let reconnected = &driver.snapshot().candidates[0];
    assert_ne!(original.configuration_id, reconnected.configuration_id);
    assert_ne!(original.device_id, reconnected.device_id);
}

#[test]
fn compatibility_mode_correlation_falls_back_to_location_when_container_changes() {
    let compatible = snapshot(0xC294, "compatibility", new_container());
    let native = snapshot(0xC29A, "native", new_container());
    let fixture = Fixture::sequence(vec![vec![compatible], vec![native]]);
    let mut driver = fixture.inline();

    driver.scan_once();

    let snap = driver.snapshot();
    assert!(snap.ready);
    assert_eq!(snap.lifecycle_state, DeviceLifecycleState::Attached);
    assert_eq!(
        snap.lifecycle_reason.to_string(),
        "managed-broker-output-ready"
    );
    assert_eq!(fixture.factory.opened().len(), 2);
    // The native presentation was correlated by its location path.
    assert!(
        fixture
            .diagnostics
            .entries()
            .iter()
            .any(|e| e.message == "AwaitingNativeMode -> NativeModeReady: location-path")
    );
}

#[test]
fn compatibility_mode_calibrates_switches_correlates_and_attaches() {
    let container = new_container();
    let compatible = snapshot(0xC294, "compatibility", container);
    let native = snapshot(0xC29A, "native", container);
    let fixture = Fixture::sequence(vec![vec![compatible.clone()], vec![native.clone()]]);
    let mut driver = fixture.inline();

    driver.scan_once();

    assert_eq!(fixture.calibration.call_count(), 1);
    assert_eq!(fixture.calibration.devices(), vec![compatible.clone()]);
    let snap = driver.snapshot();
    assert!(snap.ready);
    assert_eq!(snap.lifecycle_state, DeviceLifecycleState::Attached);
    assert_eq!(fixture.factory.opened().len(), 2);
    let switch = fixture.set_reports(&compatible.path);
    assert_eq!(switch[0], vec![0, 0xF8, 0x0A, 0, 0, 0, 0, 0]);
    assert_eq!(switch[1], vec![0, 0xF8, 0x09, 0x03, 0x01, 0, 0, 0]);
    assert!(fixture.writes(&compatible.path).is_empty());
    assert!(fixture.set_reports(&native.path).is_empty());
    assert_eq!(snap.candidates.len(), 1);
    let candidate = &snap.candidates[0];
    assert_eq!(candidate.device_path, native.path);
    assert!(candidate.is_selected);
    assert!(candidate.is_ready);
}

#[test]
fn additional_classic_wheels_use_definition_driven_switch_plans() {
    let cases: [(u16, u16, u16, Vec<Vec<u8>>); 3] = [
        (
            0x1234,
            0xC294,
            0xC29B,
            vec![
                vec![0, 0xF8, 0x0A, 0, 0, 0, 0, 0],
                vec![0, 0xF8, 0x09, 0x04, 0x01, 0, 0, 0],
            ],
        ),
        (
            0x1201,
            0xC294,
            0xC299,
            vec![vec![0, 0xF8, 0x10, 0, 0, 0, 0, 0]],
        ),
        (
            0x1001,
            0xC294,
            0xC298,
            vec![vec![0, 0xF8, 0x01, 0, 0, 0, 0, 0]],
        ),
    ];
    for (version, source_pid, preferred_pid, expected) in cases {
        let container = new_container();
        let source = with_version(snapshot(source_pid, "source", container), version);
        let preferred = with_version(snapshot(preferred_pid, "preferred", container), version);
        let fixture = Fixture::sequence(vec![vec![source.clone()], vec![preferred.clone()]]);
        let mut driver = fixture.inline();

        driver.scan_once();

        assert!(driver.snapshot().ready, "{preferred_pid:04X}");
        assert_eq!(fixture.set_reports(&source.path), expected);
        assert_eq!(fixture.opened_paths()[1], preferred.path);
        if preferred_pid == 0xC298 {
            let initialized = fixture.writes(&preferred.path);
            assert_eq!(initialized[2], vec![0, 0xF8, 0x03, 0, 0, 0, 0, 0]);
            assert_eq!(initialized[3], vec![0, 0x81, 0x0B, 0, 0, 0, 0, 0]);
        }
    }
}

#[test]
fn unknown_compatibility_revision_is_strictly_read_only() {
    let unknown = with_version(snapshot(0xC294, "unknown", new_container()), 0x2000);
    let fixture = Fixture::sequence(vec![vec![unknown]]);
    let mut driver = fixture.inline();

    driver.scan_once();
    driver.scan_once();

    assert!(!driver.snapshot().ready);
    assert_eq!(
        driver.snapshot().lifecycle_state,
        DeviceLifecycleState::Absent
    );
    assert_eq!(fixture.calibration.call_count(), 0);
    assert!(fixture.factory.opened().is_empty());
    assert!(fixture.factory.log().is_empty());
    let logged: Vec<_> = fixture
        .diagnostics
        .entries()
        .into_iter()
        .filter(|e| e.message.contains("unknown-c294-revision"))
        .collect();
    assert_eq!(logged.len(), 1, "logged once while present");
}

#[test]
fn duplicate_scan_does_not_reopen_attached_device() {
    let native = snapshot(0xC29A, "native", new_container());
    let fixture = Fixture::sequence(vec![vec![native.clone()], vec![native]]);
    let mut driver = fixture.inline();

    driver.scan_once();
    driver.scan_once();

    assert_eq!(fixture.factory.opened().len(), 1);
    assert!(driver.snapshot().ready);
}

#[test]
fn duplicate_enumerator_rows_with_the_same_path_produce_one_candidate() {
    let native = snapshot(0xC29A, "native", new_container());
    let mut upper = native.clone();
    upper.path = upper.path.to_uppercase();
    let fixture = Fixture::sequence(vec![vec![native.clone(), upper]]);
    let mut driver = fixture.inline();

    driver.scan_once();

    assert_eq!(driver.snapshot().candidates.len(), 1);
    assert_eq!(fixture.factory.opened().len(), 1);
    assert!(driver.snapshot().ready);
}

#[test]
fn compatibility_and_native_children_sharing_a_usb_parent_are_one_wheel() {
    let mut compatibility = snapshot(0xC294, "compatibility", new_container());
    compatibility.location_paths = vec!["PCIROOT(0)#USBROOT(0)#USB(7)#CHILD(1)".into()];
    compatibility.parent_instance_id = Some("USB\\VID_046D&PID_C294\\PHYSICAL-WHEEL".into());
    let mut native = snapshot(0xC29A, "native", new_container());
    native.location_paths = vec!["PCIROOT(0)#USBROOT(0)#USB(7)#CHILD(2)".into()];
    native.parent_instance_id = Some("USB\\VID_046D&PID_C294\\PHYSICAL-WHEEL".into());
    let fixture = Fixture::sequence(vec![vec![compatibility, native.clone()]]);
    let mut driver = fixture.inline();

    driver.scan_once();

    let snap = driver.snapshot();
    assert_eq!(snap.candidates.len(), 1);
    assert_eq!(snap.candidates[0].device_path, native.path);
    assert!(!snap.candidates[0].has_identity_conflict);
    assert!(snap.candidates[0].is_ready);
    assert_eq!(fixture.factory.opened().len(), 1);
}

#[test]
fn removal_invalidates_readiness_and_completes_stop_all_before_close() {
    let native = snapshot(0xC29A, "native", new_container());
    let fixture = Fixture::sequence(vec![vec![native.clone()], vec![]]);
    let mut driver = fixture.inline();

    driver.scan_once();
    assert_eq!(fixture.factory.opened().len(), 1);
    driver.scan_once();

    assert!(!driver.snapshot().ready);
    assert_eq!(
        driver.snapshot().lifecycle_state,
        DeviceLifecycleState::Absent
    );
    assert_eq!(
        fixture.writes(&native.path).last(),
        Some(&STOP_ALL.to_vec())
    );
    assert!(fixture.factory.opened()[0].dropped);
    assert_eq!(fixture.factory.control(&native.path).drop_count(), 1);
    assert!(fixture.link.events().contains(&LinkEvent::DeviceRemoved));
}

#[test]
fn calibration_failure_sends_no_mode_or_force_reports() {
    let compatible = snapshot(0xC294, "compatibility", new_container());
    let mut fixture = Fixture::sequence(vec![vec![compatible]]);
    fixture.calibration = FakeCalibrationMonitor::failing(HidError::Timeout);
    let mut driver = fixture.inline();

    driver.scan_once();

    assert_eq!(
        driver.snapshot().lifecycle_state,
        DeviceLifecycleState::WaitingForPower
    );
    assert!(!driver.snapshot().ready);
    assert!(fixture.factory.opened().is_empty());
}

#[test]
fn calibration_timeout_retries_without_usb_removal_and_later_attaches() {
    // Threaded driver on manual time.
    let container = new_container();
    let compatibility = snapshot(0xC294, "compatibility", container);
    let native = snapshot(0xC29A, "native", container);
    let mut fixture = Fixture::new(FakeEnumerator::with_devices(vec![compatibility.clone()]));
    fixture.calibration = FakeCalibrationMonitor::timeout_then_success();
    let enumerator = fixture.enumerator.clone();
    let switched_to = native.clone();
    fixture
        .calibration
        .set_on_success(move || enumerator.set_devices(vec![switched_to.clone()]));
    let clock = ManualClock::new(Micros::ZERO);
    let options = DeviceOptions {
        power_retry_delay: Duration::from_millis(1),
        ..test_options()
    };
    let handle = fixture.spawn(options, &clock);

    assert!(drive_until(&handle, &clock, |s| s.ready));

    assert_eq!(fixture.calibration.call_count(), 2);
    assert_eq!(
        handle.snapshot().lifecycle_state,
        DeviceLifecycleState::Attached
    );
    assert_eq!(fixture.factory.opened().len(), 2);
    assert!(!fixture.set_reports(&compatibility.path).is_empty());
    assert!(!fixture.writes(&native.path).is_empty());
    handle.shutdown();
}

#[test]
fn two_candidates_remain_read_only_until_explicit_selection() {
    let dfgt = snapshot(0xC29A, "dfgt", new_container());
    let fixture = Fixture::sequence(vec![vec![dfgt, legacy_g27()]]);
    let mut driver = fixture.inline();

    driver.scan_once();

    let snap = driver.snapshot();
    assert!(!snap.ready);
    assert_eq!(snap.lifecycle_reason.to_string(), "selection-required");
    assert_eq!(snap.candidates.len(), 2);
    assert_ne!(snap.candidates[0].device_id, snap.candidates[1].device_id);
    assert!(snap.candidates.iter().all(|c| !c.is_selected));
    assert!(fixture.factory.opened().is_empty());
}

#[test]
fn overlapping_dfgt_presentations_are_one_physical_candidate_and_prefer_native() {
    let container = new_container();
    let compatibility = snapshot(0xC294, "compatibility", container);
    let native = snapshot(0xC29A, "native", container);
    let fixture = Fixture::sequence(vec![vec![compatibility, native.clone()]]);
    let mut driver = fixture.inline();

    driver.scan_once();

    let snap = driver.snapshot();
    assert_eq!(snap.candidates.len(), 1);
    assert_eq!(snap.candidates[0].device_path, native.path);
    assert!(snap.candidates[0].is_ready);
    assert_eq!(fixture.calibration.call_count(), 0);
    assert_eq!(fixture.opened_paths(), vec![native.path]);
}

#[test]
fn two_identical_wheels_on_different_ports_remain_separate() {
    let mut first = snapshot(0xC29A, "first", new_container());
    first.location_paths = vec!["PCIROOT(0)#USBROOT(0)#USB(2)".into()];
    first.parent_instance_id = Some("USB\\PORT-2".into());
    let mut second = snapshot(0xC29A, "second", new_container());
    second.location_paths = vec!["PCIROOT(0)#USBROOT(0)#USB(3)".into()];
    second.parent_instance_id = Some("USB\\PORT-3".into());
    let fixture = Fixture::sequence(vec![vec![first, second]]);
    let mut driver = fixture.inline();

    driver.scan_once();

    let snap = driver.snapshot();
    assert_eq!(snap.candidates.len(), 2);
    assert_ne!(snap.candidates[0].device_id, snap.candidates[1].device_id);
    assert!(fixture.factory.opened().is_empty());
}

#[test]
fn accumulated_aliases_preserve_id_pin_and_settings_across_evidence_changes() {
    let container = new_container();
    let mut container_only = snapshot(0xC29A, "container", container);
    container_only.location_paths = vec![];
    container_only.parent_instance_id = Some("USB\\PHYSICAL-DFGT".into());
    let mut bridge = snapshot(0xC29A, "bridge", container);
    bridge.location_paths = vec!["PCIROOT(0)#USBROOT(0)#USB(7)".into()];
    bridge.parent_instance_id = Some("USB\\PHYSICAL-DFGT".into());
    let mut location_only = snapshot(0xC29A, "location", new_container());
    location_only.container_id = None;
    location_only.location_paths = vec!["PCIROOT(0)#USBROOT(0)#USB(7)".into()];
    location_only.parent_instance_id = Some("USB\\PHYSICAL-DFGT".into());
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![container_only]));
    let mut driver = fixture.inline();

    driver.scan_once();
    let id = driver.snapshot().candidates[0].device_id;
    assert_eq!(driver.select(Some(id)), Some(SelectResult::Applied));
    let narrow = RuntimeSettings {
        range_degrees: 540,
        ..RuntimeSettings::DEFAULT
    };
    assert_eq!(driver.set_settings(narrow), Ok(()));

    fixture.enumerator.set_devices(vec![bridge]);
    driver.scan_once();
    fixture.enumerator.set_devices(vec![location_only]);
    driver.scan_once();

    let snap = driver.snapshot();
    assert_eq!(snap.candidates.len(), 1);
    assert_eq!(snap.candidates[0].device_id, id);
    assert!(snap.candidates[0].is_selected);
    assert_eq!(fixture.link.settings().range_degrees, 540);
}

#[test]
fn evidence_matching_two_registry_records_remains_read_only() {
    let first_container = new_container();
    let second_container = new_container();
    let mut first = snapshot(0xC29A, "first", first_container);
    first.location_paths = vec!["PCIROOT(0)#USBROOT(0)#USB(2)".into()];
    first.parent_instance_id = Some("USB\\FIRST".into());
    let mut second = snapshot(0xC29A, "second", second_container);
    second.location_paths = vec!["PCIROOT(0)#USBROOT(0)#USB(3)".into()];
    second.parent_instance_id = Some("USB\\SECOND".into());
    let mut ambiguous = snapshot(0xC29A, "ambiguous", first_container);
    ambiguous.location_paths = vec!["PCIROOT(0)#USBROOT(0)#USB(3)".into()];
    ambiguous.parent_instance_id = Some("USB\\UNKNOWN".into());
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![first, second]));
    let mut driver = fixture.inline();

    driver.scan_once();
    fixture.enumerator.set_devices(vec![ambiguous]);
    driver.scan_once();

    assert!(!driver.snapshot().ready);
    assert_eq!(
        driver.snapshot().lifecycle_reason.to_string(),
        "ambiguous-physical-correlation"
    );
    assert!(fixture.factory.opened().is_empty());
}

#[test]
fn saved_alias_conflict_remains_read_only_across_repeated_scans() {
    let native = snapshot(0xC29A, "conflicted", new_container());
    let saved = ConfigurationId(Uuid::from_u128(0x5A7E));
    let fixture = Fixture::with_resolver(
        FakeEnumerator::with_sequence(vec![vec![native.clone()], vec![native]]),
        FakeResolver::fixed(WheelConfigResolution {
            configuration: saved,
            conflict: true,
        }),
    );
    let mut driver = fixture.inline();

    driver.scan_once();
    let first = driver.snapshot().candidates[0].clone();
    driver.scan_once();
    let second = driver.snapshot().candidates[0].clone();

    assert_eq!(first.device_id, second.device_id);
    assert_eq!(second.configuration_id, saved);
    assert!(second.has_identity_conflict);
    assert!(!second.is_ready);
    assert_eq!(
        driver.snapshot().lifecycle_reason.to_string(),
        "ambiguous-physical-correlation"
    );
    assert!(fixture.factory.opened().is_empty());
}

#[test]
fn removal_clears_mode_switch_suppression_so_reconnect_can_retry() {
    let compatibility = snapshot(0xC294, "compatibility", new_container());
    let mut fixture = Fixture::new(FakeEnumerator::with_devices(vec![compatibility.clone()]));
    fixture.calibration = FakeCalibrationMonitor::failing(HidError::Timeout);
    let mut driver = fixture.inline();

    driver.scan_once();
    driver.scan_once();
    assert_eq!(fixture.calibration.call_count(), 1);

    fixture.enumerator.set_devices(vec![]);
    driver.scan_once();
    fixture.enumerator.set_devices(vec![compatibility]);
    driver.scan_once();

    assert_eq!(fixture.calibration.call_count(), 2);
}

#[test]
fn dfp_rejects_unsupported_runtime_range_without_writing_hid() {
    let dfp = with_version(snapshot(0xC298, "dfp", new_container()), 0x1001);
    let fixture = Fixture::sequence(vec![vec![dfp.clone()]]);
    let mut driver = fixture.inline();
    driver.scan_once();
    assert_eq!(fixture.factory.opened().len(), 1);
    let before = fixture.writes(&dfp.path).len();

    let result = driver.set_settings(RuntimeSettings {
        range_degrees: 540,
        ..RuntimeSettings::DEFAULT
    });

    assert_eq!(result, Err(ResultCode::InvalidArgument));
    assert_eq!(fixture.writes(&dfp.path).len(), before);
    assert_eq!(fixture.link.settings().range_degrees, 900);
    // The supported discrete value is applied to the runtime. Deviation from
    // legacy: the device layer no longer publishes the range reports itself
    // (legacy wrote `F8 02` / `81 0B` here and the runtime wrote them again);
    // the runtime republishes the range when its settings change.
    let narrow = RuntimeSettings {
        range_degrees: 200,
        ..RuntimeSettings::DEFAULT
    };
    assert_eq!(driver.set_settings(narrow), Ok(()));
    assert_eq!(fixture.link.settings().range_degrees, 200);
    assert_eq!(
        fixture.writes(&dfp.path).len(),
        before,
        "no report from the device layer"
    );
}

#[test]
fn selection_supersedes_blocked_calibration_without_opening_old_wheel() {
    // Threaded driver: the calibration blocks until cancelled.
    let dfgt_native = snapshot(0xC29A, "dfgt-native", new_container());
    let dfgt_compatibility = snapshot(
        0xC294,
        "dfgt-compatibility",
        dfgt_native.container_id.unwrap_or_default(),
    );
    let g27 = legacy_g27();
    let mut fixture = Fixture::new(FakeEnumerator::with_devices(vec![dfgt_native, g27.clone()]));
    fixture.calibration = FakeCalibrationMonitor::blocking();
    let clock = ManualClock::new(Micros::ZERO);
    let handle = fixture.spawn(test_options(), &clock);
    assert!(wait_until(&handle, |s| s.candidates.len() == 2));
    let snap = handle.snapshot();
    let dfgt_id = id_of(&snap, WheelModel::DrivingForceGT);
    let g27_id = id_of(&snap, WheelModel::G27);
    fixture
        .enumerator
        .set_devices(vec![dfgt_compatibility, g27.clone()]);

    let old = {
        let handle = handle.clone();
        std::thread::spawn(move || handle.select(Some(dfgt_id)))
    };
    assert!(fixture.calibration.wait_blocked(LONG));
    let new = handle.select(Some(g27_id));

    assert_eq!(old.join().ok(), Some(Ok(())));
    assert_eq!(new, Ok(()));
    assert_eq!(fixture.opened_paths(), vec![g27.path]);
    assert!(handle.snapshot().ready);
    assert_ne!(
        handle.snapshot().lifecycle_state,
        DeviceLifecycleState::Faulted
    );
    handle.shutdown();
}

#[test]
fn selection_supersedes_native_polling_without_writing_old_wheel_again() {
    // Threaded driver: the first native-mode poll (enumeration #3) blocks.
    let dfgt_native = snapshot(0xC29A, "dfgt-native", new_container());
    let dfgt_compatibility = snapshot(
        0xC294,
        "dfgt-compatibility",
        dfgt_native.container_id.unwrap_or_default(),
    );
    let g27 = legacy_g27();
    let enumerator = FakeEnumerator::new();
    enumerator.push_devices(vec![dfgt_native, g27.clone()]);
    enumerator.set_devices(vec![dfgt_compatibility.clone(), g27.clone()]);
    let gate = enumerator.block_call(3);
    let fixture = Fixture::new(enumerator);
    let clock = ManualClock::new(Micros::ZERO);
    let handle = fixture.spawn(test_options(), &clock);
    assert!(wait_until(&handle, |s| s.candidates.len() == 2));
    let snap = handle.snapshot();
    let dfgt_id = id_of(&snap, WheelModel::DrivingForceGT);
    let g27_id = id_of(&snap, WheelModel::G27);

    let old = {
        let handle = handle.clone();
        std::thread::spawn(move || handle.select(Some(dfgt_id)))
    };
    assert!(drive_until(&handle, &clock, |_| gate.entered_count() > 0));
    assert_eq!(
        fixture.opened_paths(),
        vec![dfgt_compatibility.path.clone()]
    );
    assert_eq!(fixture.set_reports(&dfgt_compatibility.path).len(), 2);
    let new = {
        let handle = handle.clone();
        std::thread::spawn(move || handle.select(Some(g27_id)))
    };
    // The fake enumerator cannot be cancelled; release it once the new
    // selection is queued. Its (stale) result is ignored.
    assert_eq!(old.join().ok(), Some(Ok(())));
    gate.release();
    assert_eq!(new.join().ok(), Some(Ok(())));

    assert_old_closed_before_new(&fixture, &dfgt_compatibility.path, &g27.path);
    assert!(fixture.writes(&dfgt_compatibility.path).is_empty());
    assert_eq!(
        fixture
            .factory
            .control(&dfgt_compatibility.path)
            .drop_count(),
        1
    );
    assert_eq!(fixture.opened_paths().last(), Some(&g27.path));
    assert!(handle.snapshot().ready);
    handle.shutdown();
}

#[test]
fn selection_supersedes_native_settle_before_opening_old_native_endpoint() {
    let dfgt_native = snapshot(0xC29A, "dfgt-native", new_container());
    let dfgt_compatibility = snapshot(
        0xC294,
        "dfgt-compatibility",
        dfgt_native.container_id.unwrap_or_default(),
    );
    let g27 = legacy_g27();
    let fixture = Fixture::sequence(vec![
        vec![dfgt_native.clone(), g27.clone()],
        vec![dfgt_compatibility, g27.clone()],
        vec![dfgt_native.clone(), g27.clone()],
        vec![dfgt_native.clone(), g27.clone()],
    ]);
    let mut driver = fixture.inline_with(DeviceOptions {
        native_mode_settle_delay: Duration::from_secs(30),
        ..test_options()
    });
    driver.scan_once();
    let dfgt_id = id_of(driver.snapshot(), WheelModel::DrivingForceGT);
    let g27_id = id_of(driver.snapshot(), WheelModel::G27);

    let old = driver.start_select(Some(dfgt_id));
    driver.advance(Micros::from_millis(1));
    assert_eq!(
        driver.snapshot().lifecycle_state,
        DeviceLifecycleState::NativeModeReady
    );
    let new = driver.start_select(Some(g27_id));
    driver.settle();

    assert!(matches!(
        driver.take_reply(old),
        Some(logicontrol_devices::ReplyOutcome::Select(
            SelectResult::Applied
        ))
    ));
    assert!(matches!(
        driver.take_reply(new),
        Some(logicontrol_devices::ReplyOutcome::Select(
            SelectResult::Applied
        ))
    ));
    assert!(!fixture.opened_paths().contains(&dfgt_native.path));
    assert_eq!(fixture.opened_paths().last(), Some(&g27.path));
    assert!(driver.snapshot().ready);
}

#[test]
fn selection_during_initialization_stops_and_disposes_partial_old_transport() {
    // Threaded driver: the DFGT's second initialisation write blocks but
    // honours cancellation.
    let dfgt = snapshot(0xC29A, "dfgt", new_container());
    let g27 = legacy_g27();
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![
        dfgt.clone(),
        g27.clone(),
    ]));
    let gate = fixture
        .factory
        .control(&dfgt.path)
        .gate_write(2, GateMode::HonorCancel);
    let clock = ManualClock::new(Micros::ZERO);
    let handle = fixture.spawn(test_options(), &clock);
    assert!(wait_until(&handle, |s| s.candidates.len() == 2));
    let snap = handle.snapshot();
    let dfgt_id = id_of(&snap, WheelModel::DrivingForceGT);
    let g27_id = id_of(&snap, WheelModel::G27);

    let old = {
        let handle = handle.clone();
        std::thread::spawn(move || handle.select(Some(dfgt_id)))
    };
    assert!(gate.wait_entered(LONG));
    let new = handle.select(Some(g27_id));

    assert_eq!(old.join().ok(), Some(Ok(())));
    assert_eq!(new, Ok(()));
    assert_old_closed_before_new(&fixture, &dfgt.path, &g27.path);
    let control = fixture.factory.control(&dfgt.path);
    assert_eq!(control.drop_count(), 1);
    assert!(fixture.writes(&dfgt.path).iter().all(|r| r[1] == 0xF3));
    assert_eq!(fixture.writes(&dfgt.path).last(), Some(&STOP_ALL.to_vec()));
    assert_eq!(fixture.opened_paths().last(), Some(&g27.path));
    assert!(handle.snapshot().ready);
    handle.shutdown();
}

#[test]
fn selection_at_final_ready_barrier_stops_and_disposes_partially_attached_pump() {
    // Threaded driver: write #5 (the ready barrier, inside the link) blocks
    // and ignores cancellation until the test releases it.
    let dfgt = snapshot(0xC29A, "dfgt", new_container());
    let g27 = legacy_g27();
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![
        dfgt.clone(),
        g27.clone(),
    ]));
    let gate = fixture
        .factory
        .control(&dfgt.path)
        .gate_write(5, GateMode::IgnoreCancel);
    let clock = ManualClock::new(Micros::ZERO);
    let handle = fixture.spawn(test_options(), &clock);
    assert!(wait_until(&handle, |s| s.candidates.len() == 2));
    let snap = handle.snapshot();
    let dfgt_id = id_of(&snap, WheelModel::DrivingForceGT);
    let g27_id = id_of(&snap, WheelModel::G27);

    let old = {
        let handle = handle.clone();
        std::thread::spawn(move || handle.select(Some(dfgt_id)))
    };
    assert!(gate.wait_entered(LONG));
    let new = {
        let handle = handle.clone();
        std::thread::spawn(move || handle.select(Some(g27_id)))
    };
    assert_eq!(old.join().ok(), Some(Ok(())));
    gate.release();
    assert_eq!(new.join().ok(), Some(Ok(())));

    assert_old_closed_before_new(&fixture, &dfgt.path, &g27.path);
    assert_eq!(fixture.factory.control(&dfgt.path).drop_count(), 1);
    assert_eq!(fixture.writes(&dfgt.path).last(), Some(&STOP_ALL.to_vec()));
    assert_eq!(fixture.opened_paths().last(), Some(&g27.path));
    assert!(handle.snapshot().ready);
    handle.shutdown();
}

#[test]
fn explicit_selection_attaches_only_the_chosen_candidate() {
    let dfgt = snapshot(0xC29A, "dfgt", new_container());
    let g27 = legacy_g27();
    let fixture = Fixture::sequence(vec![vec![dfgt.clone(), g27.clone()]; 2]);
    let mut driver = fixture.inline();
    driver.scan_once();
    let g27_id = id_of(driver.snapshot(), WheelModel::G27);

    assert_eq!(driver.select(Some(g27_id)), Some(SelectResult::Applied));

    assert_eq!(fixture.opened_paths(), vec![g27.path]);
    assert!(driver.snapshot().ready);
    let selected: Vec<_> = driver
        .snapshot()
        .candidates
        .iter()
        .filter(|c| c.is_selected)
        .collect();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].device_id, g27_id);
    assert!(selected[0].is_ready);
}

#[test]
fn selection_change_stops_and_closes_old_wheel_before_attaching_new_wheel() {
    let dfgt = snapshot(0xC29A, "dfgt", new_container());
    let g27 = legacy_g27();
    let fixture = Fixture::sequence(vec![vec![dfgt.clone(), g27.clone()]; 3]);
    let mut driver = fixture.inline();
    driver.scan_once();
    let dfgt_id = id_of(driver.snapshot(), WheelModel::DrivingForceGT);
    let g27_id = id_of(driver.snapshot(), WheelModel::G27);
    assert_eq!(driver.select(Some(dfgt_id)), Some(SelectResult::Applied));
    assert_eq!(fixture.factory.opened().len(), 1);

    assert_eq!(driver.select(Some(g27_id)), Some(SelectResult::Applied));

    let opened = fixture.factory.opened();
    assert_eq!(opened.len(), 2);
    assert!(opened[0].dropped);
    assert_eq!(fixture.writes(&dfgt.path).last(), Some(&STOP_ALL.to_vec()));
    assert_eq!(opened[1].device.path, g27.path);
    // StopAll on the old wheel precedes every report to the new one.
    let records = fixture.factory.log().records();
    let last_old = records
        .iter()
        .rposition(|r| r.device_path == dfgt.path)
        .unwrap_or(usize::MAX);
    let first_new = records
        .iter()
        .position(|r| r.device_path == g27.path)
        .unwrap_or(0);
    assert!(last_old < first_new);
}

#[test]
fn delayed_fault_from_replaced_pump_does_not_invalidate_replacement_wheel() {
    let dfgt = snapshot(0xC29A, "dfgt", new_container());
    let g27 = legacy_g27();
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![
        dfgt.clone(),
        g27.clone(),
    ]));
    let mut driver = fixture.inline();
    driver.scan_once();
    let dfgt_id = id_of(driver.snapshot(), WheelModel::DrivingForceGT);
    let g27_id = id_of(driver.snapshot(), WheelModel::G27);
    assert_eq!(driver.select(Some(dfgt_id)), Some(SelectResult::Applied));

    let narrow = RuntimeSettings {
        range_degrees: 540,
        ..RuntimeSettings::DEFAULT
    };
    assert_eq!(driver.set_settings(narrow), Ok(()));
    // The DFGT's pump fails (legacy: the range write after the settings change).
    fixture.link.inject_pump_fault();
    let faults = fixture.link.take_faults();
    assert_eq!(faults.len(), 1);
    // The fault is delivered only after the user selected the G27.
    assert_eq!(driver.select(Some(g27_id)), Some(SelectResult::Applied));
    driver.clear_actions();
    driver.report_output_fault(faults[0]);
    driver.advance(Micros::from_millis(1));
    driver.settle();

    assert!(driver.snapshot().ready);
    assert_eq!(
        driver.snapshot().lifecycle_state,
        DeviceLifecycleState::Attached
    );
    let opened = fixture.factory.opened();
    let replacement: Vec<_> = opened
        .iter()
        .filter(|t| t.device.path == g27.path)
        .collect();
    assert_eq!(replacement.len(), 1);
    assert!(!replacement[0].dropped);
    assert!(opened[0].dropped);
}

#[test]
fn pinned_removal_never_transfers_output_to_remaining_wheel() {
    let dfgt = snapshot(0xC29A, "dfgt", new_container());
    let g27 = legacy_g27();
    let fixture = Fixture::sequence(vec![
        vec![dfgt.clone(), g27.clone()],
        vec![dfgt.clone(), g27.clone()],
        vec![g27],
    ]);
    let mut driver = fixture.inline();
    driver.scan_once();
    let dfgt_id = id_of(driver.snapshot(), WheelModel::DrivingForceGT);
    assert_eq!(driver.select(Some(dfgt_id)), Some(SelectResult::Applied));

    driver.scan_once();

    let snap = driver.snapshot();
    assert!(!snap.ready);
    assert_eq!(snap.lifecycle_state, DeviceLifecycleState::Absent);
    assert_eq!(snap.lifecycle_reason, LifecycleReason::SelectedDeviceAbsent);
    assert_eq!(fixture.factory.opened().len(), 1);
    assert_eq!(snap.candidates.len(), 1);
    assert!(!snap.candidates[0].is_selected);
    assert_eq!(snap.selected_device, Some(dfgt_id));
}

#[test]
fn runtime_settings_are_remembered_per_wheel_identity_during_broker_lifetime() {
    let dfgt = snapshot(0xC29A, "dfgt", new_container());
    let g27 = legacy_g27();
    let fixture = Fixture::sequence(vec![vec![dfgt, g27]; 4]);
    let mut driver = fixture.inline();
    driver.scan_once();
    let dfgt_id = id_of(driver.snapshot(), WheelModel::DrivingForceGT);
    let g27_id = id_of(driver.snapshot(), WheelModel::G27);
    assert_eq!(driver.select(Some(dfgt_id)), Some(SelectResult::Applied));
    let range = |degrees| RuntimeSettings {
        range_degrees: degrees,
        ..RuntimeSettings::DEFAULT
    };
    assert_eq!(driver.set_settings(range(540)), Ok(()));

    assert_eq!(driver.select(Some(g27_id)), Some(SelectResult::Applied));
    assert_eq!(fixture.link.settings().range_degrees, 900);
    assert_eq!(driver.set_settings(range(720)), Ok(()));
    assert_eq!(driver.select(Some(dfgt_id)), Some(SelectResult::Applied));

    assert_eq!(fixture.link.settings().range_degrees, 540);
}
