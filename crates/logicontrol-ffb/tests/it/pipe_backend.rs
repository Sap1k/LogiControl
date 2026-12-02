// SPDX-License-Identifier: GPL-3.0-or-later

//! The IPC v2 provider-pipe backend against scripted brokers on real named
//! pipes, directly and through the COM driver object.
//!
//! Every server uses a fresh unique instance name (never the production pipe).
//! Time-dependent behaviour (negative cache, heartbeat idle check) runs on a
//! `ManualClock`; the few real-time waits only give threads a chance to act
//! and use loose bounds.

use crate::common::{
    Action, BROKER_DEVICE_FLAGS, ConstantEffect, Driver, RecordedRequest, ScriptedServer,
    driver_from, effect_id, opcodes, start_broker,
};
use logicontrol_common::{ManualClock, Micros, MonotonicClock};
use logicontrol_ffb::backend::{BackendFactory, ProviderBackend};
use logicontrol_ffb::hresult::{
    DIERR_DEVICEFULL, DIERR_INPUTLOST, DIERR_INVALIDPARAM, DIERR_NOTDOWNLOADED,
    DIERR_OTHERAPPHASPRIO, DIERR_UNSUPPORTED, E_FAIL, HRESULT, S_OK,
};
use logicontrol_ffb::marshal::default_definition;
use logicontrol_ffb::pipe::{
    Endpoint, Incompatibility, LinkState, NEGATIVE_CACHE, PipeBackend, PipeBackendConfig,
    PipeBackendFactory,
};
use logicontrol_ipc::InstanceName;
use logicontrol_ipc::testing::unique_instance;
use logicontrol_protocol::ipc::frame::FrameHeader;
use logicontrol_protocol::ipc::hello::{HELLO_BUILD_ID, HelloRequest, VERSION};
use logicontrol_protocol::ipc::provider::{EffectRequest, ProviderRequest};
use logicontrol_protocol::ipc::{Arch, ErrorKind, ResultCode, Role, StartFlags, opcode};
use logicontrol_protocol::model::{
    EffectDefinition, EffectParameters, EffectPlaybackState, EffectUpdateMask,
    ProviderDeviceCommand,
};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Devices::HumanInterfaceDevice::{DIEP_ALLPARAMS, DISFFC_STOPALL};

const PATH: &str =
    r"\\?\hid#vid_046d&pid_c29a&mi_00#7&2a5f3c1&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
const EXTERNAL_ID: u32 = 1;
/// Heartbeat interval in tests driven by a manual clock.
const TEST_INTERVAL: Duration = Duration::from_millis(10);
/// Real time that lets a heartbeat thread run several of its waits.
const SETTLE: Duration = Duration::from_millis(120);
/// Upper bound for anything that should happen "promptly".
const PROMPT: Duration = Duration::from_secs(3);
/// Request deadline for tests that do not exercise it: generous, so a busy
/// machine cannot turn a slow scripted reply into a spurious failure.
const RELAXED_DEADLINE: Duration = Duration::from_secs(2);
/// Request deadline for tests in which the broker never answers.
const SHORT_DEADLINE: Duration = Duration::from_millis(500);

fn config(instance: &InstanceName, clock: &ManualClock) -> PipeBackendConfig {
    PipeBackendConfig {
        endpoint: Endpoint::Instance(instance.clone()),
        clock: Arc::new(clock.clone()),
        heartbeat_interval: TEST_INTERVAL,
        request_deadline: RELAXED_DEADLINE,
    }
}

/// [`config`] with [`SHORT_DEADLINE`].
fn short_config(instance: &InstanceName, clock: &ManualClock) -> PipeBackendConfig {
    PipeBackendConfig {
        request_deadline: SHORT_DEADLINE,
        ..config(instance, clock)
    }
}

fn new_backend(instance: &InstanceName, clock: &ManualClock) -> PipeBackend {
    PipeBackend::new(config(instance, clock))
}

fn open_driver(instance: &InstanceName, clock: &ManualClock) -> Driver {
    driver_with(config(instance, clock))
}

/// A COM driver over a pipe backend with `config`, `DeviceID` already given.
fn driver_with(config: PipeBackendConfig) -> Driver {
    let driver = driver_from(Arc::new(PipeBackendFactory::new(config)));
    assert_eq!(driver.device_id(EXTERNAL_ID, PATH), S_OK);
    driver
}

fn constant(magnitude: i32) -> EffectDefinition {
    let mut definition = default_definition(effect_id::constant()).expect("constant");
    definition.common.duration_us = 250_000;
    definition.parameters = EffectParameters::Constant { magnitude };
    definition
}

fn count(requests: &[RecordedRequest], op: u16) -> usize {
    requests.iter().filter(|r| r.header.opcode == op).count()
}

/// Polls `condition` until it holds or `PROMPT` passes.
fn eventually(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + PROMPT;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    condition()
}

/// A response header of protocol major 3 echoing `request`.
fn v3_header(request: &RecordedRequest, status: ResultCode) -> Vec<u8> {
    let mut header =
        FrameHeader::response(request.header.opcode, request.header.request_id, status, 0);
    header.major = 3;
    header.encode().to_vec()
}

// --- Connecting ------------------------------------------------------------

#[test]
fn creation_is_lazy_and_the_first_call_sends_hello_then_bind() {
    let (server, _script) = start_broker(None);
    let clock = ManualClock::default();
    let factory = PipeBackendFactory::new(config(server.instance(), &clock));
    let mut backend = factory.create();
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(server.connections(), 0, "create() must not connect");
    assert!(!backend.is_connected());

    assert_eq!(backend.connect_and_bind(PATH), Ok(()));
    assert!(backend.is_connected());
    assert_eq!(
        backend.connect_and_bind(PATH),
        Ok(()),
        "no-op when connected"
    );
    assert_eq!(server.connections(), 1);

    let requests = server.requests();
    assert_eq!(opcodes(&requests, 0), [opcode::HELLO, opcode::BIND_DEVICE]);
    let hello = HelloRequest::decode(&requests[0].payload).expect("hello");
    assert_eq!(hello.proto_major, 2);
    assert_eq!(hello.proto_minor, 0);
    assert_eq!(hello.role(), Some(Role::Provider));
    assert_eq!(hello.arch(), Some(Arch::current()));
    let expected_arch = if cfg!(target_pointer_width = "64") {
        Arch::X64
    } else {
        Arch::X86
    };
    assert_eq!(hello.arch(), Some(expected_arch));
    assert_eq!(hello.capabilities, 0);
    assert_eq!(hello.client_version, VERSION);
    assert_eq!(hello.build_id, HELLO_BUILD_ID);

    let mut bind = (PATH.len() as u16).to_le_bytes().to_vec();
    bind.extend_from_slice(&[0, 0]);
    bind.extend_from_slice(PATH.as_bytes());
    assert_eq!(requests[1].payload, bind);
    assert_eq!(requests[0].header.request_id, 1);
    assert_eq!(requests[1].header.request_id, 2);
    backend.close();
}

