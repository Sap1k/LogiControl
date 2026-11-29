// SPDX-License-Identifier: GPL-3.0-or-later

//! Literal IPC v2 golden vectors, hand-checked against the tables in
//! `docs/ipc-v2.md`. These replace the v1 header tests.

mod common;

use common::hex;
use logicontrol_protocol::effect_codec::encode_effect;
use logicontrol_protocol::ipc::error_body::ErrorBody;
use logicontrol_protocol::ipc::frame::{FrameHeader, check_request_header, check_response_header};
use logicontrol_protocol::ipc::hello::{HelloRequest, HelloResponse, pack_version};
use logicontrol_protocol::ipc::provider::{
    EffectRequest, ProviderRequest, ProviderResponse, StartEffectRequest,
};
use logicontrol_protocol::ipc::{Arch, ErrorKind, ResultCode, Role, opcode};
use logicontrol_protocol::model::{
    EffectCommon, EffectDefinition, EffectParameters, EffectPlaybackState, EffectUpdateMask,
    ProviderDeviceCommand, ProviderDeviceState,
};

/// `constant_basic` from `effect_codec.json`.
const CONSTANT_BASIC: &str = "01000000ffffffff000000000000000010270000102700000000000088130000";

fn constant_basic() -> EffectDefinition {
    EffectDefinition {
        common: EffectCommon {
            duration_us: EffectCommon::INFINITE_DURATION,
            start_delay_us: 0,
            sample_period_us: 0,
            gain: 10_000,
            direction: 10_000,
            envelope: None,
            axis: 0,
        },
        parameters: EffectParameters::Constant { magnitude: 5_000 },
    }
}

#[test]
fn request_header_golden_vector() {
    // StartEffect, 12-byte payload, request 0x0102030405060708.
    let expected: [u8; 32] = [
        0x4C, 0x43, 0x76, 0x32, // "LCv2"
        0x02, 0x00, // major 2
        0x00, 0x00, // minor 0
        0x13, 0x00, // opcode StartEffect
        0x00, 0x00, // flags
        0x0C, 0x00, 0x00, 0x00, // payload_len 12
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // request_id
        0x00, 0x00, 0x00, 0x00, // status
        0x00, 0x00, 0x00, 0x00, // reserved
    ];
    let header = FrameHeader::request(opcode::START_EFFECT, 12, 0x0102_0304_0506_0708);
    assert_eq!(header.encode(), expected);
    assert_eq!(check_request_header(&expected, Role::Provider), Ok(header));
}

#[test]
fn response_header_golden_vectors() {
    // Hello OK, request 1, 40-byte payload: flags RESPONSE.
    let ok: [u8; 32] = [
        0x4C, 0x43, 0x76, 0x32, 0x02, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x28, 0x00, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ];
    let header = FrameHeader::response(opcode::HELLO, 1, ResultCode::Ok, 40);
    assert_eq!(header.encode(), ok);
    assert_eq!(
        check_response_header(&ok, Role::Provider, opcode::HELLO, 1),
        Ok((header, ResultCode::Ok))
    );

    // StartEffect InvalidArgument with a 24-byte error body: flags RESPONSE | ERROR, status 1.
    let error: [u8; 32] = [
        0x4C, 0x43, 0x76, 0x32, 0x02, 0x00, 0x00, 0x00, 0x13, 0x00, 0x03, 0x00, 0x18, 0x00, 0x00,
        0x00, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ];
    let header = FrameHeader::response(
        opcode::START_EFFECT,
        0x0102_0304_0506_0708,
        ResultCode::InvalidArgument,
        24,
    );
    assert_eq!(header.encode(), error);
    assert_eq!(
        check_response_header(
            &error,
            Role::Provider,
            opcode::START_EFFECT,
            0x0102_0304_0506_0708
        )
        .map(|(_, status)| status),
        Ok(ResultCode::InvalidArgument)
    );
}

