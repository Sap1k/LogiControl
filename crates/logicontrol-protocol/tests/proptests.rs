// SPDX-License-Identifier: GPL-3.0-or-later

//! Property tests: encode/decode round trips, and decoders never panic on
//! arbitrary input.

use logicontrol_protocol::effect_codec::{
    decode_effect, decode_validated_effect, encode_effect, encoded_len,
};
use logicontrol_protocol::encoder::{ClassicWheelProtocol, FirmwareSlot, FirmwareSlotOperation};
use logicontrol_protocol::ipc::error_body::{ErrorBody, truncate_utf8};
use logicontrol_protocol::ipc::frame::{FrameHeader, RequestHeaderValidator, check_request_header};
use logicontrol_protocol::ipc::hello::{HelloRequest, HelloResponse};
use logicontrol_protocol::ipc::provider::{
    EffectRequest, ProviderRequest, ProviderResponse, StartEffectRequest,
};
use logicontrol_protocol::ipc::{ErrorKind, HEADER_LEN, Role};
use logicontrol_protocol::model::*;
use logicontrol_protocol::{catalog, validate};
use proptest::prelude::*;

fn signed() -> impl Strategy<Value = i32> {
    -NOMINAL_MAX..=NOMINAL_MAX
}

fn unsigned() -> impl Strategy<Value = i32> {
    0..=NOMINAL_MAX
}

fn envelope() -> impl Strategy<Value = Option<EffectEnvelope>> {
    proptest::option::of(
        (unsigned(), any::<u32>(), unsigned(), any::<u32>()).prop_map(
            |(attack_level, attack_time_us, fade_level, fade_time_us)| EffectEnvelope {
                attack_level,
                attack_time_us,
                fade_level,
                fade_time_us,
            },
        ),
    )
}

fn common() -> impl Strategy<Value = EffectCommon> {
    (
        any::<u32>(),
        any::<u32>(),
        any::<u32>(),
        unsigned(),
        signed(),
        envelope(),
        any::<u32>(),
    )
        .prop_map(
            |(duration_us, start_delay_us, sample_period_us, gain, direction, envelope, axis)| {
                EffectCommon {
                    duration_us,
                    start_delay_us,
                    sample_period_us,
                    gain,
                    direction,
                    envelope,
                    axis,
                }
            },
        )
}

fn waveform() -> impl Strategy<Value = Waveform> {
    prop_oneof![
        Just(Waveform::Square),
        Just(Waveform::Sine),
        Just(Waveform::Triangle),
        Just(Waveform::SawtoothUp),
        Just(Waveform::SawtoothDown),
    ]
}

fn condition_kind() -> impl Strategy<Value = ConditionKind> {
    prop_oneof![
        Just(ConditionKind::Spring),
        Just(ConditionKind::Damper),
        Just(ConditionKind::Friction),
        Just(ConditionKind::Inertia),
    ]
}

fn condition(
    values: impl Strategy<Value = i32> + Clone,
) -> impl Strategy<Value = ConditionParameters> {
    (
        condition_kind(),
        values.clone(),
        values.clone(),
        values.clone(),
        values.clone(),
        values.clone(),
        values,
    )
        .prop_map(
            |(kind, offset, pc, nc, ps, ns, dead_band)| ConditionParameters {
                kind,
                offset,
                positive_coefficient: pc,
                negative_coefficient: nc,
                positive_saturation: ps,
                negative_saturation: ns,
                dead_band,
            },
        )
}

/// Only valid definitions (they are the only ones the encoder accepts).
fn valid_definition() -> impl Strategy<Value = EffectDefinition> {
    let parameters = prop_oneof![
        signed().prop_map(|magnitude| EffectParameters::Constant { magnitude }),
        (signed(), signed()).prop_map(|(start, end)| EffectParameters::Ramp { start, end }),
        (waveform(), unsigned(), signed(), any::<u32>(), 1..=u32::MAX).prop_map(
            |(waveform, magnitude, offset, phase, period_us)| EffectParameters::Periodic {
                waveform,
                magnitude,
                offset,
                phase,
                period_us,
            }
        ),
        (
            condition_kind(),
            signed(),
            signed(),
            signed(),
            unsigned(),
            unsigned(),
            unsigned()
        )
            .prop_map(|(kind, offset, pc, nc, ps, ns, dead_band)| {
                EffectParameters::Condition(ConditionParameters {
                    kind,
                    offset,
                    positive_coefficient: pc,
                    negative_coefficient: nc,
                    positive_saturation: ps,
                    negative_saturation: ns,
                    dead_band,
                })
            }),
        proptest::collection::vec(signed(), 1..=64)
            .prop_map(|samples| EffectParameters::Custom { samples }),
    ];
    (common(), parameters).prop_map(|(common, parameters)| EffectDefinition { common, parameters })
}

