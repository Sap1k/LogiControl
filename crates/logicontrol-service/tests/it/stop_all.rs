// SPDX-License-Identifier: GPL-3.0-or-later

//! The end-to-end vertical slice and every StopAll path, proven on the fake
//! transport's ordered output log.

mod common;

use common::*;
use logicontrol_client::{ClientError, ControlApi};
use logicontrol_common::Micros;
use logicontrol_hid::HidError;
use logicontrol_hid::testing::synthetic_wheel_device;
use logicontrol_ipc::ConnectError;
use logicontrol_protocol::ipc::provider::{ProviderRequest, StartEffectRequest};
use logicontrol_protocol::ipc::{ResultCode, opcode};
use logicontrol_service::ShutdownReason;

/// The last successful write is StopAll and every transport is closed.
fn assert_stop_all_last_and_closed(harness: &TestBroker) {
    let writes = harness.writes();
    assert!(
        writes.last().is_some_and(|r| is_stop_all(r)),
        "last write is not StopAll: {:02x?}",
        writes.last()
    );
    assert!(harness.hid.transports.opened().iter().all(|t| t.dropped));
}

/// Index of the first StopAll at or after `from`.
fn stop_all_after(writes: &[Vec<u8>], from: usize) -> Option<usize> {
    writes
        .iter()
        .skip(from)
        .position(|r| is_stop_all(r))
        .map(|i| i + from)
}

#[test]
fn end_to_end_constant_force_reaches_the_wheel() {
    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    let overview = overview(&mut control);
    assert!(overview.device_ready);
    assert_eq!(overview.wheels.len(), 1);
    assert!(overview.wheels[0].is_ready);

    let mut provider = harness.provider();
    assert_ne!(provider.session_id, 0);
    assert_eq!(provider.bind(DFGT_PATH), ResultCode::Ok);
    let handle = provider.upsert_constant(5_000).unwrap();
    assert_ne!(handle, 0);
    let before = harness.writes().len();
    assert_eq!(provider.start(handle), ResultCode::Ok);
    let expected = expected_constant_start(5_000);
    assert!(
        harness.wait_writes(|w| w[before..].contains(&expected)),
        "{:02x?}",
        harness.writes()
    );
    assert_eq!(provider.stop(handle), ResultCode::Ok);
    assert_eq!(
        provider.status(&ProviderRequest::DestroyEffect { handle }),
        ResultCode::Ok
    );
    provider.goodbye();
    assert!(eventually(
        || harness.host().cached_status().session_count == 0
    ));
}

#[test]
fn normal_shutdown_writes_stop_all_last_and_closes_the_transport() {
    let mut harness = TestBroker::synthetic();
    let mut provider = harness.provider();
    provider.play_constant(4_000);
    let host = harness.shutdown();
    assert!(host.is_shut_down());
    assert_stop_all_last_and_closed(&harness);
    assert_eq!(host.thread_stats().live(), 0, "{:?}", host.thread_stats());
    // Nothing more is written afterwards.
    let count = harness.records().len();
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(harness.records().len(), count);
}

#[test]
fn control_shutdown_drains_and_stops_the_host() {
    let harness = TestBroker::synthetic();
    let mut provider = harness.provider();
    provider.play_constant(4_000);
    let mut control = harness.control();
    control.shutdown("test").unwrap();
    assert_eq!(
        harness.host().wait_timeout(WAIT),
        Some(ShutdownReason::ControlRequest("test".into()))
    );
    harness.host().shutdown();
    assert!(harness.host().is_shut_down());
    assert_stop_all_last_and_closed(&harness);
    assert_eq!(harness.host().thread_stats().live(), 0);
}

#[test]
fn provider_disconnect_mid_effect_stops_the_wheel() {
    let harness = TestBroker::synthetic();
    let mut provider = harness.provider();
    provider.play_constant(4_000);
    let mark = harness.writes().len();
    drop(provider);
    assert!(harness.wait_writes(|w| stop_all_after(w, mark).is_some()));
    assert!(eventually(|| {
        let status = harness.host().cached_status();
        status.owner.is_none() && status.session_count == 0
    }));
}

#[test]
fn provider_hang_expires_the_lease() {
    let harness = TestBroker::synthetic();
    let mut provider = harness.provider();
    let handle = provider.play_constant(4_000);
    let mark = harness.writes().len();
    harness.advance(Micros::from_millis(400));
    assert!(harness.wait_writes(|w| stop_all_after(w, mark).is_some()));
    assert!(eventually(|| harness
        .host()
        .cached_status()
        .owner
        .is_none()));
    assert!(eventually(|| has_diagnostic(
        harness.host(),
        "sessions",
        "stopped responding"
    )));
    // The session is gone: the next request is answered SessionLost and the
    // connection is closed.
    assert_eq!(provider.start(handle), ResultCode::SessionLost);
}

