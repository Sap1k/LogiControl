// SPDX-License-Identifier: GPL-3.0-or-later

//! Roles, profiles, the overview, the input monitor, the force test, limits
//! and the single-instance guard.

use crate::common::*;
use logicontrol_client::{ClientError, ControlApi};
use logicontrol_common::{ConfigurationId, Micros};
use logicontrol_hid::testing::{
    FakeHid, FakeInputReader, devices, input_report, synthetic_wheel_device,
};
use logicontrol_ipc::ConnectError;
use logicontrol_protocol::control::{
    DeleteProfileRequest, DiagnosticPageRequest, ExportedProfile, ForceTestRequest,
    ImportConflictPolicy, ImportRequest, ProfileExportDocument, SetWheelDefaultRequest,
    UpsertProfileRequest, WheelTuningSettings,
};
use logicontrol_protocol::ipc::provider::{ProviderRequest, device_state_from_flags};
use logicontrol_protocol::ipc::{DeviceStateFlags, ErrorKind, ResultCode, opcode};
use logicontrol_protocol::{ForceTestDirection, LifecycleReason, WheelModel};
use logicontrol_service::{StartError, ThreadKind};
use std::time::Duration;

fn broker_error(
    result: Result<impl std::fmt::Debug, ClientError>,
) -> (ResultCode, ErrorKind, Option<String>) {
    match result {
        Err(ClientError::Broker {
            code, kind, field, ..
        }) => (code, kind, field),
        other => panic!("expected a broker error, got {other:?}"),
    }
}

fn selected_configuration(harness: &TestBroker) -> ConfigurationId {
    harness
        .host()
        .device_snapshot()
        .selected()
        .unwrap()
        .configuration_id
}

fn profile_request(
    wheel: ConfigurationId,
    path: &str,
    range: i32,
    master: i32,
) -> UpsertProfileRequest {
    UpsertProfileRequest {
        wheel_configuration_id: wheel,
        id: None,
        name: "Test game".into(),
        executable_path: path.into(),
        product_name: String::new(),
        publisher: String::new(),
        settings: WheelTuningSettings {
            range_degrees: range,
            master_percent: master,
            ..WheelTuningSettings::DEFAULT
        },
    }
}

fn force_request(harness: &TestBroker, direction: ForceTestDirection) -> ForceTestRequest {
    let snapshot = harness.host().device_snapshot();
    let wheel = snapshot.selected().unwrap();
    ForceTestRequest {
        wheel_configuration_id: wheel.configuration_id,
        direction,
        model: wheel.definition.model,
        vendor_id: wheel.vendor_id,
        product_id: wheel.presented_product_id,
        revision: wheel.version_number,
    }
}

// ------------------------------------------------------------------ roles

#[test]
fn provider_query_device_state_reveals_nothing_about_other_sessions() {
    let harness = TestBroker::synthetic();
    let mut owner = harness.provider();
    owner.play_constant(3_000);
    let mut other = harness.provider();
    let response = other.send(&ProviderRequest::QueryDeviceState);
    assert_eq!(response.status, ResultCode::Ok);
    let flags = u32::from_le_bytes(response.payload[..4].try_into().unwrap());
    let downloaded = u32::from_le_bytes(response.payload[4..8].try_into().unwrap());
    let state = device_state_from_flags(DeviceStateFlags::from_bits(flags).unwrap(), downloaded);
    assert!(!state.has_active_effects);
    assert_eq!(state.downloaded_effect_count, 0);
    assert!(state.ready);
}

#[test]
fn second_provider_waits_for_the_owner() {
    let harness = TestBroker::synthetic();
    let mut first = harness.provider();
    let first_handle = first.play_constant(3_000);
    let mut second = harness.provider();
    assert_eq!(second.bind(DFGT_PATH), ResultCode::Ok);
    let handle = second.upsert_constant(2_000).unwrap();
    assert_eq!(
        second.start(handle),
        ResultCode::OtherApplicationHasPriority
    );
    assert_eq!(first.stop(first_handle), ResultCode::Ok);
    assert_eq!(second.start(handle), ResultCode::Ok);
    assert!(eventually(|| harness.host().cached_status().owner
        == Some(
            logicontrol_common::SessionId::new(second.session_id).unwrap()
        )));
}

// --------------------------------------------------------------- profiles