fn header() -> impl Strategy<Value = FrameHeader> {
    (
        any::<u16>(),
        any::<u16>(),
        any::<u16>(),
        any::<u16>(),
        any::<u32>(),
        any::<u64>(),
        any::<i32>(),
        any::<u32>(),
    )
        .prop_map(
            |(major, minor, opcode, flags, payload_len, request_id, status, reserved)| {
                FrameHeader {
                    major,
                    minor,
                    opcode,
                    flags,
                    payload_len,
                    request_id,
                    status,
                    reserved,
                }
            },
        )
}

fn path() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9#&{}\\\\?_\\-é€]{1,120}"
        .prop_filter("1..=512 bytes", |p| !p.is_empty() && p.len() <= 512)
}

fn provider_request() -> impl Strategy<Value = ProviderRequest> {
    let hello = (
        any::<u16>(),
        any::<u16>(),
        any::<u8>(),
        any::<u8>(),
        any::<u64>(),
        any::<u32>(),
        any::<[u8; 20]>(),
    )
        .prop_map(
            |(proto_major, proto_minor, role, arch, capabilities, client_version, build_id)| {
                ProviderRequest::Hello(HelloRequest {
                    proto_major,
                    proto_minor,
                    role,
                    arch,
                    capabilities,
                    client_version,
                    build_id,
                })
            },
        );
    let effect = || {
        (any::<u32>(), any::<u16>(), valid_definition()).prop_map(|(handle, mask, definition)| {
            EffectRequest {
                handle,
                mask,
                definition,
            }
        })
    };
    prop_oneof![
        hello,
        Just(ProviderRequest::Goodbye),
        Just(ProviderRequest::Heartbeat),
        path().prop_map(|path| ProviderRequest::BindDevice { path }),
        effect().prop_map(ProviderRequest::ValidateEffect),
        effect().prop_map(ProviderRequest::UpsertEffect),
        (any::<u32>(), any::<u32>(), any::<u32>()).prop_map(|(handle, iterations, flags)| {
            ProviderRequest::StartEffect(StartEffectRequest {
                handle,
                iterations,
                flags,
            })
        }),
        any::<u32>().prop_map(|handle| ProviderRequest::StopEffect { handle }),
        any::<u32>().prop_map(|handle| ProviderRequest::DestroyEffect { handle }),
        any::<u32>().prop_map(|handle| ProviderRequest::QueryEffectStatus { handle }),
        any::<u32>().prop_map(|gain| ProviderRequest::SetGain { gain }),
        any::<u8>().prop_map(|command| ProviderRequest::DeviceCommand { command }),
        Just(ProviderRequest::QueryDeviceState),
    ]
}