#[test]
fn invalid_input_never_changes_output_and_three_violations_close() {
    let harness = TestBroker::synthetic();
    let mut provider = harness.provider();
    provider.play_constant(4_000);
    let expected = expected_constant_start(4_000);
    assert!(harness.wait_writes(|w| w.contains(&expected)));
    let mark = harness.records().len();
    let write_mark = harness.writes().len();
    // Values (not counted).
    assert_eq!(
        provider.status(&ProviderRequest::SetGain { gain: 10_001 }),
        ResultCode::InvalidArgument
    );
    assert_eq!(
        provider.status(&ProviderRequest::DeviceCommand { command: 6 }),
        ResultCode::InvalidArgument
    );
    let bad_start = ProviderRequest::StartEffect(StartEffectRequest {
        handle: 1,
        iterations: 0,
        flags: 0,
    });
    assert_eq!(provider.status(&bad_start), ResultCode::InvalidArgument);
    let bad_flags = ProviderRequest::StartEffect(StartEffectRequest {
        handle: 1,
        iterations: 1,
        flags: 8,
    });
    assert_eq!(provider.status(&bad_flags), ResultCode::InvalidArgument);
    assert_eq!(
        harness.records().len(),
        mark,
        "a value error changed output"
    );
    // Shapes (counted).
    assert_eq!(
        provider.raw(opcode::START_EFFECT, &[1, 2, 3]).status,
        ResultCode::ProtocolError
    );
    assert_eq!(
        provider.raw(opcode::SET_GAIN, &[]).status,
        ResultCode::ProtocolError
    );
    assert_eq!(
        harness.records().len(),
        mark,
        "a shape error changed output"
    );
    assert_eq!(
        provider.raw(opcode::SET_GAIN, &[0; 5]).status,
        ResultCode::ProtocolError
    );
    // The third closed the connection: the provider died, so its effect stops.
    assert!(
        provider
            .connection
            .request(opcode::HEARTBEAT, &[], WAIT)
            .is_err()
    );
    let after: Vec<_> = harness.records()[mark..]
        .iter()
        .map(|r| r.report.clone())
        .collect();
    assert!(
        after
            .iter()
            .all(|r| is_stop_all(r) || r[1] == 0x13 || r[1] == 0xF5 || r[1] == 0xFE),
        "invalid input changed output: {after:02x?}"
    );
    assert!(harness.wait_writes(|w| stop_all_after(w, write_mark).is_some()));
}

#[test]
fn oversize_frame_is_refused_without_reading_it() {
    let harness = TestBroker::synthetic();
    let name = harness.host().provider_pipe().clone();
    let mut raw = logicontrol_ipc::testing::RawClient::connect(&name, WAIT).unwrap();
    let hello = provider_hello().encode();
    raw.send(
        &logicontrol_protocol::ipc::frame::FrameHeader::request(opcode::HELLO, 40, 1),
        &hello,
        WAIT,
    )
    .unwrap();
    let (header, _) = raw.read_frame(WAIT).unwrap();
    assert_eq!(header.status, 0);
    raw.send(
        &logicontrol_protocol::ipc::frame::FrameHeader::request(opcode::UPSERT_EFFECT, 30_000, 2),
        &[],
        WAIT,
    )
    .unwrap();
    let (header, _) = raw.read_frame(WAIT).unwrap();
    assert_eq!(header.status, ResultCode::ProtocolError as i32);
    assert!(raw.expect_eof(WAIT));
}

#[test]
fn device_removal_resets_effects_and_reattach_works() {
    let harness = TestBroker::synthetic();
    let mut provider = harness.provider();
    let handle = provider.play_constant(4_000);
    let mark = harness.writes().len();
    assert!(harness.hid.enumerator.remove_device(DFGT_PATH));
    harness.hid.notifications.trigger();
    harness.wait_not_ready();
    assert!(harness.wait_writes(|w| stop_all_after(w, mark).is_some()));
    assert!(harness.hid.transports.opened().iter().all(|t| t.dropped));
    assert_eq!(provider.start(handle), ResultCode::DeviceNotReady);
    assert_eq!(provider.bind(DFGT_PATH), ResultCode::DeviceNotReady);
    // Effects were reset: the old handle is stale.
    assert_eq!(
        provider.status(&ProviderRequest::QueryEffectStatus { handle }),
        ResultCode::NotFound
    );

    harness.hid.enumerator.add_device(synthetic_wheel_device());
    harness.hid.notifications.trigger();
    harness.wait_ready();
    let mark = harness.writes().len();
    let handle = provider.play_constant(5_000);
    let expected = expected_constant_start(5_000);
    assert!(harness.wait_writes(|w| w[mark..].contains(&expected)));
    assert_eq!(provider.stop(handle), ResultCode::Ok);
}