#[test]
fn a_profile_applies_on_claim_and_the_default_returns_on_release() {
    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    let wheel = selected_configuration(&harness);
    let profile = control
        .upsert_profile(&profile_request(wheel, &own_executable(), 540, 50))
        .unwrap();

    let mut provider = harness.provider();
    assert_eq!(provider.bind(DFGT_PATH), ResultCode::Ok);
    let handle = provider.upsert_constant(3_000).unwrap();
    let mark = harness.writes().len();
    assert_eq!(provider.start(handle), ResultCode::Ok);
    assert!(harness.wait_writes(|w| contains_run(&w[mark..], &range_reports(540))));
    let view = overview(&mut control);
    assert_eq!(view.active_profile_name.as_deref(), Some("Test game"));
    assert_eq!(
        view.active_executable_path.as_deref(),
        Some(own_executable().as_str())
    );
    assert_eq!(view.active_settings.range_degrees, 540);
    assert_eq!(view.active_settings.master_percent, 50);

    // Editing the active profile applies at once.
    let mark = harness.writes().len();
    let mut edit = profile_request(wheel, &own_executable(), 360, 50);
    edit.id = Some(profile.id);
    control.upsert_profile(&edit).unwrap();
    assert!(harness.wait_writes(|w| contains_run(&w[mark..], &range_reports(360))));

    // Release: the wheel default (900) comes back.
    let mark = harness.writes().len();
    assert_eq!(provider.stop(handle), ResultCode::Ok);
    assert!(harness.wait_writes(|w| contains_run(&w[mark..], &range_reports(900))));
    assert!(eventually(|| overview(&mut control)
        .active_profile_name
        .is_none()));
    assert!(eventually(|| {
        control.profiles(wheel).unwrap().profiles[0]
            .last_used_at
            .is_some()
    }));
    assert!(eventually(|| {
        control
            .recent_applications()
            .unwrap()
            .iter()
            .any(|a| a.executable_path == own_executable())
    }));
}

#[test]
fn deleting_the_active_profile_reverts_to_the_default() {
    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    let wheel = selected_configuration(&harness);
    let profile = control
        .upsert_profile(&profile_request(wheel, &own_executable(), 270, 100))
        .unwrap();
    let mut provider = harness.provider();
    let mark = harness.writes().len();
    provider.play_constant(3_000);
    assert!(harness.wait_writes(|w| contains_run(&w[mark..], &range_reports(270))));
    let mark = harness.writes().len();
    control
        .delete_profile(&DeleteProfileRequest {
            wheel_configuration_id: wheel,
            profile_id: profile.id,
        })
        .unwrap();
    assert!(harness.wait_writes(|w| contains_run(&w[mark..], &range_reports(900))));
    assert_eq!(overview(&mut control).active_profile_name, None);
}

#[test]
fn saving_the_default_in_effect_applies_it() {
    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    let wheel = selected_configuration(&harness);
    let mark = harness.writes().len();
    control
        .set_wheel_default(&SetWheelDefaultRequest {
            wheel_configuration_id: wheel,
            settings: WheelTuningSettings {
                range_degrees: 450,
                ..WheelTuningSettings::DEFAULT
            },
        })
        .unwrap();
    assert!(harness.wait_writes(|w| contains_run(&w[mark..], &range_reports(450))));
    assert_eq!(control.runtime_settings().unwrap().range_degrees, 450);
}