fn provider_response() -> impl Strategy<Value = ProviderResponse> {
    let hello = (
        any::<u16>(),
        any::<u32>(),
        1..=u64::MAX,
        any::<u64>(),
        any::<u16>(),
        any::<u16>(),
        any::<u32>(),
    )
        .prop_map(
            |(
                negotiated_minor,
                max_payload,
                session_id,
                capabilities,
                heartbeat_ms,
                lease_ms,
                broker_version,
            )| {
                ProviderResponse::Hello(HelloResponse {
                    negotiated_minor,
                    max_payload,
                    session_id,
                    capabilities,
                    heartbeat_ms,
                    lease_ms,
                    broker_version,
                })
            },
        );
    let state = (0u8..=5).prop_map(|v| EffectPlaybackState::try_from(v).unwrap());
    let device = (any::<[bool; 5]>(), any::<u32>()).prop_map(|(b, downloaded_effect_count)| {
        ProviderResponse::QueryDeviceState(ProviderDeviceState {
            paused: b[0],
            actuators_enabled: b[1],
            has_active_effects: b[2],
            ready: b[3],
            emergency_stop_latched: b[4],
            downloaded_effect_count,
        })
    });
    prop_oneof![
        hello,
        Just(ProviderResponse::Goodbye),
        Just(ProviderResponse::Heartbeat),
        Just(ProviderResponse::BindDevice),
        Just(ProviderResponse::ValidateEffect),
        any::<u32>().prop_map(|handle| ProviderResponse::UpsertEffect { handle }),
        Just(ProviderResponse::StartEffect),
        Just(ProviderResponse::StopEffect),
        Just(ProviderResponse::DestroyEffect),
        state.prop_map(|state| ProviderResponse::QueryEffectStatus { state }),
        Just(ProviderResponse::SetGain),
        Just(ProviderResponse::DeviceCommand),
        device,
    ]
}