#[test]
fn production_configuration_uses_the_ipc_v2_constants() {
    let production = PipeBackendConfig::production();
    assert_eq!(production.endpoint, Endpoint::Environment);
    assert_eq!(production.heartbeat_interval, Duration::from_millis(100));
    assert_eq!(production.request_deadline, Duration::from_millis(250));
    assert_eq!(NEGATIVE_CACHE, Micros::from_secs(1));
    assert_eq!(
        logicontrol_ffb::pipe::CONNECT_WAIT,
        Duration::from_millis(50)
    );
}

#[test]
fn the_driver_connects_only_when_a_call_needs_the_broker() {
    let (server, _script) = start_broker(None);
    let clock = ManualClock::default();
    let driver = open_driver(server.instance(), &clock);
    assert_eq!(driver.escape(EXTERNAL_ID), DIERR_UNSUPPORTED);
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(server.connections(), 0, "DeviceID and Escape stay local");
    assert_eq!(driver.set_gain(EXTERNAL_ID, 5_000), S_OK);
    assert_eq!(server.connections(), 1);
    assert_eq!(
        opcodes(&server.requests(), 0),
        [opcode::HELLO, opcode::BIND_DEVICE, opcode::SET_GAIN]
    );
    assert_eq!(driver.release(), 0);
}

#[test]
fn every_operation_sends_its_opcode_and_payload_and_decodes_the_reply() {
    let (server, _script) = start_broker(None);
    let clock = ManualClock::default();
    let mut backend = new_backend(server.instance(), &clock);
    backend.connect_and_bind(PATH).expect("bind");
    let definition = constant(5_000);
    let partial = EffectUpdateMask::GAIN | EffectUpdateMask::DURATION;

    assert_eq!(
        backend.validate_effect(0, EffectUpdateMask::ALL, &definition),
        Ok(())
    );
    assert_eq!(
        backend.upsert_effect(0, EffectUpdateMask::ALL, &definition),
        Ok(1)
    );
    assert_eq!(backend.upsert_effect(1, partial, &definition), Ok(1));
    assert_eq!(backend.validate_effect(1, partial, &definition), Ok(()));
    let flags = StartFlags::SOLO | StartFlags::RESTART;
    assert_eq!(backend.start_effect(1, 3, flags), Ok(()));
    assert_eq!(backend.effect_status(1), Ok(EffectPlaybackState::Playing));
    assert_eq!(backend.stop_effect(1), Ok(()));
    assert_eq!(backend.set_gain(5_000), Ok(()));
    assert_eq!(
        backend.device_command(ProviderDeviceCommand::StopAll),
        Ok(())
    );
    let state = backend.device_state().expect("state");
    assert!(state.ready && state.actuators_enabled);
    assert!(!state.paused && !state.has_active_effects && !state.emergency_stop_latched);
    assert_eq!(state.downloaded_effect_count, 1);
    assert_eq!(BROKER_DEVICE_FLAGS, 0b1010);
    assert_eq!(backend.destroy_effect(1), Ok(()));

    let encoded = |request: ProviderRequest| request.encode().expect("encode");
    let expected: Vec<(u16, Vec<u8>)> = vec![
        encoded(ProviderRequest::ValidateEffect(EffectRequest::new(
            0,
            EffectUpdateMask::ALL,
            definition.clone(),
        ))),
        encoded(ProviderRequest::UpsertEffect(EffectRequest::new(
            0,
            EffectUpdateMask::ALL,
            definition.clone(),
        ))),
        encoded(ProviderRequest::UpsertEffect(EffectRequest::new(
            1,
            partial,
            definition.clone(),
        ))),
        encoded(ProviderRequest::ValidateEffect(EffectRequest::new(
            1,
            partial,
            definition.clone(),
        ))),
        (
            opcode::START_EFFECT,
            vec![1, 0, 0, 0, 3, 0, 0, 0, 3, 0, 0, 0],
        ),
        (opcode::QUERY_EFFECT_STATUS, vec![1, 0, 0, 0]),
        (opcode::STOP_EFFECT, vec![1, 0, 0, 0]),
        (opcode::SET_GAIN, 5_000u32.to_le_bytes().to_vec()),
        (
            opcode::DEVICE_COMMAND,
            vec![ProviderDeviceCommand::StopAll as u8, 0, 0, 0],
        ),
        (opcode::QUERY_DEVICE_STATE, Vec::new()),
        (opcode::DESTROY_EFFECT, vec![1, 0, 0, 0]),
    ];
    let requests = server.requests();
    let operations: Vec<(u16, Vec<u8>)> = requests[2..]
        .iter()
        .filter(|r| r.header.opcode != opcode::HEARTBEAT)
        .map(|r| (r.header.opcode, r.payload.clone()))
        .collect();
    assert_eq!(operations, expected);
    // The upsert payload starts with handle, mask, reserved.
    assert_eq!(&expected[2].1[..8], &[1, 0, 0, 0, 0x09, 0, 0, 0]);
    let ids: Vec<u64> = requests.iter().map(|r| r.header.request_id).collect();
    assert!(ids.windows(2).all(|w| w[1] > w[0]), "{ids:?}");
    backend.close();
}