#[test]
fn validation_kinds_reach_the_client_with_their_fields() {
    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    let wheel = selected_configuration(&harness);
    let cases: Vec<(UpsertProfileRequest, ErrorKind, &str)> = vec![
        (
            {
                let mut r = profile_request(wheel, r"C:\Games\a.exe", 900, 100);
                r.name = String::new();
                r
            },
            ErrorKind::NameRequired,
            "name",
        ),
        (
            {
                let mut r = profile_request(wheel, r"C:\Games\a.exe", 900, 100);
                r.name = "x".repeat(200);
                r
            },
            ErrorKind::TextTooLong,
            "name",
        ),
        (
            profile_request(wheel, "", 900, 100),
            ErrorKind::PathRequired,
            "executablePath",
        ),
        (
            profile_request(wheel, r"C:\Games\a.txt", 900, 100),
            ErrorKind::PathNotExecutable,
            "executablePath",
        ),
        (
            profile_request(wheel, r"C:\Games\a.exe", 900, 150),
            ErrorKind::PercentOutOfRange,
            "settings",
        ),
    ];
    for (request, kind, field) in cases {
        let report = control.validate_profile(&request).unwrap();
        assert!(
            report
                .issues
                .iter()
                .any(|i| i.kind == kind && i.field.starts_with(field)),
            "{kind:?}: {report:?}"
        );
        let (code, got, got_field) = broker_error(control.upsert_profile(&request));
        assert_eq!(code, ResultCode::InvalidArgument);
        assert_eq!(got, kind);
        assert!(got_field.unwrap_or_default().starts_with(field));
    }
    control
        .upsert_profile(&profile_request(wheel, r"C:\Games\a.exe", 900, 100))
        .unwrap();
    let (_, kind, field) =
        broker_error(control.upsert_profile(&profile_request(wheel, r"C:\GAMES\A.EXE", 900, 100)));
    assert_eq!(kind, ErrorKind::DuplicateExecutable);
    assert_eq!(field.as_deref(), Some("executablePath"));
    assert!(
        control
            .validate_profile(&profile_request(wheel, r"C:\Games\b.exe", 900, 100))
            .unwrap()
            .issues
            .is_empty()
    );
}

#[test]
fn driving_force_pro_rejects_an_unsupported_range() {
    let hid = FakeHid::new();
    hid.enumerator
        .add_device(devices::native(WheelModel::DrivingForcePro, "dfp"));
    let harness = Builder::new(hid).start();
    harness.wait_ready();
    let mut control = harness.control();
    let wheel = selected_configuration(&harness);
    let (code, kind, _) =
        broker_error(control.upsert_profile(&profile_request(wheel, r"C:\Games\a.exe", 540, 100)));
    assert_eq!(
        (code, kind),
        (ResultCode::InvalidArgument, ErrorKind::RangeUnsupported)
    );
    control
        .upsert_profile(&profile_request(wheel, r"C:\Games\a.exe", 200, 100))
        .unwrap();
    let mut settings = control.runtime_settings().unwrap();
    settings.range_degrees = 540;
    let (_, kind, field) = broker_error(control.set_runtime_settings(&settings));
    assert_eq!(kind, ErrorKind::RangeUnsupported);
    assert_eq!(field.as_deref(), Some("rangeDegrees"));
}

#[test]
fn out_of_range_runtime_settings_name_the_setting() {
    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    let current = control.runtime_settings().unwrap();

    let mut settings = current;
    settings.range_degrees = 901;
    assert_eq!(
        broker_error(control.set_runtime_settings(&settings)),
        (
            ResultCode::InvalidArgument,
            ErrorKind::RangeUnsupported,
            Some("rangeDegrees".to_owned())
        )
    );

    let mut settings = current;
    settings.spring_gain = 10_001;
    assert_eq!(
        broker_error(control.set_runtime_settings(&settings)),
        (
            ResultCode::InvalidArgument,
            ErrorKind::GainOutOfRange,
            Some("springGain".to_owned())
        )
    );
    assert_eq!(control.runtime_settings().unwrap(), current);
}

#[test]
fn import_dry_run_then_commit() {
    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    let wheel = selected_configuration(&harness);
    let exported = |path: &str| ExportedProfile {
        name: format!("Imported {path}"),
        executable_path: path.into(),
        executable_name: String::new(),
        product_name: String::new(),
        publisher: String::new(),
        settings: WheelTuningSettings::DEFAULT,
    };
    let mut request = ImportRequest {
        wheel_configuration_id: wheel,
        document: ProfileExportDocument {
            schema_version: 1,
            model: WheelModel::DrivingForceGT,
            profiles: vec![exported(r"C:\Games\x.exe"), exported(r"C:\Games\y.exe")],
        },
        conflict: ImportConflictPolicy::Skip,
        dry_run: true,
    };
    let preview = control.import_profiles(&request).unwrap();
    assert_eq!((preview.added, preview.committed), (2, false));
    assert!(control.profiles(wheel).unwrap().profiles.is_empty());
    request.dry_run = false;
    let summary = control.import_profiles(&request).unwrap();
    assert!(summary.committed);
    assert_eq!(control.profiles(wheel).unwrap().profiles.len(), 2);
    request.document.model = WheelModel::G27;
    let (_, kind, _) = broker_error(control.import_profiles(&request));
    assert_eq!(kind, ErrorKind::ImportModelMismatch);
}