fn provider_opcode() -> impl Strategy<Value = u16> {
    prop_oneof![1u16..=3, 0x10u16..=0x19, any::<u16>()]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn effect_round_trips(definition in valid_definition()) {
        let bytes = encode_effect(&definition).unwrap();
        prop_assert_eq!(bytes.len(), encoded_len(&definition));
        prop_assert_eq!(decode_validated_effect(&bytes), Ok(definition));
    }

    #[test]
    fn effect_decode_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..256)) {
        let decoded = decode_effect(&bytes);
        if let Ok(definition) = decoded {
            // Anything that decodes re-encodes to the same bytes once it is valid.
            if validate::validate_effect(&definition).is_ok() {
                prop_assert_eq!(encode_effect(&definition).unwrap(), bytes);
            }
        }
    }

    #[test]
    fn effect_decode_never_panics_on_plausible_prefixes(
        kind in 0u8..=14,
        flags in 0u8..=2,
        tail in proptest::collection::vec(any::<u8>(), 0..96),
        count in prop_oneof![0u32..=5, Just(4096u32), Just(4097u32), any::<u32>()],
    ) {
        let mut bytes = vec![kind, flags, 0, 0];
        bytes.extend_from_slice(&[0u8; 24]);
        if flags & 1 != 0 { bytes.extend_from_slice(&[0u8; 16]); }
        if kind == 12 { bytes.extend_from_slice(&count.to_le_bytes()); }
        bytes.extend_from_slice(&tail);
        let _ = decode_effect(&bytes);
    }

    #[test]
    fn header_round_trips(header in header()) {
        let bytes = header.encode();
        prop_assert_eq!(FrameHeader::decode(&bytes), Ok(header));
    }

    #[test]
    fn header_checks_never_panic(bytes in any::<[u8; HEADER_LEN]>(), control in any::<bool>()) {
        let role = if control { Role::Control } else { Role::Provider };
        let _ = check_request_header(&bytes, role);
        let mut validator = RequestHeaderValidator::new(role);
        let _ = validator.check(&bytes);
        let _ = logicontrol_protocol::ipc::frame::check_response_header(&bytes, role, 1, 1);
    }

    #[test]
    fn valid_request_headers_pass(opcode in any::<u16>(), len in 0u32..=20 * 1024, id in 1..=u64::MAX) {
        let header = FrameHeader::request(opcode, len, id);
        prop_assert_eq!(check_request_header(&header.encode(), Role::Provider), Ok(header));
    }

    #[test]
    fn error_body_round_trips(kind in any::<u16>(), field in ".{0,80}", message in ".{0,1100}") {
        let body = ErrorBody::new(ErrorKind::from(kind), field.clone(), message.clone());
        let decoded = ErrorBody::decode(&body.encode()).unwrap();
        prop_assert_eq!(decoded.kind, ErrorKind::from(kind));
        prop_assert_eq!(decoded.field.as_str(), truncate_utf8(&field, 64));
        prop_assert_eq!(decoded.message.as_str(), truncate_utf8(&message, 1024));
        prop_assert!(field.starts_with(&decoded.field));
        prop_assert!(message.starts_with(&decoded.message));
    }

    #[test]
    fn error_body_decode_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..1200)) {
        let _ = ErrorBody::decode(&bytes);
    }

    #[test]
    fn provider_requests_round_trip(request in provider_request()) {
        let (opcode, payload) = request.encode().unwrap();
        prop_assert!(payload.len() <= 20 * 1024);
        prop_assert_eq!(ProviderRequest::decode(opcode, &payload), Ok(request));
    }

    #[test]
    fn provider_responses_round_trip(response in provider_response()) {
        let (opcode, payload) = response.encode();
        prop_assert_eq!(ProviderResponse::decode(opcode, &payload), Ok(response));
    }

    #[test]
    fn provider_decode_never_panics(opcode in provider_opcode(), bytes in proptest::collection::vec(any::<u8>(), 0..600)) {
        let _ = ProviderRequest::decode(opcode, &bytes);
        let _ = ProviderResponse::decode(opcode, &bytes);
        let _ = HelloRequest::decode(&bytes);
        let _ = HelloResponse::decode(&bytes);
    }

    #[test]
    fn provider_effect_decode_never_panics_with_valid_prefix(
        opcode in 0x11u16..=0x12,
        prefix in any::<[u8; 6]>(),
        effect in proptest::collection::vec(any::<u8>(), 0..128),
    ) {
        let mut bytes = prefix.to_vec();
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&effect);
        let _ = ProviderRequest::decode(opcode, &bytes);
    }

    #[test]
    fn identification_never_panics_and_requires_a_revision_match(vid in any::<u16>(), pid in any::<u16>(), version in any::<u16>()) {
        if let Some(identity) = catalog::try_identify(vid, pid, version) {
            prop_assert_eq!(vid, catalog::LOGITECH_VENDOR_ID);
            prop_assert!(identity.definition.matches_revision(version));
            prop_assert!(identity.definition.can_present_as(pid));
        }
    }

    /// Positive force turns right, which is a byte below 0x80; negative is
    /// above; the two are mirrored about 0x80 (hardware observation,
    /// 2026-11-29: the earlier implementation had the opposite sign).
    #[test]
    fn constant_force_byte_is_mirrored_about_centre(m in any::<i32>()) {
        let protocol = ClassicWheelProtocol::new(catalog::definition(WheelModel::DrivingForceGT));
        let byte = |m: i32| protocol.constant(FirmwareSlot::CONSTANT, FirmwareSlotOperation::Update, m).0[2];
        let b = byte(m);
        prop_assert!(b >= 0x01);
        let scaled = (f64::from(m.clamp(-10_000, 10_000)) / 10_000.0 * 127.0).round() as i32;
        prop_assert_eq!(scaled > 0, b < 0x80);
        prop_assert_eq!(scaled < 0, b > 0x80);
        prop_assert_eq!(u16::from(b) + u16::from(byte(m.saturating_neg())), 0x100);
    }

    #[test]
    fn encoders_never_panic(
        slot in 0u8..4,
        a in any::<i32>(), b in any::<i32>(), c in any::<i32>(), d in any::<i32>(),
        e in any::<i32>(), f in any::<i32>(), degrees in any::<i32>(),
        params in condition(any::<i32>()),
    ) {
        for model in WheelModel::ALL {
            let protocol = ClassicWheelProtocol::new(catalog::definition(model));
            let slot = FirmwareSlot::new(slot).unwrap();
            let op = FirmwareSlotOperation::Update;
            let _ = protocol.constant(slot, op, a);
            // Every raw field, independent of `params`' value ranges.
            let raw = ConditionParameters {
                kind: ConditionKind::Spring,
                offset: a,
                dead_band: b,
                negative_coefficient: c,
                positive_coefficient: d,
                negative_saturation: e,
                positive_saturation: f,
            };
            let _ = protocol.spring(slot, op, &raw);
            let _ = protocol.damper(slot, op, &raw);
            let _ = protocol.friction(slot, op, &raw);
            let _ = protocol.condition(slot, op, &params);
            let _ = protocol.autocenter_parameters(a);
            let _ = protocol.range(degrees);
        }
    }
}