#[test]
fn hello_golden_vectors() {
    let request_bytes = hex(concat!(
        "0200",                                     // proto_major 2
        "0000",                                     // proto_minor 0
        "01",                                       // role provider
        "01",                                       // arch x86
        "0000",                                     // reserved
        "0000000000000000",                         // capabilities
        "00000300",                                 // client_version 0.3.0
        "0102030405060708090a0b0c0d0e0f1011121314", // build_id
    ));
    let mut build_id = [0u8; 20];
    for (index, byte) in build_id.iter_mut().enumerate() {
        *byte = index as u8 + 1;
    }
    let request = HelloRequest::new(
        Role::Provider,
        Arch::X86,
        0,
        pack_version(0, 3, 0),
        build_id,
    );
    assert_eq!(request.encode(), request_bytes);
    assert_eq!(HelloRequest::decode(&request_bytes), Ok(request));
    assert_eq!(request.role(), Some(Role::Provider));
    assert_eq!(request.arch(), Some(Arch::X86));

    let response_bytes = hex(concat!(
        "0000",             // negotiated_minor 0
        "0000",             // reserved
        "00500000",         // max_payload 20480
        "0700000000000000", // session_id 7
        "0000000000000000", // capabilities
        "6400",             // heartbeat_ms 100
        "5e01",             // lease_ms 350
        "00000300",         // broker_version 0.3.0
        "0000000000000000", // reserved
    ));
    let response = HelloResponse {
        negotiated_minor: 0,
        max_payload: 20 * 1024,
        session_id: 7,
        capabilities: 0,
        heartbeat_ms: 100,
        lease_ms: 350,
        broker_version: pack_version(0, 3, 0),
    };
    assert_eq!(response.encode(), response_bytes);
    assert_eq!(HelloResponse::decode(&response_bytes), Ok(response));
    assert_eq!(
        ProviderRequest::decode(opcode::HELLO, &request_bytes),
        Ok(ProviderRequest::Hello(request))
    );
    assert_eq!(
        ProviderResponse::decode(opcode::HELLO, &response_bytes),
        Ok(ProviderResponse::Hello(response))
    );
}

#[test]
fn error_body_golden_vector() {
    let bytes = hex(concat!(
        "0200",                     // kind MalformedRequest
        "0400",                     // field_len 4
        "0c00",                     // message_len 12
        "0000",                     // reserved
        "6d61736b",                 // "mask"
        "756e6b6e6f776e2062697473", // "unknown bits"
    ));
    let body = ErrorBody::new(ErrorKind::MalformedRequest, "mask", "unknown bits");
    assert_eq!(body.encode(), bytes);
    assert_eq!(bytes.len(), 24);
    assert_eq!(ErrorBody::decode(&bytes), Ok(body));
}

fn check_request(request: ProviderRequest, expected_opcode: u16, expected_hex: &str) {
    let expected = hex(expected_hex);
    let (op, payload) = request.encode().unwrap();
    assert_eq!(op, expected_opcode, "{request:?}");
    assert_eq!(payload, expected, "{request:?}");
    assert_eq!(ProviderRequest::decode(op, &expected), Ok(request));
}

fn check_response(response: ProviderResponse, expected_opcode: u16, expected_hex: &str) {
    let expected = hex(expected_hex);
    let (op, payload) = response.encode();
    assert_eq!(op, expected_opcode, "{response:?}");
    assert_eq!(payload, expected, "{response:?}");
    assert_eq!(ProviderResponse::decode(op, &expected), Ok(response));
}