#[test]
fn a_connected_wheel_cannot_be_removed_but_a_saved_one_can() {
    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    let wheel = selected_configuration(&harness);
    let (code, kind, _) = broker_error(control.remove_wheel_configuration(wheel));
    assert_eq!(
        (code, kind),
        (ResultCode::Conflict, ErrorKind::WheelConnected)
    );
    harness.hid.enumerator.remove_device(DFGT_PATH);
    harness.hid.notifications.trigger();
    assert!(
        harness
            .host()
            .wait_for_devices(WAIT, |s| s.candidates.is_empty())
    );
    let view = overview(&mut control);
    let saved = view
        .wheels
        .iter()
        .find(|w| w.configuration_id == wheel)
        .unwrap();
    assert_eq!(saved.device_id, None);
    assert!(!saved.is_ready);
    // A detach still finishing is refused as "try again".
    assert!(eventually(|| control
        .remove_wheel_configuration(wheel)
        .is_ok()));
    assert!(overview(&mut control).wheels.is_empty());
    let (code, kind, _) = broker_error(control.remove_wheel_configuration(wheel));
    assert_eq!(
        (code, kind),
        (ResultCode::NotFound, ErrorKind::WheelNotFound)
    );
}

// --------------------------------------------------------------- overview

#[test]
fn overview_revision_changes_exactly_when_content_changes() {
    let harness = Builder::new(FakeHid::new()).start();
    // The first scan changes the lifecycle reason (a real change).
    assert!(
        harness
            .host()
            .wait_for_devices(WAIT, |s| s.lifecycle_reason != LifecycleReason::Initial)
    );
    let mut control = harness.control();
    let first = overview(&mut control);
    assert_eq!(control.overview(Some(first.revision)).unwrap(), None);
    assert_eq!(control.overview(Some(first.revision)).unwrap(), None);

    // Wheel arrival.
    harness.hid.enumerator.add_device(synthetic_wheel_device());
    harness.hid.notifications.trigger();
    harness.wait_ready();
    let arrived = control.overview(Some(first.revision)).unwrap().unwrap();
    assert!(arrived.revision > first.revision);
    assert_eq!(control.overview(Some(arrived.revision)).unwrap(), None);

    // Session open and close.
    let provider = harness.provider();
    let opened = control.overview(Some(arrived.revision)).unwrap().unwrap();
    assert_eq!(opened.provider_session_count, 1);
    drop(provider);
    assert!(eventually(
        || harness.host().cached_status().session_count == 0
    ));
    let closed = control.overview(Some(opened.revision)).unwrap().unwrap();
    assert_eq!(closed.provider_session_count, 0);

    // Profile edit (the saved default changes the active settings).
    let wheel = selected_configuration(&harness);
    control
        .set_wheel_default(&SetWheelDefaultRequest {
            wheel_configuration_id: wheel,
            settings: WheelTuningSettings {
                range_degrees: 500,
                ..WheelTuningSettings::DEFAULT
            },
        })
        .unwrap();
    let edited = control.overview(Some(closed.revision)).unwrap().unwrap();
    assert_eq!(edited.active_settings.range_degrees, 500);

    // Emergency Stop.
    control.emergency_stop().unwrap();
    let latched = control.overview(Some(edited.revision)).unwrap().unwrap();
    assert!(latched.emergency_stop_latched);
    assert_eq!(control.overview(Some(latched.revision)).unwrap(), None);
}

#[test]
fn selection_changes_the_overview() {
    let hid = FakeHid::synthetic_wheel();
    hid.enumerator
        .add_device(devices::native(WheelModel::G27, "g27"));
    let harness = Builder::new(hid).start();
    assert!(
        harness
            .host()
            .wait_for_devices(WAIT, |s| s.candidates.len() == 2
                && s.lifecycle_reason == LifecycleReason::SelectionRequired)
    );
    let mut control = harness.control();
    let before = overview(&mut control);
    assert_eq!(before.pinned_device_id, None);
    let g27 = before
        .wheels
        .iter()
        .find(|w| w.model == WheelModel::G27)
        .unwrap()
        .device_id;
    let after = control.select_wheel(g27).unwrap();
    assert!(after.revision > before.revision);
    harness.wait_ready();
    let ready = overview(&mut control);
    assert!(ready.device_ready);
    assert!(
        ready
            .wheels
            .iter()
            .any(|w| w.device_id == g27 && w.is_selected && w.is_ready)
    );
}