#[test]
fn broker_error_replies_reach_the_game_as_directinput_results() {
    let (server, script) = start_broker(None);
    let clock = ManualClock::default();
    let driver = open_driver(server.instance(), &clock);
    let refuse = |status| Action::error(status, ErrorKind::Unspecified, "", "scripted");
    script.push(opcode::UPSERT_EFFECT, refuse(ResultCode::DeviceFull));
    script.push(
        opcode::START_EFFECT,
        refuse(ResultCode::OtherApplicationHasPriority),
    );
    script.push(
        opcode::START_EFFECT,
        refuse(ResultCode::EmergencyStopLatched),
    );
    script.push(opcode::STOP_EFFECT, refuse(ResultCode::NotFound));
    script.push(opcode::SET_GAIN, refuse(ResultCode::InvalidArgument));
    script.push(opcode::DEVICE_COMMAND, refuse(ResultCode::Unsupported));
    script.push(
        opcode::QUERY_EFFECT_STATUS,
        refuse(ResultCode::InternalError),
    );
    script.push(opcode::DESTROY_EFFECT, refuse(ResultCode::DeviceNotReady));

    let mut effect = ConstantEffect::new(5_000, 1);
    let mut handle = 0;
    let download = |handle: &mut u32, effect: &mut ConstantEffect| {
        driver.download(
            EXTERNAL_ID,
            effect_id::constant(),
            handle,
            &mut effect.effect,
            DIEP_ALLPARAMS,
        )
    };
    assert_eq!(download(&mut handle, &mut effect), DIERR_DEVICEFULL);
    assert_eq!(download(&mut handle, &mut effect), S_OK);
    assert_eq!(handle, 1);
    assert_eq!(
        driver.start(EXTERNAL_ID, handle, 0, 1),
        DIERR_OTHERAPPHASPRIO
    );
    assert_eq!(driver.start(EXTERNAL_ID, handle, 0, 1), DIERR_INPUTLOST);
    assert_eq!(driver.stop(EXTERNAL_ID, handle), DIERR_NOTDOWNLOADED);
    assert_eq!(driver.set_gain(EXTERNAL_ID, 100), DIERR_INVALIDPARAM);
    assert_eq!(
        driver.command(EXTERNAL_ID, DISFFC_STOPALL),
        DIERR_UNSUPPORTED
    );
    assert_eq!(driver.status(EXTERNAL_ID, handle).0, E_FAIL);
    assert_eq!(driver.destroy(EXTERNAL_ID, handle), DIERR_INPUTLOST);
    // Refusals keep the session: everything ran on one connection.
    assert_eq!(driver.status(EXTERNAL_ID, handle), (S_OK, 1));
    assert_eq!(server.connections(), 1);
    assert_eq!(driver.release(), 0);
}

#[test]
fn a_refused_bind_closes_the_connection_and_backs_off() {
    let (server, script) = start_broker(None);
    script.push(
        opcode::BIND_DEVICE,
        Action::error(
            ResultCode::DeviceNotReady,
            ErrorKind::WheelNotReady,
            "path",
            "no wheel",
        ),
    );
    let clock = ManualClock::default();
    let driver = open_driver(server.instance(), &clock);
    assert_eq!(driver.set_gain(EXTERNAL_ID, 1), DIERR_INPUTLOST);
    assert_eq!(driver.set_gain(EXTERNAL_ID, 1), DIERR_INPUTLOST);
    assert_eq!(server.connections(), 1, "cached for a second");
    clock.advance(NEGATIVE_CACHE);
    assert_eq!(driver.set_gain(EXTERNAL_ID, 1), S_OK);
    assert_eq!(server.connections(), 2);
    assert_eq!(
        opcodes(&server.requests(), 1),
        [opcode::HELLO, opcode::BIND_DEVICE, opcode::SET_GAIN]
    );
    assert_eq!(driver.release(), 0);
}

// --- Negative cache --------------------------------------------------------

#[test]
fn a_failed_connect_is_remembered_for_one_second() {
    let instance = unique_instance();
    let clock = ManualClock::new(Micros::from_secs(5));
    let mut backend = new_backend(&instance, &clock);
    let started = Instant::now();
    for _ in 0..25 {
        assert_eq!(backend.connect_and_bind(PATH), Err(ResultCode::SessionLost));
        clock.advance(Micros::from_millis(30));
    }
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        backend.state(),
        LinkState::BackingOff {
            retry_at: Micros::from_secs(6)
        }
    );

    // The broker appears, but the cache still answers without touching the pipe.
    let (server, _script) = start_broker(Some(instance.clone()));
    assert_eq!(backend.connect_and_bind(PATH), Err(ResultCode::SessionLost));
    assert_eq!(backend.set_gain(1), Err(ResultCode::SessionLost));
    assert_eq!(
        server.connections(),
        0,
        "no connect attempt inside the cache window"
    );

    clock.set(Micros::from_secs(6));
    assert_eq!(backend.connect_and_bind(PATH), Ok(()));
    assert_eq!(server.connections(), 1);
    backend.close();
}

#[test]
fn the_negative_cache_keeps_directinput_calls_fast_through_the_driver() {
    let instance = unique_instance();
    let clock = ManualClock::default();
    let driver = open_driver(&instance, &clock);
    for _ in 0..20 {
        assert_eq!(driver.set_gain(EXTERNAL_ID, 1), DIERR_INPUTLOST);
        assert_eq!(driver.command(EXTERNAL_ID, DISFFC_STOPALL), DIERR_INPUTLOST);
        clock.advance(Micros::from_millis(40));
    }
    let (server, _script) = start_broker(Some(instance));
    assert_eq!(driver.state(EXTERNAL_ID).0, DIERR_INPUTLOST);
    assert_eq!(server.connections(), 0);
    clock.advance(Micros::from_millis(200));
    let (hr, state) = driver.state(EXTERNAL_ID);
    assert_eq!(hr, S_OK);
    assert_eq!(state.dwLoad, 6, "1 of 16 effects");
    assert_eq!(server.connections(), 1);
    assert_eq!(driver.release(), 0);
}

// --- Sticky incompatibility -------------------------------------------------

fn assert_sticky(backend: &mut PipeBackend, clock: &ManualClock, server: &ScriptedServer) {
    assert_eq!(
        backend.state(),
        LinkState::Incompatible(Incompatibility::VersionMismatch)
    );
    for _ in 0..3 {
        clock.advance(Micros::from_secs(10));
        assert_eq!(
            backend.connect_and_bind(PATH),
            Err(ResultCode::VersionMismatch)
        );
        assert_eq!(backend.set_gain(1), Err(ResultCode::VersionMismatch));
        backend.close();
    }
    assert!(!backend.is_connected());
    assert_eq!(server.connections(), 1, "never reconnects");
}

#[test]
fn version_mismatch_in_hello_is_sticky() {
    let server = ScriptedServer::builder(Role::Provider)
        .manual_hello()
        .start(|_| {
            Action::error(
                ResultCode::VersionMismatch,
                ErrorKind::Unspecified,
                "",
                "v2 only",
            )
        })
        .expect("server");
    let clock = ManualClock::default();
    let mut backend = new_backend(server.instance(), &clock);
    assert_eq!(
        backend.connect_and_bind(PATH),
        Err(ResultCode::VersionMismatch)
    );
    assert_sticky(&mut backend, &clock, &server);
}

