// SPDX-License-Identifier: GPL-3.0-or-later

//! Request dispatch on both pipes: roles, binding, selection, limits and
//! malformed frames, against the real host over real pipes. The cases follow
//! the legacy `BrokerRequestDispatcherTests.cs` (14 tests), in IPC v2 terms.

mod common;

use common::*;
use logicontrol_client::{ClientError, ControlApi};
use logicontrol_common::DeviceId;
use logicontrol_hid::testing::{FakeHid, devices};
use logicontrol_ipc::testing::RawClient;
use logicontrol_ipc::{ClientConnection, PipeName};
use logicontrol_protocol::ipc::frame::FrameHeader;
use logicontrol_protocol::ipc::provider::ProviderRequest;
use logicontrol_protocol::ipc::{ErrorKind, ResultCode, Role, opcode};
use logicontrol_protocol::{LifecycleReason, WheelModel};
use std::time::Duration;

fn two_wheels() -> TestBroker {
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
    harness
}

#[test]
fn hello_bind_upsert_and_start_are_acknowledged() {
    let harness = TestBroker::synthetic();
    let mut provider = harness.provider();
    assert_ne!(provider.session_id, 0);
    assert_eq!(provider.bind(DFGT_PATH), ResultCode::Ok);
    let handle = provider.upsert_constant(2_500).unwrap();
    assert_ne!(handle, 0);
    let start =
        ProviderRequest::StartEffect(logicontrol_protocol::ipc::provider::StartEffectRequest {
            handle,
            iterations: 1,
            flags: 2,
        });
    assert_eq!(provider.status(&start), ResultCode::Ok);
}

#[test]
fn start_is_rejected_until_device_binding_is_ready() {
    let harness = Builder::new(FakeHid::new()).start();
    let mut provider = harness.provider();
    assert_eq!(provider.bind("x"), ResultCode::DeviceNotReady);
    assert_eq!(provider.start(1), ResultCode::DeviceNotReady);
    let response = provider.send(&ProviderRequest::StopEffect { handle: 1 });
    assert_eq!(
        response.error_body().unwrap().unwrap().kind,
        ErrorKind::WheelNotReady
    );
}

#[test]
fn effect_mutation_is_rejected_before_successful_binding() {
    let harness = TestBroker::synthetic();
    let mut provider = harness.provider();
    assert_eq!(
        provider.upsert_constant(1_000),
        Err(ResultCode::DeviceNotReady)
    );
}

#[test]
fn start_is_rejected_if_device_is_removed_after_successful_binding() {
    let harness = TestBroker::synthetic();
    let mut provider = harness.provider();
    assert_eq!(provider.bind(DFGT_PATH), ResultCode::Ok);
    let handle = provider.upsert_constant(1_000).unwrap();
    harness.hid.enumerator.remove_device(DFGT_PATH);
    harness.hid.notifications.trigger();
    harness.wait_not_ready();
    assert_eq!(provider.start(handle), ResultCode::DeviceNotReady);
}

#[test]
fn malformed_version_flags_and_payload_are_rejected() {
    let harness = TestBroker::synthetic();
    let name = harness.host().provider_pipe().clone();
    // Major 3 Hello: VersionMismatch with the broker's own major in the header.
    let mut raw = RawClient::connect(&name, WAIT).unwrap();
    let mut header = FrameHeader::request(opcode::HELLO, 40, 1);
    header.major = 3;
    let mut hello = provider_hello();
    hello.proto_major = 3;
    raw.send(&header, &hello.encode(), WAIT).unwrap();
    let (reply, _) = raw.read_frame(WAIT).unwrap();
    assert_eq!(reply.status, ResultCode::VersionMismatch as i32);
    assert_eq!(reply.major, 2);
    assert!(raw.expect_eof(WAIT));

    // Non-zero request flags: ProtocolError.
    let mut provider = harness.provider();
    let mut raw = RawClient::connect(&name, WAIT).unwrap();
    raw.send(
        &FrameHeader::request(opcode::HELLO, 40, 1),
        &provider_hello().encode(),
        WAIT,
    )
    .unwrap();
    let _ = raw.read_frame(WAIT).unwrap();
    let mut flagged = FrameHeader::request(opcode::HEARTBEAT, 0, 2);
    flagged.flags = 4;
    raw.send(&flagged, &[], WAIT).unwrap();
    let (reply, _) = raw.read_frame(WAIT).unwrap();
    assert_eq!(reply.status, ResultCode::ProtocolError as i32);

    // A payload on an empty request: ProtocolError (shape).
    assert_eq!(
        provider.raw(opcode::HEARTBEAT, &[1]).status,
        ResultCode::ProtocolError
    );
    assert_eq!(provider.status(&ProviderRequest::Heartbeat), ResultCode::Ok);
}

#[test]
fn older_minor_client_is_accepted_with_negotiated_minor() {
    let harness = TestBroker::synthetic();
    let name = PipeName::for_current_user(Role::Provider, Some(&harness.instance)).unwrap();
    let mut hello = provider_hello();
    hello.proto_minor = 0;
    let (_, response) = ClientConnection::connect_with_deadline(&name, &hello, WAIT, WAIT).unwrap();
    assert_eq!(response.negotiated_minor, 0);
    assert_eq!(response.lease_ms, 350);
    assert_eq!(response.heartbeat_ms, 100);
    assert_eq!(response.max_payload, 20 * 1024);
}