// ---------------------------------------------------------- input monitor

#[test]
fn input_monitor_has_one_owner_and_reports_snapshots() {
    let hid = FakeHid {
        input: FakeInputReader::new(),
        ..FakeHid::synthetic_wheel()
    };
    let harness = Builder::new(hid).start();
    harness.wait_ready();
    let mut owner = harness.control();
    let mut other = harness.control();
    owner.start_input_monitor().unwrap();
    owner.start_input_monitor().unwrap();
    let (code, kind, _) = broker_error(other.start_input_monitor());
    assert_eq!(
        (code, kind),
        (ResultCode::Conflict, ErrorKind::InputMonitorBusy)
    );

    harness.hid.input.push_report(input_report(
        1,
        &[
            (0x01, 0x30, 16_383, 0, 16_383),
            (0x01, 0x31, 0, 0, 255),
            (0x01, 0x39, 8, 0, 7),
        ],
        &[2],
    ));
    let mut latest = None;
    assert!(eventually(|| {
        if let Ok(Some(snapshot)) = other.input_snapshot(0)
            && !snapshot.axes.is_empty()
        {
            latest = Some(snapshot);
            true
        } else {
            false
        }
    }));
    let snapshot = latest.unwrap();
    assert!(snapshot.is_monitoring);
    assert_eq!(snapshot.pressed_buttons, vec![2]);
    let names: Vec<&str> = snapshot.axes.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["Steering", "Y axis", "Hat switch"]);
    assert_eq!(snapshot.axes[0].normalized_value, 1.0);
    assert_eq!(other.input_snapshot(snapshot.sequence).unwrap(), None);
    assert_eq!(harness.hid.input.open_count(), 1);

    // The owner disconnects: the monitor is released and stops reading.
    drop(owner);
    assert!(eventually(|| other.start_input_monitor().is_ok()));
    other.stop_input_monitor().unwrap();
    let stopped = other.input_snapshot(0).unwrap().unwrap();
    assert!(!stopped.is_monitoring);
    assert!(eventually(|| harness.hid.input.live_streams() == 0));
}

#[test]
fn input_monitor_reports_reader_errors() {
    let hid = FakeHid {
        input: FakeInputReader::new(),
        ..FakeHid::synthetic_wheel()
    };
    hid.input
        .push_error(logicontrol_hid::HidError::NotConnected);
    let harness = Builder::new(hid).start();
    harness.wait_ready();
    let mut control = harness.control();
    control.start_input_monitor().unwrap();
    assert!(eventually(|| control
        .input_snapshot(0)
        .unwrap()
        .is_some_and(|s| s.error.is_some() && !s.is_monitoring)));
}

// ------------------------------------------------------------- force test