#[test]
fn a_hello_reply_from_a_newer_major_is_sticky() {
    let server = ScriptedServer::builder(Role::Provider)
        .manual_hello()
        .start(|request| Action::Raw(v3_header(request, ResultCode::VersionMismatch)))
        .expect("server");
    let clock = ManualClock::default();
    let mut backend = new_backend(server.instance(), &clock);
    assert_eq!(
        backend.connect_and_bind(PATH),
        Err(ResultCode::VersionMismatch)
    );
    assert_sticky(&mut backend, &clock, &server);

    // Through the driver the game sees DIERR_INPUTLOST.
    let driver = open_driver(server.instance(), &clock);
    assert_eq!(driver.set_gain(EXTERNAL_ID, 1), DIERR_INPUTLOST);
    clock.advance(Micros::from_secs(10));
    assert_eq!(driver.set_gain(EXTERNAL_ID, 1), DIERR_INPUTLOST);
    assert_eq!(server.connections(), 2, "one per driver object");
    assert_eq!(driver.release(), 0);
}

#[test]
fn version_mismatch_after_bind_is_sticky() {
    // A v3 header in a reply...
    let server_v3 = ScriptedServer::builder(Role::Provider)
        .start(|request| match request.header.opcode {
            opcode::SET_GAIN => Action::Raw(v3_header(request, ResultCode::Ok)),
            _ => Action::ok_empty(),
        })
        .expect("server");
    let clock = ManualClock::default();
    let mut backend = new_backend(server_v3.instance(), &clock);
    backend.connect_and_bind(PATH).expect("bind");
    assert_eq!(backend.set_gain(1), Err(ResultCode::VersionMismatch));
    assert_sticky(&mut backend, &clock, &server_v3);

    // ...or a VersionMismatch status on a later request.
    let (server, script) = start_broker(None);
    script.push(
        opcode::QUERY_DEVICE_STATE,
        Action::error(ResultCode::VersionMismatch, ErrorKind::Unspecified, "", ""),
    );
    let mut backend = new_backend(server.instance(), &clock);
    backend.connect_and_bind(PATH).expect("bind");
    assert_eq!(backend.device_state(), Err(ResultCode::VersionMismatch));
    assert_sticky(&mut backend, &clock, &server);
}

// --- Transport failures ----------------------------------------------------

#[test]
fn a_timeout_drops_the_connection_and_the_next_call_reconnects_and_rebinds() {
    let (server, script) = start_broker(None);
    script.push(opcode::SET_GAIN, Action::NoReply);
    let clock = ManualClock::default();
    let driver = driver_with(short_config(server.instance(), &clock));
    let started = Instant::now();
    assert_eq!(driver.set_gain(EXTERNAL_ID, 1), DIERR_INPUTLOST);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= SHORT_DEADLINE - Duration::from_millis(50)
            && elapsed < SHORT_DEADLINE + Duration::from_millis(2_000),
        "{elapsed:?}"
    );
    assert_eq!(driver.set_gain(EXTERNAL_ID, 2), S_OK);
    assert_eq!(server.connections(), 2);
    assert_eq!(
        opcodes(&server.requests(), 1),
        [opcode::HELLO, opcode::BIND_DEVICE, opcode::SET_GAIN]
    );
    assert_eq!(driver.release(), 0);

    // The backend reports the more precise Timeout.
    script.push(opcode::SET_GAIN, Action::NoReply);
    let mut backend = PipeBackend::new(short_config(server.instance(), &clock));
    backend.connect_and_bind(PATH).expect("bind");
    assert_eq!(backend.set_gain(1), Err(ResultCode::Timeout));
    assert!(!backend.is_connected());
    assert_eq!(backend.state(), LinkState::Disconnected);
    backend.close();
}

#[test]
fn a_reply_cut_short_garbage_or_a_malformed_payload_drops_the_connection() {
    let (server, script) = start_broker(None);
    script.push(opcode::SET_GAIN, Action::CloseMidReply);
    script.push(opcode::SET_GAIN, Action::Raw(vec![0x5A; 32]));
    // An undefined device-state bit is a protocol error at minor 0.
    let mut odd_state = (1u32 << 5).to_le_bytes().to_vec();
    odd_state.extend_from_slice(&0u32.to_le_bytes());
    script.push(opcode::QUERY_DEVICE_STATE, Action::ok(odd_state));
    script.push(opcode::STOP_EFFECT, Action::Close);
    let clock = ManualClock::default();
    let mut backend = new_backend(server.instance(), &clock);

    backend.connect_and_bind(PATH).expect("bind");
    assert_eq!(backend.set_gain(1), Err(ResultCode::SessionLost));
    assert!(!backend.is_connected());
    backend.connect_and_bind(PATH).expect("rebind");
    assert_eq!(backend.set_gain(1), Err(ResultCode::SessionLost));
    backend.connect_and_bind(PATH).expect("rebind");
    assert_eq!(backend.device_state(), Err(ResultCode::SessionLost));
    backend.connect_and_bind(PATH).expect("rebind");
    let handle = backend
        .upsert_effect(0, EffectUpdateMask::ALL, &constant(1))
        .expect("upsert");
    assert_eq!(backend.stop_effect(handle), Err(ResultCode::SessionLost));
    backend.connect_and_bind(PATH).expect("rebind");
    assert_eq!(backend.set_gain(1), Ok(()));
    assert_eq!(server.connections(), 5);
    backend.close();
}