#[test]
fn output_write_fault_resets_and_recovers_on_rescan() {
    let harness = TestBroker::synthetic();
    let opened = harness.hid.transports.open_count();
    let mut provider = harness.provider();
    assert_eq!(provider.bind(DFGT_PATH), ResultCode::Ok);
    let handle = provider.upsert_constant(4_000).unwrap();
    harness
        .hid
        .transports
        .control(DFGT_PATH)
        .fail_next_write(HidError::NotConnected);
    let _ = provider.start(handle);
    assert!(
        harness
            .hid
            .transports
            .log()
            .wait_until(WAIT, |r| r.iter().any(|r| r.outcome.is_err()))
    );
    assert!(eventually(|| has_diagnostic(
        harness.host(),
        "output",
        "faulted"
    )));
    // The fault path reattaches through a rescan with a new transport.
    assert!(eventually(|| harness.hid.transports.open_count() > opened));
    harness.wait_ready();
    let mark = harness.writes().len();
    provider.play_constant(5_000);
    let expected = expected_constant_start(5_000);
    assert!(harness.wait_writes(|w| w[mark..].contains(&expected)));
}

#[test]
fn runtime_fault_stops_output_refuses_sessions_and_keeps_control() {
    let harness = TestBroker::synthetic();
    let mut provider = harness.provider();
    provider.play_constant(4_000);
    let mark = harness.writes().len();
    harness.host().inject_runtime_panic();
    assert!(eventually(|| harness.host().is_runtime_faulted()));
    assert!(harness.wait_writes(|w| stop_all_after(w, mark).is_some()));
    // The device layer was told to drop the pump: transport closed.
    assert!(eventually(|| harness
        .hid
        .transports
        .opened()
        .first()
        .is_some_and(|t| t.dropped)));
    match harness.try_provider() {
        Err(ConnectError::Refused { status, .. }) => assert_eq!(status, ResultCode::InternalError),
        other => panic!("provider admitted after a runtime fault: {:?}", other.err()),
    }
    let mut control = harness.control();
    let overview = control.overview(None).unwrap().unwrap();
    assert!(overview.revision > 0);
    control.emergency_stop().unwrap();
    assert!(control.broker_info().is_ok());
    assert!(has_diagnostic(harness.host(), "runtime", "failed"));
}

#[test]
fn emergency_stop_latches_until_confirmed_reset() {
    let harness = TestBroker::synthetic();
    let mut provider = harness.provider();
    let handle = provider.play_constant(4_000);
    let mark = harness.writes().len();
    let mut control = harness.control();
    control.emergency_stop().unwrap();
    control.emergency_stop().unwrap();
    assert!(harness.wait_writes(|w| stop_all_after(w, mark).is_some()));
    assert_eq!(provider.start(handle), ResultCode::EmergencyStopLatched);
    assert!(matches!(
        harness.try_provider(),
        Err(ConnectError::EmergencyStopLatched { .. })
    ));
    assert!(overview(&mut control).emergency_stop_latched);
    // Survives reconnects.
    drop(control);
    let mut control = harness.control();
    assert!(overview(&mut control).emergency_stop_latched);
    // Reset needs confirmation.
    let mut raw = raw_control(&harness.instance);
    let response = raw
        .request(opcode::RESET_EMERGENCY_STOP, br#"{"confirm":false}"#, WAIT)
        .unwrap();
    assert_eq!(response.status, ResultCode::InvalidArgument);
    let body = response.error_body().unwrap().unwrap();
    assert_eq!(
        body.kind,
        logicontrol_protocol::ipc::ErrorKind::ConfirmationRequired
    );
    assert_eq!(body.field, "confirm");
    control.reset_emergency_stop().unwrap();
    assert!(!overview(&mut control).emergency_stop_latched);
    assert_eq!(provider.start(handle), ResultCode::Ok);
    assert!(harness.try_provider().is_ok());
    assert!(has_diagnostic(harness.host(), "safety", "Emergency Stop"));
}

#[test]
fn shutdown_while_idle_still_ends_with_stop_all() {
    let mut harness = TestBroker::synthetic();
    let _ = harness.shutdown();
    assert_stop_all_last_and_closed(&harness);
}

#[test]
fn errors_reach_the_control_client_as_kinds() {
    let harness = TestBroker::synthetic();
    let mut control = harness.control();
    match control.reset_emergency_stop() {
        Ok(()) => {}
        Err(ClientError::Broker { .. }) => {
            panic!("a confirmed reset while not latched must succeed")
        }
        Err(other) => panic!("{other}"),
    }
}