#[test]
fn force_test_refusals_have_specific_kinds() {
    // No wheel.
    let harness = Builder::new(FakeHid::new()).start();
    let mut control = harness.control();
    let request = ForceTestRequest {
        wheel_configuration_id: ConfigurationId(uuid::Uuid::nil()),
        direction: ForceTestDirection::Left,
        model: WheelModel::DrivingForceGT,
        vendor_id: 0x046D,
        product_id: 0xC29A,
        revision: 0x1326,
    };
    let (code, kind, _) = broker_error(control.set_force_test(&request));
    assert_eq!(
        (code, kind),
        (ResultCode::DeviceNotReady, ErrorKind::WheelNotReady)
    );
    drop(harness);

    // Two wheels, none selected.
    let hid = FakeHid::synthetic_wheel();
    hid.enumerator
        .add_device(devices::native(WheelModel::G27, "g27"));
    let harness = Builder::new(hid).start();
    assert!(
        harness
            .host()
            .wait_for_devices(WAIT, |s| s.candidates.len() == 2
                && s.lifecycle_reason == LifecycleReason::SelectionRequired)
    );
    let mut control = harness.control();
    let (_, kind, _) = broker_error(control.set_force_test(&request));
    assert_eq!(kind, ErrorKind::AmbiguousWheel);
    drop(harness);

    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    let good = force_request(&harness, ForceTestDirection::Left);
    for (field, mutate) in [
        (
            "productId",
            Box::new(|r: &mut ForceTestRequest| r.product_id = 0xC294)
                as Box<dyn Fn(&mut ForceTestRequest)>,
        ),
        (
            "revision",
            Box::new(|r: &mut ForceTestRequest| r.revision = 0x1300),
        ),
        (
            "model",
            Box::new(|r: &mut ForceTestRequest| r.model = WheelModel::G27),
        ),
        (
            "wheelConfigurationId",
            Box::new(|r: &mut ForceTestRequest| {
                r.wheel_configuration_id = ConfigurationId(uuid::Uuid::nil())
            }),
        ),
    ] {
        let mut request = good;
        mutate(&mut request);
        let (code, kind, got) = broker_error(control.set_force_test(&request));
        assert_eq!(
            (code, kind),
            (
                ResultCode::InvalidArgument,
                ErrorKind::ForceTestIdentityMismatch
            )
        );
        assert_eq!(got.as_deref(), Some(field));
    }
    let provider = harness.provider();
    let (code, kind, _) = broker_error(control.set_force_test(&good));
    assert_eq!(
        (code, kind),
        (ResultCode::Conflict, ErrorKind::ProviderActive)
    );
    drop(provider);
    assert!(eventually(
        || harness.host().cached_status().session_count == 0
    ));
    control.emergency_stop().unwrap();
    let (code, kind, _) = broker_error(control.set_force_test(&good));
    assert_eq!(
        (code, kind),
        (
            ResultCode::EmergencyStopLatched,
            ErrorKind::EmergencyStopLatched
        )
    );
    control.reset_emergency_stop().unwrap();
    assert_eq!(control.set_force_test(&good).unwrap().lease_ms, 350);
}

/// Starts the test, lets it ramp so force reaches the wheel, and returns the
/// write-log index after the force.
fn start_force_test(
    harness: &TestBroker,
    control: &mut logicontrol_client::PipeControlClient,
) -> usize {
    let mark = harness.writes().len();
    control
        .set_force_test(&force_request(harness, ForceTestDirection::Right))
        .unwrap();
    harness.advance(Micros::from_millis(100));
    control
        .set_force_test(&force_request(harness, ForceTestDirection::Right))
        .unwrap();
    assert!(
        harness.wait_writes(|w| w[mark..].iter().any(|r| r[1] == 0x11)),
        "{:02x?}",
        harness.writes()
    );
    harness.writes().len()
}

fn assert_stop_all_after(harness: &TestBroker, mark: usize) {
    assert!(
        harness.wait_writes(|w| w[mark..].iter().any(|r| is_stop_all(r))),
        "{:02x?}",
        &harness.writes()[mark..]
    );
}

#[test]
fn force_test_start_renew_and_stop() {
    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    let mark = start_force_test(&harness, &mut control);
    assert_eq!(
        control
            .set_force_test(&force_request(&harness, ForceTestDirection::Stop))
            .unwrap()
            .lease_ms,
        0
    );
    assert_stop_all_after(&harness, mark);
    assert!(eventually(|| has_diagnostic(
        harness.host(),
        "force-test",
        "started"
    )));
}

#[test]
fn force_test_lease_expires_on_the_clock() {
    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    let mark = start_force_test(&harness, &mut control);
    harness.advance(Micros::from_millis(400));
    assert_stop_all_after(&harness, mark);
    assert!(eventually(|| !harness
        .host()
        .cached_status()
        .force_test_active));
}

#[test]
fn force_test_ends_when_a_provider_connects() {
    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    let mark = start_force_test(&harness, &mut control);
    let _provider = harness.provider();
    assert_stop_all_after(&harness, mark);
}

#[test]
fn force_test_ends_on_emergency_stop() {
    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    let mark = start_force_test(&harness, &mut control);
    control.emergency_stop().unwrap();
    assert_stop_all_after(&harness, mark);
}

#[test]
fn force_test_ends_when_its_connection_closes() {
    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    let mark = start_force_test(&harness, &mut control);
    drop(control);
    assert_stop_all_after(&harness, mark);
}

#[test]
fn force_test_ends_on_wheel_removal() {
    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    let mark = start_force_test(&harness, &mut control);
    harness.hid.enumerator.remove_device(DFGT_PATH);
    harness.hid.notifications.trigger();
    assert_stop_all_after(&harness, mark);
    harness.wait_not_ready();
}