#[test]
fn handles_from_a_previous_session_are_not_downloaded() {
    let (server, script) = start_broker(None);
    let clock = ManualClock::default();
    let driver = open_driver(server.instance(), &clock);
    let mut effect = ConstantEffect::new(5_000, 1);
    let mut handle = 0;
    assert_eq!(
        driver.download(
            EXTERNAL_ID,
            effect_id::constant(),
            &mut handle,
            &mut effect.effect,
            DIEP_ALLPARAMS
        ),
        S_OK
    );
    assert_eq!(handle, 1);
    // The broker goes away mid-game (here: it drops the connection).
    script.push(opcode::START_EFFECT, Action::Close);
    assert_eq!(driver.start(EXTERNAL_ID, handle, 0, 1), DIERR_INPUTLOST);

    // The next calls reconnect; the old handle means nothing to the new session.
    assert_eq!(driver.start(EXTERNAL_ID, handle, 0, 1), DIERR_NOTDOWNLOADED);
    assert_eq!(driver.stop(EXTERNAL_ID, handle), DIERR_NOTDOWNLOADED);
    assert_eq!(driver.status(EXTERNAL_ID, handle).0, DIERR_NOTDOWNLOADED);
    effect.force.lMagnitude = 100;
    assert_eq!(
        driver.download(
            EXTERNAL_ID,
            effect_id::constant(),
            &mut handle,
            &mut effect.effect,
            DIEP_ALLPARAMS
        ),
        DIERR_NOTDOWNLOADED,
        "an update of a stale handle"
    );
    assert_eq!(driver.destroy(EXTERNAL_ID, handle), DIERR_NOTDOWNLOADED);
    assert_eq!(server.connections(), 2);
    assert_eq!(
        opcodes(&server.requests(), 1),
        [opcode::HELLO, opcode::BIND_DEVICE],
        "stale handles are answered locally"
    );
    // A fresh download works and is then known.
    let mut fresh = 0;
    assert_eq!(
        driver.download(
            EXTERNAL_ID,
            effect_id::constant(),
            &mut fresh,
            &mut effect.effect,
            DIEP_ALLPARAMS
        ),
        S_OK
    );
    assert_eq!(fresh, 2);
    assert_eq!(driver.start(EXTERNAL_ID, fresh, 0, 1), S_OK);
    assert_eq!(driver.destroy(EXTERNAL_ID, fresh), S_OK);
    assert_eq!(
        driver.stop(EXTERNAL_ID, fresh),
        DIERR_NOTDOWNLOADED,
        "destroyed"
    );
    assert_eq!(driver.release(), 0);
}

// --- Effect handles ------------------------------------------------------------

/// The broker handle carried by a recorded handle-bearing request.
fn wire_handle(request: &RecordedRequest) -> u32 {
    u32::from_le_bytes(request.payload[0..4].try_into().expect("handle"))
}

fn upsert_reply(broker_handle: u32) -> Action {
    Action::ok(broker_handle.to_le_bytes().to_vec())
}

#[test]
fn a_stale_handle_never_aliases_an_effect_the_new_session_numbered_the_same() {
    let (server, script) = start_broker(None);
    let clock = ManualClock::default();
    let driver = open_driver(server.instance(), &clock);
    let mut a = ConstantEffect::new(5_000, 1);
    let mut b = ConstantEffect::new(-3_000, 1);
    let download = |handle: &mut u32, effect: &mut ConstantEffect| {
        driver.download(
            EXTERNAL_ID,
            effect_id::constant(),
            handle,
            &mut effect.effect,
            DIEP_ALLPARAMS,
        )
    };

    // Effect A: the broker calls it 7.
    script.push(opcode::UPSERT_EFFECT, upsert_reply(7));
    let mut handle_a = 0;
    assert_eq!(download(&mut handle_a, &mut a), S_OK);
    assert_eq!(
        handle_a, 1,
        "the game sees the DLL's handle, not the broker's"
    );

    // The broker drops the connection; the next call reconnects.
    script.push(opcode::STOP_EFFECT, Action::Close);
    assert_eq!(driver.stop(EXTERNAL_ID, handle_a), DIERR_INPUTLOST);

    // Effect B, downloaded in the new session: the broker reuses 7.
    script.push(opcode::UPSERT_EFFECT, upsert_reply(7));
    let mut handle_b = 0;
    assert_eq!(download(&mut handle_b, &mut b), S_OK);
    assert_eq!(server.connections(), 2);
    assert_eq!(handle_b, 2, "game handles never repeat");

    // The stale handle reaches nothing.
    assert_eq!(
        driver.start(EXTERNAL_ID, handle_a, 0, 1),
        DIERR_NOTDOWNLOADED
    );
    assert_eq!(driver.stop(EXTERNAL_ID, handle_a), DIERR_NOTDOWNLOADED);
    assert_eq!(driver.status(EXTERNAL_ID, handle_a).0, DIERR_NOTDOWNLOADED);
    assert_eq!(driver.destroy(EXTERNAL_ID, handle_a), DIERR_NOTDOWNLOADED);
    assert_eq!(
        opcodes(&server.requests(), 1),
        [opcode::HELLO, opcode::BIND_DEVICE, opcode::UPSERT_EFFECT],
        "nothing was sent for the stale handle"
    );

    // B's handle reaches the broker as B's broker handle.
    assert_eq!(driver.start(EXTERNAL_ID, handle_b, 0, 1), S_OK);
    let requests = server.requests();
    let start = requests.last().expect("start");
    assert_eq!(
        (start.connection, start.header.opcode),
        (1, opcode::START_EFFECT)
    );
    assert_eq!(wire_handle(start), 7);
    assert_eq!(driver.release(), 0);
}

#[test]
fn every_handle_bearing_request_is_translated_to_the_broker_handle() {
    let (server, script) = start_broker(None);
    let clock = ManualClock::default();
    let mut backend = new_backend(server.instance(), &clock);
    backend.connect_and_bind(PATH).expect("bind");
    script.push(opcode::UPSERT_EFFECT, upsert_reply(0x0102_0304));
    let definition = constant(1_000);
    let game = backend
        .upsert_effect(0, EffectUpdateMask::ALL, &definition)
        .expect("create");
    assert_eq!(game, 1);
    let partial = EffectUpdateMask::GAIN;
    assert_eq!(backend.upsert_effect(game, partial, &definition), Ok(game));
    assert_eq!(backend.validate_effect(game, partial, &definition), Ok(()));
    assert_eq!(backend.start_effect(game, 1, StartFlags::empty()), Ok(()));
    assert_eq!(
        backend.effect_status(game),
        Ok(EffectPlaybackState::Playing)
    );
    assert_eq!(backend.stop_effect(game), Ok(()));
    assert_eq!(backend.destroy_effect(game), Ok(()));
    let requests = server.requests();
    let handles: Vec<(u16, u32)> = requests[3..]
        .iter()
        .filter(|r| r.header.opcode != opcode::HEARTBEAT)
        .map(|r| (r.header.opcode, wire_handle(r)))
        .collect();
    let broker = 0x0102_0304;
    assert_eq!(
        handles,
        [
            (opcode::UPSERT_EFFECT, broker),
            (opcode::VALIDATE_EFFECT, broker),
            (opcode::START_EFFECT, broker),
            (opcode::QUERY_EFFECT_STATUS, broker),
            (opcode::STOP_EFFECT, broker),
            (opcode::DESTROY_EFFECT, broker),
        ]
    );
    assert_eq!(wire_handle(&requests[2]), 0, "a create carries handle 0");
    backend.close();
}