#[test]
fn provider_message_golden_vectors() {
    assert_eq!(
        encode_effect(&constant_basic()).unwrap(),
        hex(CONSTANT_BASIC)
    );

    check_request(ProviderRequest::Goodbye, opcode::GOODBYE, "");
    check_request(ProviderRequest::Heartbeat, opcode::HEARTBEAT, "");
    check_request(
        ProviderRequest::BindDevice {
            path: "hid#1".to_owned(),
        },
        opcode::BIND_DEVICE,
        "050000006869642331", // len 5, reserved, "hid#1"
    );
    check_request(
        ProviderRequest::ValidateEffect(EffectRequest::new(
            0,
            EffectUpdateMask::ALL,
            constant_basic(),
        )),
        opcode::VALIDATE_EFFECT,
        &format!("00000000ff000000{CONSTANT_BASIC}"),
    );
    check_request(
        ProviderRequest::UpsertEffect(EffectRequest::new(
            5,
            EffectUpdateMask::TYPE_SPECIFIC,
            constant_basic(),
        )),
        opcode::UPSERT_EFFECT,
        &format!("0500000040000000{CONSTANT_BASIC}"),
    );
    check_request(
        ProviderRequest::StartEffect(StartEffectRequest {
            handle: 1,
            iterations: u32::MAX,
            flags: 3,
        }),
        opcode::START_EFFECT,
        "01000000ffffffff03000000",
    );
    check_request(
        ProviderRequest::StopEffect { handle: 2 },
        opcode::STOP_EFFECT,
        "02000000",
    );
    check_request(
        ProviderRequest::DestroyEffect { handle: 3 },
        opcode::DESTROY_EFFECT,
        "03000000",
    );
    check_request(
        ProviderRequest::QueryEffectStatus { handle: 4 },
        opcode::QUERY_EFFECT_STATUS,
        "04000000",
    );
    check_request(
        ProviderRequest::SetGain { gain: 10_000 },
        opcode::SET_GAIN,
        "10270000",
    );
    check_request(
        ProviderRequest::device_command(ProviderDeviceCommand::StopAll),
        opcode::DEVICE_COMMAND,
        "04000000",
    );
    check_request(
        ProviderRequest::QueryDeviceState,
        opcode::QUERY_DEVICE_STATE,
        "",
    );

    for (response, op) in [
        (ProviderResponse::Goodbye, opcode::GOODBYE),
        (ProviderResponse::Heartbeat, opcode::HEARTBEAT),
        (ProviderResponse::BindDevice, opcode::BIND_DEVICE),
        (ProviderResponse::ValidateEffect, opcode::VALIDATE_EFFECT),
        (ProviderResponse::StartEffect, opcode::START_EFFECT),
        (ProviderResponse::StopEffect, opcode::STOP_EFFECT),
        (ProviderResponse::DestroyEffect, opcode::DESTROY_EFFECT),
        (ProviderResponse::SetGain, opcode::SET_GAIN),
        (ProviderResponse::DeviceCommand, opcode::DEVICE_COMMAND),
    ] {
        check_response(response, op, "");
    }
    check_response(
        ProviderResponse::UpsertEffect { handle: 5 },
        opcode::UPSERT_EFFECT,
        "05000000",
    );
    check_response(
        ProviderResponse::QueryEffectStatus {
            state: EffectPlaybackState::Playing,
        },
        opcode::QUERY_EFFECT_STATUS,
        "02000000",
    );
    check_response(
        ProviderResponse::QueryDeviceState(ProviderDeviceState {
            paused: false,
            actuators_enabled: true,
            has_active_effects: true,
            ready: true,
            emergency_stop_latched: false,
            downloaded_effect_count: 3,
        }),
        opcode::QUERY_DEVICE_STATE,
        "0e00000003000000",
    );
}

#[test]
fn full_frame_golden_vector() {
    // A complete SetGain request frame: header then payload.
    let (op, payload) = ProviderRequest::SetGain { gain: 5_000 }.encode().unwrap();
    let mut frame = FrameHeader::request(op, payload.len() as u32, 2)
        .encode()
        .to_vec();
    frame.extend_from_slice(&payload);
    assert_eq!(
        frame,
        hex(concat!(
            "4c437632",
            "0200",
            "0000",
            "1700",
            "0000",
            "04000000",
            "0200000000000000",
            "00000000",
            "00000000",
            "88130000"
        ))
    );
}

#[test]
fn malformed_provider_payloads_are_rejected() {
    // Trailing byte, short payload, non-zero reserved, wrong opcode payloads.
    assert!(ProviderRequest::decode(opcode::STOP_EFFECT, &[0, 0, 0, 0, 0]).is_err());
    assert!(ProviderRequest::decode(opcode::SET_GAIN, &[0, 0, 0]).is_err());
    assert!(ProviderRequest::decode(opcode::DEVICE_COMMAND, &[4, 0, 1, 0]).is_err());
    assert!(ProviderRequest::decode(opcode::HEARTBEAT, &[0]).is_err());
    assert!(ProviderRequest::decode(opcode::BIND_DEVICE, &hex("050001006869642331")).is_err());
    let mut effect = hex(&format!("00000000ff000100{CONSTANT_BASIC}"));
    assert!(ProviderRequest::decode(opcode::VALIDATE_EFFECT, &effect).is_err());
    effect[6] = 0;
    assert!(ProviderRequest::decode(opcode::VALIDATE_EFFECT, &effect).is_ok());
    effect.push(0);
    assert!(ProviderRequest::decode(opcode::VALIDATE_EFFECT, &effect).is_err());
    assert!(ProviderResponse::decode(opcode::QUERY_EFFECT_STATUS, &hex("06000000")).is_err());
    assert!(ProviderResponse::decode(opcode::QUERY_EFFECT_STATUS, &hex("02000100")).is_err());
    assert!(
        ProviderResponse::decode(opcode::QUERY_DEVICE_STATE, &hex("2000000000000000")).is_err()
    );
    assert!(ProviderResponse::decode(opcode::UPSERT_EFFECT, &[]).is_err());
}