#[test]
fn provider_role_cannot_call_control_operations() {
    let harness = TestBroker::synthetic();
    let mut provider = harness.provider();
    for op in [
        opcode::GET_OVERVIEW,
        opcode::EMERGENCY_STOP,
        opcode::SHUTDOWN,
    ] {
        assert_eq!(
            provider.raw(op, &[]).status,
            ResultCode::WrongRole,
            "{op:#06x}"
        );
        // Rule 5 replies count: reconnect to keep going.
        provider = harness.provider();
    }
    assert!(!harness.host().cached_status().emergency_stop_latched);
}

#[test]
fn force_test_requires_the_control_role() {
    let harness = TestBroker::synthetic();
    let mut provider = harness.provider();
    let response = provider.raw(opcode::SET_FORCE_TEST, b"{}");
    assert_eq!(response.status, ResultCode::WrongRole);
}

#[test]
fn control_role_cannot_issue_provider_operations_or_consume_sessions() {
    let harness = TestBroker::synthetic();
    for op in [
        opcode::BIND_DEVICE,
        opcode::HEARTBEAT,
        opcode::VALIDATE_EFFECT,
        opcode::UPSERT_EFFECT,
        opcode::START_EFFECT,
        opcode::STOP_EFFECT,
        opcode::DESTROY_EFFECT,
        opcode::SET_GAIN,
        opcode::DEVICE_COMMAND,
    ] {
        let mut raw = raw_control(&harness.instance);
        assert_eq!(
            raw.request(op, &[], WAIT).unwrap().status,
            ResultCode::WrongRole
        );
    }
    let mut control = harness.control();
    assert_eq!(overview(&mut control).provider_session_count, 0);
}

#[test]
fn binding_requires_the_selected_ready_path_and_selection_change_invalidates_it() {
    let harness = two_wheels();
    let mut control = harness.control();
    let snapshot = harness.host().device_snapshot();
    let dfgt = snapshot
        .candidates
        .iter()
        .find(|c| c.device_path == DFGT_PATH)
        .unwrap()
        .device_id;
    let g27 = snapshot
        .candidates
        .iter()
        .find(|c| c.device_path != DFGT_PATH)
        .unwrap()
        .device_id;
    control.select_wheel(Some(dfgt)).unwrap();
    harness.wait_ready();
    let mut provider = harness.provider();
    assert_eq!(provider.bind("path-invented"), ResultCode::DeviceNotReady);
    assert_eq!(provider.bind("FAKE-HID"), ResultCode::Ok);
    let handle = provider.upsert_constant(1_000).unwrap();
    control.select_wheel(Some(g27)).unwrap();
    assert!(
        harness
            .host()
            .wait_for_devices(WAIT, |s| s.selected_device == Some(g27) && s.ready)
    );
    assert_eq!(provider.start(handle), ResultCode::DeviceNotReady);
}

#[test]
fn overview_lists_wheels_and_select_is_bounded() {
    let harness = two_wheels();
    let mut control = harness.control();
    let overview = overview(&mut control);
    assert_eq!(overview.wheels.len(), 2);
    assert!(!overview.device_ready);
    assert_eq!(
        overview.lifecycle_reason,
        LifecycleReason::SelectionRequired
    );
    assert!(overview.wheels.iter().all(|w| w.device_id.is_some()));
    match control.select_wheel(DeviceId::new(999)) {
        Err(ClientError::Broker { code, kind, .. }) => {
            assert_eq!(code, ResultCode::NotFound);
            assert_eq!(kind, ErrorKind::WheelNotFound);
        }
        other => panic!("{other:?}"),
    }
    let mut raw = raw_control(&harness.instance);
    let response = raw
        .request(opcode::SELECT_WHEEL, br#"{"deviceId":"seven"}"#, WAIT)
        .unwrap();
    assert_eq!(response.status, ResultCode::InvalidArgument);
    assert_eq!(
        response.error_body().unwrap().unwrap().kind,
        ErrorKind::MalformedRequest
    );
    let chosen = overview.wheels[1].device_id;
    let selected = control.select_wheel(chosen).unwrap();
    assert_eq!(selected.pinned_device_id, chosen);
    assert!(chosen.is_some());
    harness.wait_ready();
}

#[test]
fn status_and_emergency_stop_are_global_control_operations() {
    let harness = TestBroker::synthetic();
    let mut provider = harness.provider();
    provider.play_constant(1_000);
    let mut control = harness.control();
    let overview = overview(&mut control);
    assert_eq!(overview.provider_session_count, 1);
    assert_eq!(overview.downloaded_effect_count, 1);
    assert!(overview.has_active_effects);
    control.emergency_stop().unwrap();
    assert!(eventually(|| harness
        .host()
        .cached_status()
        .owner
        .is_none()));
}

#[test]
fn telemetry_without_output_reports_zero_output_counters() {
    let harness = Builder::new(FakeHid::new()).start();
    let mut control = harness.control();
    for _ in 0..10 {
        let telemetry = control.telemetry().unwrap();
        assert_eq!(telemetry.hid_submissions, 0);
        assert_eq!(telemetry.write_failures, 0);
        assert_eq!(telemetry.barrier_publications, 0);
    }
}

#[test]
fn truncated_declared_payload_closes_the_connection() {
    let harness = Builder::new(FakeHid::synthetic_wheel())
        .options(|o| o.session.io_timeout = Duration::from_millis(300))
        .start();
    let name = harness.host().provider_pipe().clone();
    let mut raw = RawClient::connect(&name, WAIT).unwrap();
    raw.send(
        &FrameHeader::request(opcode::HELLO, 40, 1),
        &provider_hello().encode(),
        WAIT,
    )
    .unwrap();
    let _ = raw.read_frame(WAIT).unwrap();
    raw.send(&FrameHeader::request(opcode::SET_GAIN, 4, 2), &[1], WAIT)
        .unwrap();
    assert!(raw.expect_eof(WAIT));
}