#[test]
fn game_handles_increase_strictly_across_reconnects() {
    let (server, script) = start_broker(None);
    let clock = ManualClock::default();
    let mut backend = new_backend(server.instance(), &clock);
    let mut issued = Vec::new();
    for _session in 0..4 {
        backend.connect_and_bind(PATH).expect("bind");
        for _ in 0..3 {
            // Every session's broker numbers from 1 again.
            let broker = issued.len() as u32 % 3 + 1;
            script.push(opcode::UPSERT_EFFECT, upsert_reply(broker));
            issued.push(
                backend
                    .upsert_effect(0, EffectUpdateMask::ALL, &constant(1))
                    .expect("create"),
            );
        }
        backend.close();
    }
    let expected: Vec<u32> = (1..=12).collect();
    assert_eq!(issued, expected);
    assert_eq!(server.connections(), 4);
    // None of the earlier sessions' handles is known in a fresh one.
    backend.connect_and_bind(PATH).expect("bind");
    for handle in issued {
        assert_eq!(backend.stop_effect(handle), Err(ResultCode::NotFound));
    }
    assert_eq!(count(&server.requests(), opcode::STOP_EFFECT), 0);
    backend.close();
}

#[test]
fn the_map_holds_sixteen_effects_and_destroy_frees_an_entry() {
    let (server, script) = start_broker(None);
    let clock = ManualClock::default();
    let mut backend = new_backend(server.instance(), &clock);
    backend.connect_and_bind(PATH).expect("bind");
    let definition = constant(1);
    let handles: Vec<u32> = (0..16)
        .map(|_| {
            backend
                .upsert_effect(0, EffectUpdateMask::ALL, &definition)
                .expect("create")
        })
        .collect();
    let sent = count(&server.requests(), opcode::UPSERT_EFFECT);
    assert_eq!(
        backend.upsert_effect(0, EffectUpdateMask::ALL, &definition),
        Err(ResultCode::DeviceFull)
    );
    assert_eq!(
        count(&server.requests(), opcode::UPSERT_EFFECT),
        sent,
        "refused locally"
    );

    assert_eq!(backend.destroy_effect(handles[4]), Ok(()));
    assert_eq!(
        backend.stop_effect(handles[4]),
        Err(ResultCode::NotFound),
        "destroyed handles are forgotten"
    );
    assert_eq!(
        backend.upsert_effect(0, EffectUpdateMask::ALL, &definition),
        Ok(17),
        "a freed slot takes a new, never-used handle"
    );

    // The broker not knowing an effect also frees its entry.
    script.push(
        opcode::DESTROY_EFFECT,
        Action::error(ResultCode::NotFound, ErrorKind::Unspecified, "", ""),
    );
    assert_eq!(
        backend.destroy_effect(handles[0]),
        Err(ResultCode::NotFound)
    );
    assert_eq!(
        backend.start_effect(handles[0], 1, StartFlags::empty()),
        Err(ResultCode::NotFound)
    );
    // Any other refusal keeps it.
    script.push(
        opcode::DESTROY_EFFECT,
        Action::error(ResultCode::DeviceNotReady, ErrorKind::Unspecified, "", ""),
    );
    assert_eq!(
        backend.destroy_effect(handles[1]),
        Err(ResultCode::DeviceNotReady)
    );
    assert_eq!(
        backend.start_effect(handles[1], 1, StartFlags::empty()),
        Ok(())
    );
    backend.close();
}

#[test]
fn an_update_of_an_unknown_handle_is_not_downloaded_and_creates_nothing() {
    let (server, _script) = start_broker(None);
    let clock = ManualClock::default();
    let mut backend = new_backend(server.instance(), &clock);
    backend.connect_and_bind(PATH).expect("bind");
    let definition = constant(1);
    for unknown in [1, 99, u32::MAX] {
        assert_eq!(
            backend.upsert_effect(unknown, EffectUpdateMask::GAIN, &definition),
            Err(ResultCode::NotFound)
        );
        assert_eq!(
            backend.upsert_effect(unknown, EffectUpdateMask::ALL, &definition),
            Err(ResultCode::NotFound)
        );
        assert_eq!(
            backend.validate_effect(unknown, EffectUpdateMask::GAIN, &definition),
            Err(ResultCode::NotFound)
        );
    }
    assert_eq!(
        opcodes(&server.requests(), 0),
        [opcode::HELLO, opcode::BIND_DEVICE],
        "nothing sent, nothing created"
    );

    // Through the driver: DownloadEffect with a non-zero handle it does not
    // know is DIERR_NOTDOWNLOADED and leaves the handle alone.
    let driver = open_driver(server.instance(), &clock);
    let mut effect = ConstantEffect::new(5_000, 1);
    let mut handle = 5;
    assert_eq!(
        driver.download(
            EXTERNAL_ID,
            effect_id::constant(),
            &mut handle,
            &mut effect.effect,
            DIEP_ALLPARAMS
        ),
        DIERR_NOTDOWNLOADED
    );
    assert_eq!(handle, 5);
    assert_eq!(count(&server.requests(), opcode::UPSERT_EFFECT), 0);
    assert_eq!(driver.release(), 0);
    backend.close();
}

// --- Heartbeat ---------------------------------------------------------------

#[test]
fn heartbeats_are_sent_exactly_when_the_session_is_idle_on_its_clock() {
    let (server, _script) = start_broker(None);
    let clock = ManualClock::default();
    let mut backend = new_backend(server.instance(), &clock);
    backend.connect_and_bind(PATH).expect("bind");

    std::thread::sleep(SETTLE);
    assert_eq!(
        count(&server.requests(), opcode::HEARTBEAT),
        0,
        "clock frozen: never idle"
    );

    clock.advance(Micros::from_duration(TEST_INTERVAL));
    let requests = server.wait_for_requests(3, PROMPT);
    assert_eq!(
        opcodes(&requests, 0),
        [opcode::HELLO, opcode::BIND_DEVICE, opcode::HEARTBEAT]
    );
    std::thread::sleep(SETTLE);
    assert_eq!(
        count(&server.requests(), opcode::HEARTBEAT),
        1,
        "one per idle interval"
    );

    // A request renews the lease, so the heartbeat waits a full interval after it.
    assert_eq!(backend.set_gain(1), Ok(()));
    clock.advance(Micros::from_duration(TEST_INTERVAL / 2));
    std::thread::sleep(SETTLE);
    assert_eq!(
        count(&server.requests(), opcode::HEARTBEAT),
        1,
        "skipped: recent request"
    );
    clock.advance(Micros::from_duration(TEST_INTERVAL / 2));
    assert!(eventually(
        || count(&server.requests(), opcode::HEARTBEAT) == 2
    ));
    assert_eq!(
        opcodes(&server.requests(), 0)[3..],
        [opcode::SET_GAIN, opcode::HEARTBEAT]
    );
    backend.close();
}