// -------------------------------------------------- info, limits, instance

#[test]
fn broker_info_diagnostics_and_events() {
    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    let info = control.broker_info().unwrap();
    assert!(info.fake_hid);
    assert!(!info.soft_stop_enabled);
    assert_eq!(info.pid, std::process::id());
    assert!(info.profile_store_path.ends_with("profiles.v2.json"));
    let diagnostics = control.diagnostics().unwrap();
    assert_eq!(diagnostics.operating_system, "Test OS");
    assert_eq!(diagnostics.memory_integrity_enabled, Some(true));
    assert!(!diagnostics.recent_events.is_empty());
    let page = control
        .diagnostic_events(&DiagnosticPageRequest {
            offset: 0,
            count: 5,
            min_severity: None,
        })
        .unwrap();
    assert!(page.entries.len() <= 5 && page.total_count > 0);
    let (_, kind, field) = broker_error(control.diagnostic_events(&DiagnosticPageRequest {
        offset: 0,
        count: 0,
        min_severity: None,
    }));
    assert_eq!(kind, ErrorKind::MalformedRequest);
    assert_eq!(field.as_deref(), Some("count"));
    assert!(has_diagnostic(harness.host(), "lifecycle", "started"));
    // A payload on an empty request is malformed (and counted).
    let mut raw = raw_control(&harness.instance);
    let response = raw.request(opcode::GET_BROKER_INFO, b"{}", WAIT).unwrap();
    assert_eq!(
        response.error_body().unwrap().unwrap().kind,
        ErrorKind::MalformedRequest
    );
}

#[test]
fn connection_limits_are_enforced() {
    let harness = TestBroker::synthetic();
    let providers: Vec<FakeProvider> = (0..32).map(|_| harness.provider()).collect();
    match harness.try_provider() {
        Err(ConnectError::ConnectionLimit { .. }) => {}
        other => panic!("33rd provider: {:?}", other.err()),
    }
    drop(providers);
    let controls: Vec<_> = (0..8).map(|_| raw_control(&harness.instance)).collect();
    let name = harness.host().control_pipe().clone();
    match logicontrol_ipc::ClientConnection::connect_with_deadline(
        &name,
        &logicontrol_client::control_hello(),
        WAIT,
        WAIT,
    ) {
        Err(ConnectError::ConnectionLimit { .. }) => {}
        other => panic!("9th control connection: {:?}", other.err()),
    }
    drop(controls);
    assert!(eventually(|| harness.host().open_connections() == 0));
}

#[test]
fn hello_must_arrive_in_time() {
    let harness = Builder::new(FakeHid::synthetic_wheel())
        .options(|o| o.session.hello_deadline = Duration::from_millis(200))
        .start();
    let mut raw =
        logicontrol_ipc::testing::RawClient::connect(harness.host().provider_pipe(), WAIT).unwrap();
    assert!(raw.expect_eof(WAIT));
}

#[test]
fn a_second_broker_on_the_same_instance_is_refused_without_touching_hid() {
    let harness = TestBroker::synthetic();
    let second_hid = FakeHid::synthetic_wheel();
    let mut builder = Builder::new(second_hid);
    builder.instance = Some(harness.instance.clone());
    match builder.try_start() {
        Err((StartError::AlreadyRunning, hid)) => {
            assert_eq!(hid.enumerator.call_count(), 0);
            assert_eq!(hid.transports.open_count(), 0);
        }
        Err((other, _)) => panic!("{other}"),
        Ok(_) => panic!("a second broker started"),
    }
    let mut control = harness.control();
    assert!(overview(&mut control).device_ready);
}

#[test]
fn every_thread_is_joined_after_shutdown() {
    let mut harness = TestBroker::synthetic();
    let mut control = harness.control();
    control.start_input_monitor().unwrap();
    let mut provider = harness.provider();
    provider.play_constant(1_000);
    let _c2 = harness.control();
    let host = harness.shutdown();
    let stats = host.thread_stats();
    assert_eq!(stats.live(), 0, "{stats:?}");
    assert!(stats.spawned(ThreadKind::Connection) >= 3);
    assert_eq!(stats.spawned(ThreadKind::Accept), 2);
}