#[test]
fn heartbeats_flow_on_real_time_while_idle_and_stop_while_requests_flow() {
    let (server, _script) = start_broker(None);
    let config = PipeBackendConfig {
        endpoint: Endpoint::Instance(server.instance().clone()),
        request_deadline: RELAXED_DEADLINE,
        ..PipeBackendConfig::production()
    };
    let mut backend = PipeBackend::new(config);
    backend.connect_and_bind(PATH).expect("bind");
    let idle_start = Instant::now();
    std::thread::sleep(Duration::from_millis(560));
    let idle = count(&server.requests(), opcode::HEARTBEAT);
    // At most one per 100 ms; at least one, however starved the machine is.
    let ceiling = (idle_start.elapsed().as_millis() / 100) as usize + 1;
    assert!(
        (1..=ceiling).contains(&idle),
        "{idle} heartbeats in {:?} at 100 ms",
        idle_start.elapsed()
    );

    // Requests every ~10 ms leave no idle interval, so no heartbeat is due,
    // except after a scheduling stall of the test thread itself.
    let busy_start = server.requests().len();
    let until = Instant::now() + Duration::from_millis(400);
    let mut last = Instant::now();
    let mut stalls = 0;
    while Instant::now() < until {
        assert_eq!(backend.set_gain(1), Ok(()));
        let now = Instant::now();
        if now - last >= Duration::from_millis(90) {
            stalls += 1;
        }
        last = now;
        std::thread::sleep(Duration::from_millis(10));
    }
    let busy = count(&server.requests()[busy_start..], opcode::HEARTBEAT);
    assert!(
        busy <= 1 + 4 * stalls,
        "{busy} heartbeats while requests flowed every 10 ms ({stalls} stalls)"
    );
    backend.close();
}

#[test]
fn close_sends_goodbye_stops_the_heartbeat_and_is_idempotent() {
    let (server, _script) = start_broker(None);
    let clock = ManualClock::default();
    let mut backend = new_backend(server.instance(), &clock);
    backend.close();
    assert_eq!(
        server.connections(),
        0,
        "close when never connected is a no-op"
    );

    backend.connect_and_bind(PATH).expect("bind");
    backend.close();
    backend.close();
    assert!(!backend.is_connected());
    assert_eq!(backend.state(), LinkState::Disconnected);
    clock.advance(Micros::from_secs(1));
    std::thread::sleep(SETTLE);
    assert_eq!(
        opcodes(&server.requests(), 0),
        [opcode::HELLO, opcode::BIND_DEVICE, opcode::GOODBYE],
        "nothing after Goodbye"
    );
    // A later call opens a new session.
    assert_eq!(backend.connect_and_bind(PATH), Ok(()));
    assert_eq!(server.connections(), 2);
    drop(backend);
    assert_eq!(
        opcodes(&server.requests(), 1).last(),
        Some(&opcode::GOODBYE),
        "drop closes too"
    );
}

#[test]
fn releasing_the_driver_stops_its_heartbeat() {
    let (server, _script) = start_broker(None);
    let clock = ManualClock::default();
    let driver = open_driver(server.instance(), &clock);
    assert_eq!(driver.set_gain(EXTERNAL_ID, 1), S_OK);
    clock.advance(Micros::from_secs(1));
    server.wait_for_requests(4, PROMPT);
    assert_eq!(count(&server.requests(), opcode::HEARTBEAT), 1);
    assert_eq!(driver.release(), 0);
    let after_release = server.requests();
    assert_eq!(
        after_release.last().map(|r| r.header.opcode),
        Some(opcode::GOODBYE)
    );
    clock.advance(Micros::from_secs(1));
    std::thread::sleep(SETTLE);
    assert_eq!(server.requests(), after_release, "nothing after Release");
}

#[test]
fn deviceid_begin_zero_closes_the_session() {
    let (server, _script) = start_broker(None);
    let clock = ManualClock::default();
    let driver = open_driver(server.instance(), &clock);
    assert_eq!(driver.set_gain(EXTERNAL_ID, 1), S_OK);
    assert_eq!(driver.close_device(EXTERNAL_ID), S_OK);
    assert_eq!(
        opcodes(&server.requests(), 0).last(),
        Some(&opcode::GOODBYE)
    );
    // Re-binding to another path opens a new session bound to it.
    let other = r"\\?\hid#vid_046d&pid_c29b#other";
    assert_eq!(driver.device_id(EXTERNAL_ID, other), S_OK);
    assert_eq!(driver.set_gain(EXTERNAL_ID, 1), S_OK);
    let requests = server.requests();
    let bind = requests
        .iter()
        .rfind(|r| r.header.opcode == opcode::BIND_DEVICE)
        .expect("bind");
    assert_eq!(bind.connection, 1);
    assert_eq!(&bind.payload[4..], other.as_bytes());
    assert_eq!(driver.release(), 0);
}

#[test]
fn a_failed_heartbeat_disconnects_and_the_next_call_reconnects() {
    let (server, script) = start_broker(None);

    // The heartbeat itself notices the closed pipe and drops the session.
    script.push(opcode::HEARTBEAT, Action::Close);
    let clock = ManualClock::default();
    let mut backend = new_backend(server.instance(), &clock);
    backend.connect_and_bind(PATH).expect("bind");
    clock.advance(Micros::from_secs(1));
    assert!(eventually(|| !backend.is_connected()));
    assert_eq!(backend.connect_and_bind(PATH), Ok(()), "reconnects at once");
    assert_eq!(backend.set_gain(2), Ok(()));
    assert_eq!(server.connections(), 2);
    assert_eq!(
        opcodes(&server.requests(), 1),
        [opcode::HELLO, opcode::BIND_DEVICE, opcode::SET_GAIN]
    );
    backend.close();

    // Through the driver the game recovers on a following call. (Whether the
    // first call after the heartbeat failure already reconnects depends on
    // which thread sees the closed pipe first.)
    script.push(opcode::HEARTBEAT, Action::Close);
    let driver = open_driver(server.instance(), &clock);
    assert_eq!(driver.set_gain(EXTERNAL_ID, 1), S_OK);
    let before = server.requests().len();
    clock.advance(Micros::from_secs(1));
    server.wait_for_requests(before + 1, PROMPT);
    let mut result = DIERR_INPUTLOST;
    for _ in 0..3 {
        result = driver.set_gain(EXTERNAL_ID, 2);
        if result == S_OK {
            break;
        }
    }
    assert_eq!(result, S_OK);
    assert_eq!(server.connections(), 4);
    assert_eq!(
        opcodes(&server.requests(), 3),
        [opcode::HELLO, opcode::BIND_DEVICE, opcode::SET_GAIN]
    );
    assert_eq!(driver.release(), 0);

    // A refused heartbeat ends the session too.
    script.push(
        opcode::HEARTBEAT,
        Action::error(ResultCode::SessionLost, ErrorKind::Unspecified, "", ""),
    );
    let clock = ManualClock::default();
    let mut backend = new_backend(server.instance(), &clock);
    backend.connect_and_bind(PATH).expect("bind");
    clock.advance(Micros::from_secs(1));
    assert!(eventually(|| !backend.is_connected()));
    backend.close();
}

#[test]
fn close_waits_for_a_heartbeat_in_flight_within_the_request_deadline() {
    let (server, script) = start_broker(None);
    script.push(opcode::HEARTBEAT, Action::NoReply);
    let clock = ManualClock::default();
    let mut backend = PipeBackend::new(short_config(server.instance(), &clock));
    backend.connect_and_bind(PATH).expect("bind");
    clock.advance(Micros::from_secs(1));
    server.wait_for_requests(3, PROMPT);
    let started = Instant::now();
    backend.close();
    // At most the heartbeat's own deadline, well inside the 2x stop bound.
    assert!(
        started.elapsed() < SHORT_DEADLINE * 2,
        "{:?}",
        started.elapsed()
    );
    assert!(!backend.is_connected());
    // The heartbeat timed out and dropped the connection, so there was no Goodbye.
    assert_eq!(count(&server.requests(), opcode::GOODBYE), 0);
}

#[test]
fn close_from_another_thread_waits_for_a_request_in_flight_without_deadlock() {
    let (server, script) = start_broker(None);
    script.push(opcode::SET_GAIN, Action::NoReply);
    let clock = ManualClock::default();
    let driver = Arc::new(driver_with(short_config(server.instance(), &clock)));
    assert_eq!(driver.command(EXTERNAL_ID, DISFFC_STOPALL), S_OK);
    let started = Instant::now();
    let caller = {
        let driver = Arc::clone(&driver);
        std::thread::spawn(move || driver.set_gain(EXTERNAL_ID, 1))
    };
    assert!(eventually(
        || count(&server.requests(), opcode::SET_GAIN) == 1
    ));
    assert_eq!(driver.close_device(EXTERNAL_ID), S_OK);
    assert_eq!(caller.join().expect("caller"), DIERR_INPUTLOST);
    assert!(
        started.elapsed() < SHORT_DEADLINE + Duration::from_millis(2_500),
        "{:?}",
        started.elapsed()
    );
    let driver = Arc::into_inner(driver).expect("sole owner");
    assert_eq!(driver.release(), 0);
}

// --- Concurrency ---------------------------------------------------------------

#[test]
fn concurrent_callers_and_the_heartbeat_never_overlap_on_the_wire() {
    let (server, _script) = start_broker(None);
    let config = PipeBackendConfig {
        endpoint: Endpoint::Instance(server.instance().clone()),
        clock: Arc::new(MonotonicClock::new()),
        heartbeat_interval: Duration::from_millis(1),
        request_deadline: RELAXED_DEADLINE,
    };
    let driver = Arc::new(driver_from(Arc::new(PipeBackendFactory::new(config))));
    assert_eq!(driver.device_id(EXTERNAL_ID, PATH), S_OK);
    let threads: Vec<_> = (0..4)
        .map(|index| {
            let driver = Arc::clone(&driver);
            std::thread::spawn(move || {
                let mut results: Vec<HRESULT> = Vec::new();
                for round in 0..40u32 {
                    results.push(match (index + round) % 3 {
                        0 => driver.set_gain(EXTERNAL_ID, round * 10),
                        1 => driver.state(EXTERNAL_ID).0,
                        _ => driver.command(EXTERNAL_ID, DISFFC_STOPALL),
                    });
                    std::thread::sleep(Duration::from_millis(3));
                }
                results
            })
        })
        .collect();
    for thread in threads {
        assert!(thread.join().expect("caller").iter().all(|&hr| hr == S_OK));
    }
    let driver = Arc::into_inner(driver).expect("sole owner");
    assert_eq!(driver.release(), 0);

    let requests = server.requests();
    assert_eq!(server.connections(), 1);
    let ids: Vec<u64> = requests.iter().map(|r| r.header.request_id).collect();
    let expected: Vec<u64> = (1..=ids.len() as u64).collect();
    assert_eq!(
        ids, expected,
        "one request at a time, IDs strictly increasing"
    );
    assert_eq!(
        requests.len(),
        2 + 160 + count(&requests, opcode::HEARTBEAT) + 1
    );
    assert!(
        count(&requests, opcode::HEARTBEAT) >= 1,
        "the heartbeat interleaved"
    );
    assert_eq!(
        requests.last().map(|r| r.header.opcode),
        Some(opcode::GOODBYE)
    );
}

#[test]
fn many_backends_connect_and_close_cleanly() {
    let (server, _script) = start_broker(None);
    let clock = ManualClock::default();
    for round in 0..20 {
        let mut backend = new_backend(server.instance(), &clock);
        backend.connect_and_bind(PATH).expect("bind");
        clock.advance(Micros::from_secs(1));
        if round % 2 == 0 {
            backend.close();
        }
    }
    assert_eq!(server.connections(), 20);
    let requests = server.requests();
    for connection in 0..20 {
        assert_eq!(
            opcodes(&requests, connection).last(),
            Some(&opcode::GOODBYE)
        );
    }
}
