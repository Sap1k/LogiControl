// SPDX-License-Identifier: GPL-3.0-or-later

//! Provider-pipe payloads (binary, little-endian), shared by the DirectInput
//! provider DLL and the broker.
//!
//! Decoders check shape only (exact length, zero reserved fields, UTF-8, the
//! effect layout). Fields whose out-of-range values the protocol answers with
//! `InvalidArgument` rather than `ProtocolError` are kept raw so the broker
//! can tell the two apart: the effect update mask, StartEffect iterations and
//! flags, the SetGain value and the DeviceCommand value. Each has a typed
//! accessor or check next to it.

use super::hello::{HelloRequest, HelloResponse};
use super::limits::MAX_DEVICE_PATH_BYTES;
use super::payload::{PayloadError, expect_len, expect_zero};
use super::{DeviceStateFlags, StartFlags, opcode};
use crate::effect_codec::{decode_effect, encode_effect_into, encoded_len};
use crate::model::{
    EffectDefinition, EffectPlaybackState, EffectUpdateMask, NOMINAL_MAX, ProviderDeviceCommand,
    ProviderDeviceState,
};
use crate::validate::ValidationError;
use crate::wire::{put_u16, put_u32, u16_at, u32_at};
use std::fmt;

/// Length of the `handle`, `mask`, `reserved` prefix of an effect request.
pub const EFFECT_REQUEST_PREFIX_LEN: usize = 8;

/// Why a provider message cannot be encoded.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum EncodeError {
    /// The device path is empty or longer than 512 UTF-8 bytes.
    DevicePathLength {
        /// Path length in UTF-8 bytes.
        len: usize,
    },
    /// The effect definition failed validation; invalid effects are never sent.
    Effect(ValidationError),
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DevicePathLength { len } => {
                write!(f, "device path of {len} bytes is outside 1..=512")
            }
            Self::Effect(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for EncodeError {}

/// ValidateEffect / UpsertEffect request body.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct EffectRequest {
    /// Zero creates an effect (UpsertEffect) or validates a new one (ValidateEffect).
    pub handle: u32,
    /// Raw [`EffectUpdateMask`] bits. Unknown bits are not a decode error: the
    /// broker answers them with `InvalidArgument`, as the legacy broker did.
    pub mask: u16,
    /// The definition; a partial update carries defaults in the unmasked fields.
    pub definition: EffectDefinition,
}

impl EffectRequest {
    /// A request with a known mask.
    pub fn new(handle: u32, mask: EffectUpdateMask, definition: EffectDefinition) -> Self {
        Self {
            handle,
            mask: mask.bits(),
            definition,
        }
    }

    /// The mask, or `None` when unknown bits are set.
    pub const fn update_mask(&self) -> Option<EffectUpdateMask> {
        EffectUpdateMask::from_bits(self.mask)
    }

    /// Whether the definition must be validated on its own (`handle == 0` or
    /// `mask == ALL`). Otherwise only the masked fields are merged into the
    /// stored effect and the merged result is validated.
    pub const fn requires_full_validation(&self) -> bool {
        self.handle == 0 || self.mask == EffectUpdateMask::ALL.bits()
    }

    fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        out.reserve(EFFECT_REQUEST_PREFIX_LEN + encoded_len(&self.definition));
        put_u32(out, self.handle);
        put_u16(out, self.mask);
        put_u16(out, 0);
        encode_effect_into(&self.definition, out).map_err(EncodeError::Effect)
    }

    fn decode(bytes: &[u8]) -> Result<Self, PayloadError> {
        if bytes.len() < EFFECT_REQUEST_PREFIX_LEN {
            return Err(PayloadError::WrongLength {
                expected: EFFECT_REQUEST_PREFIX_LEN,
                actual: bytes.len(),
            });
        }
        expect_zero(u32::from(u16_at(bytes, 6)))?;
        Ok(Self {
            handle: u32_at(bytes, 0),
            mask: u16_at(bytes, 4),
            definition: decode_effect(&bytes[EFFECT_REQUEST_PREFIX_LEN..])?,
        })
    }
}

/// StartEffect request body.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct StartEffectRequest {
    /// Effect handle from UpsertEffect.
    pub handle: u32,
    /// Must be at least 1 (`InvalidArgument` otherwise). `u32::MAX` is DirectInput's `INFINITE`.
    pub iterations: u32,
    /// Raw [`StartFlags`] bits; unknown bits are `InvalidArgument`.
    pub flags: u32,
}

impl StartEffectRequest {
    /// The flags, or `None` when an unknown bit is set.
    pub const fn start_flags(&self) -> Option<StartFlags> {
        StartFlags::from_bits(self.flags)
    }

    /// Whether the broker accepts the arguments (`iterations >= 1`, no unknown flags).
    pub const fn arguments_valid(&self) -> bool {
        self.iterations >= 1 && self.start_flags().is_some()
    }

    /// [`StartFlags::SOLO`]: stop every other effect of the session first.
    pub const fn solo(&self) -> bool {
        StartFlags::from_bits_retain(self.flags).contains(StartFlags::SOLO)
    }

    /// [`StartFlags::RESTART`]: restart the effect if it is playing.
    pub const fn restart(&self) -> bool {
        StartFlags::from_bits_retain(self.flags).contains(StartFlags::RESTART)
    }
}

/// A request on the provider pipe.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub enum ProviderRequest {
    /// Hello (`0x0001`), 40 bytes.
    Hello(HelloRequest),
    /// Goodbye (`0x0002`), empty.
    Goodbye,
    /// Heartbeat (`0x0003`), empty.
    Heartbeat,
    /// The HID device interface path DirectInput handed the DLL (1..=512 UTF-8 bytes).
    BindDevice {
        /// Interface path, compared case-insensitively by the broker.
        path: String,
    },
    /// ValidateEffect (`0x0011`): validate without changing state.
    ValidateEffect(EffectRequest),
    /// UpsertEffect (`0x0012`): create (handle 0) or update an effect.
    UpsertEffect(EffectRequest),
    /// StartEffect (`0x0013`).
    StartEffect(StartEffectRequest),
    /// StopEffect (`0x0014`).
    StopEffect {
        /// Effect handle.
        handle: u32,
    },
    /// DestroyEffect (`0x0015`).
    DestroyEffect {
        /// Effect handle.
        handle: u32,
    },
    /// QueryEffectStatus (`0x0016`).
    QueryEffectStatus {
        /// Effect handle.
        handle: u32,
    },
    /// Game gain; the broker accepts `0..=10_000` and answers anything else with `InvalidArgument`.
    SetGain {
        /// Gain on the `0..=10_000` scale (unchecked here).
        gain: u32,
    },
    /// Raw [`ProviderDeviceCommand`] value; 6 and above are `InvalidArgument`.
    DeviceCommand {
        /// Command value (unchecked here).
        command: u8,
    },
    /// QueryDeviceState (`0x0019`), empty.
    QueryDeviceState,
}

impl ProviderRequest {
    /// A DeviceCommand request for a known command. The broker interprets the
    /// raw value with `ProviderDeviceCommand::try_from(u8)`.
    pub const fn device_command(command: ProviderDeviceCommand) -> Self {
        Self::DeviceCommand {
            // `as` because `u8::from` is not const; this is the `repr(u8)` discriminant.
            command: command as u8,
        }
    }

    /// Whether a SetGain value is within `0..=10_000`.
    pub const fn gain_valid(gain: u32) -> bool {
        gain <= NOMINAL_MAX as u32
    }

    /// The opcode of this request.
    pub const fn opcode(&self) -> u16 {
        match self {
            Self::Hello(_) => opcode::HELLO,
            Self::Goodbye => opcode::GOODBYE,
            Self::Heartbeat => opcode::HEARTBEAT,
            Self::BindDevice { .. } => opcode::BIND_DEVICE,
            Self::ValidateEffect(_) => opcode::VALIDATE_EFFECT,
            Self::UpsertEffect(_) => opcode::UPSERT_EFFECT,
            Self::StartEffect(_) => opcode::START_EFFECT,
            Self::StopEffect { .. } => opcode::STOP_EFFECT,
            Self::DestroyEffect { .. } => opcode::DESTROY_EFFECT,
            Self::QueryEffectStatus { .. } => opcode::QUERY_EFFECT_STATUS,
            Self::SetGain { .. } => opcode::SET_GAIN,
            Self::DeviceCommand { .. } => opcode::DEVICE_COMMAND,
            Self::QueryDeviceState => opcode::QUERY_DEVICE_STATE,
        }
    }

    /// Encodes the payload and returns it with its opcode.
    ///
    /// Fails only for a device path outside 1..=512 bytes or an effect that
    /// does not pass [`crate::validate::validate_effect`] (the legacy DLL never
    /// sent an invalid definition either).
    pub fn encode(&self) -> Result<(u16, Vec<u8>), EncodeError> {
        let mut out = Vec::new();
        match self {
            Self::Hello(hello) => out = hello.encode(),
            Self::Goodbye | Self::Heartbeat | Self::QueryDeviceState => {}
            Self::BindDevice { path } => {
                let len = path.len();
                if len == 0 || len > MAX_DEVICE_PATH_BYTES {
                    return Err(EncodeError::DevicePathLength { len });
                }
                out.reserve(4 + len);
                put_u16(&mut out, len as u16);
                put_u16(&mut out, 0);
                out.extend_from_slice(path.as_bytes());
            }
            Self::ValidateEffect(request) | Self::UpsertEffect(request) => {
                request.encode_into(&mut out)?;
            }
            Self::StartEffect(start) => {
                put_u32(&mut out, start.handle);
                put_u32(&mut out, start.iterations);
                put_u32(&mut out, start.flags);
            }
            Self::StopEffect { handle }
            | Self::DestroyEffect { handle }
            | Self::QueryEffectStatus { handle } => put_u32(&mut out, *handle),
            Self::SetGain { gain } => put_u32(&mut out, *gain),
            Self::DeviceCommand { command } => out.extend_from_slice(&[*command, 0, 0, 0]),
        }
        Ok((self.opcode(), out))
    }

    /// Decodes a provider-pipe request payload. Control opcodes and unknown
    /// opcodes yield [`PayloadError::UnknownOpcode`] (the frame layer answers
    /// those with `WrongRole` / `Unsupported` before a payload is decoded).
    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Self, PayloadError> {
        let handle_only = |payload: &[u8]| -> Result<u32, PayloadError> {
            expect_len(payload, 4)?;
            Ok(u32_at(payload, 0))
        };
        Ok(match opcode {
            opcode::HELLO => Self::Hello(HelloRequest::decode(payload)?),
            opcode::GOODBYE => {
                expect_len(payload, 0)?;
                Self::Goodbye
            }
            opcode::HEARTBEAT => {
                expect_len(payload, 0)?;
                Self::Heartbeat
            }
            opcode::BIND_DEVICE => {
                if payload.len() < 4 {
                    return Err(PayloadError::WrongLength {
                        expected: 4,
                        actual: payload.len(),
                    });
                }
                let len = usize::from(u16_at(payload, 0));
                expect_zero(u32::from(u16_at(payload, 2)))?;
                if len == 0 || len > MAX_DEVICE_PATH_BYTES {
                    return Err(PayloadError::FieldOutOfRange { field: "path" });
                }
                expect_len(payload, 4 + len)?;
                let path =
                    std::str::from_utf8(&payload[4..]).map_err(|_| PayloadError::InvalidUtf8)?;
                Self::BindDevice {
                    path: path.to_owned(),
                }
            }
            opcode::VALIDATE_EFFECT => Self::ValidateEffect(EffectRequest::decode(payload)?),
            opcode::UPSERT_EFFECT => Self::UpsertEffect(EffectRequest::decode(payload)?),
            opcode::START_EFFECT => {
                expect_len(payload, 12)?;
                Self::StartEffect(StartEffectRequest {
                    handle: u32_at(payload, 0),
                    iterations: u32_at(payload, 4),
                    flags: u32_at(payload, 8),
                })
            }
            opcode::STOP_EFFECT => Self::StopEffect {
                handle: handle_only(payload)?,
            },
            opcode::DESTROY_EFFECT => Self::DestroyEffect {
                handle: handle_only(payload)?,
            },
            opcode::QUERY_EFFECT_STATUS => Self::QueryEffectStatus {
                handle: handle_only(payload)?,
            },
            opcode::SET_GAIN => Self::SetGain {
                gain: handle_only(payload)?,
            },
            opcode::DEVICE_COMMAND => {
                expect_len(payload, 4)?;
                if payload[1..4] != [0, 0, 0] {
                    return Err(PayloadError::ReservedNotZero);
                }
                Self::DeviceCommand {
                    command: payload[0],
                }
            }
            opcode::QUERY_DEVICE_STATE => {
                expect_len(payload, 0)?;
                Self::QueryDeviceState
            }
            other => return Err(PayloadError::UnknownOpcode(other)),
        })
    }
}

/// The QueryDeviceState flags describing `state`.
pub fn device_state_to_flags(state: &ProviderDeviceState) -> DeviceStateFlags {
    [
        (DeviceStateFlags::PAUSED, state.paused),
        (DeviceStateFlags::ACTUATORS_ENABLED, state.actuators_enabled),
        (DeviceStateFlags::ACTIVE, state.has_active_effects),
        (DeviceStateFlags::READY, state.ready),
        (
            DeviceStateFlags::EMERGENCY_STOP,
            state.emergency_stop_latched,
        ),
    ]
    .into_iter()
    .filter_map(|(flag, set)| set.then_some(flag))
    .collect()
}

/// The device state a QueryDeviceState response describes.
pub const fn device_state_from_flags(
    flags: DeviceStateFlags,
    downloaded: u32,
) -> ProviderDeviceState {
    ProviderDeviceState {
        paused: flags.contains(DeviceStateFlags::PAUSED),
        actuators_enabled: flags.contains(DeviceStateFlags::ACTUATORS_ENABLED),
        has_active_effects: flags.contains(DeviceStateFlags::ACTIVE),
        ready: flags.contains(DeviceStateFlags::READY),
        emergency_stop_latched: flags.contains(DeviceStateFlags::EMERGENCY_STOP),
        downloaded_effect_count: downloaded,
    }
}

/// The payload of a successful (`status == Ok`) provider-pipe response.
/// Failed responses carry an [`super::error_body::ErrorBody`] instead.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum ProviderResponse {
    /// Hello: the negotiated session parameters.
    Hello(HelloResponse),
    /// Goodbye: empty.
    Goodbye,
    /// Heartbeat: empty.
    Heartbeat,
    /// BindDevice: empty.
    BindDevice,
    /// ValidateEffect: empty.
    ValidateEffect,
    /// The handle created or updated.
    UpsertEffect {
        /// Effect handle.
        handle: u32,
    },
    /// StartEffect: empty.
    StartEffect,
    /// StopEffect: empty.
    StopEffect,
    /// DestroyEffect: empty.
    DestroyEffect,
    /// QueryEffectStatus: the effect's playback state.
    QueryEffectStatus {
        /// Playback state.
        state: EffectPlaybackState,
    },
    /// SetGain: empty.
    SetGain,
    /// DeviceCommand: empty.
    DeviceCommand,
    /// QueryDeviceState: the session's view of the device.
    QueryDeviceState(ProviderDeviceState),
}

impl ProviderResponse {
    /// The opcode this response answers.
    pub const fn opcode(&self) -> u16 {
        match self {
            Self::Hello(_) => opcode::HELLO,
            Self::Goodbye => opcode::GOODBYE,
            Self::Heartbeat => opcode::HEARTBEAT,
            Self::BindDevice => opcode::BIND_DEVICE,
            Self::ValidateEffect => opcode::VALIDATE_EFFECT,
            Self::UpsertEffect { .. } => opcode::UPSERT_EFFECT,
            Self::StartEffect => opcode::START_EFFECT,
            Self::StopEffect => opcode::STOP_EFFECT,
            Self::DestroyEffect => opcode::DESTROY_EFFECT,
            Self::QueryEffectStatus { .. } => opcode::QUERY_EFFECT_STATUS,
            Self::SetGain => opcode::SET_GAIN,
            Self::DeviceCommand => opcode::DEVICE_COMMAND,
            Self::QueryDeviceState(_) => opcode::QUERY_DEVICE_STATE,
        }
    }

    /// Encodes the payload and returns it with its opcode.
    pub fn encode(&self) -> (u16, Vec<u8>) {
        let mut out = Vec::new();
        match self {
            Self::Hello(hello) => out = hello.encode(),
            Self::UpsertEffect { handle } => put_u32(&mut out, *handle),
            Self::QueryEffectStatus { state } => {
                out.extend_from_slice(&[u8::from(*state), 0, 0, 0]);
            }
            Self::QueryDeviceState(state) => {
                put_u32(&mut out, device_state_to_flags(state).bits());
                put_u32(&mut out, state.downloaded_effect_count);
            }
            Self::Goodbye
            | Self::Heartbeat
            | Self::BindDevice
            | Self::ValidateEffect
            | Self::StartEffect
            | Self::StopEffect
            | Self::DestroyEffect
            | Self::SetGain
            | Self::DeviceCommand => {}
        }
        (self.opcode(), out)
    }

    /// Decodes the payload of a successful response to `opcode`.
    pub fn decode(opcode: u16, payload: &[u8]) -> Result<Self, PayloadError> {
        let empty = |value: Self| -> Result<Self, PayloadError> {
            expect_len(payload, 0)?;
            Ok(value)
        };
        match opcode {
            opcode::HELLO => Ok(Self::Hello(HelloResponse::decode(payload)?)),
            opcode::GOODBYE => empty(Self::Goodbye),
            opcode::HEARTBEAT => empty(Self::Heartbeat),
            opcode::BIND_DEVICE => empty(Self::BindDevice),
            opcode::VALIDATE_EFFECT => empty(Self::ValidateEffect),
            opcode::UPSERT_EFFECT => {
                expect_len(payload, 4)?;
                Ok(Self::UpsertEffect {
                    handle: u32_at(payload, 0),
                })
            }
            opcode::START_EFFECT => empty(Self::StartEffect),
            opcode::STOP_EFFECT => empty(Self::StopEffect),
            opcode::DESTROY_EFFECT => empty(Self::DestroyEffect),
            opcode::QUERY_EFFECT_STATUS => {
                expect_len(payload, 4)?;
                if payload[1..4] != [0, 0, 0] {
                    return Err(PayloadError::ReservedNotZero);
                }
                let state = EffectPlaybackState::try_from(payload[0])
                    .map_err(|_| PayloadError::FieldOutOfRange { field: "state" })?;
                Ok(Self::QueryEffectStatus { state })
            }
            opcode::SET_GAIN => empty(Self::SetGain),
            opcode::DEVICE_COMMAND => empty(Self::DeviceCommand),
            opcode::QUERY_DEVICE_STATE => {
                expect_len(payload, 8)?;
                let flags = DeviceStateFlags::from_bits(u32_at(payload, 0))
                    .ok_or(PayloadError::FieldOutOfRange { field: "flags" })?;
                Ok(Self::QueryDeviceState(device_state_from_flags(
                    flags,
                    u32_at(payload, 4),
                )))
            }
            other => Err(PayloadError::UnknownOpcode(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EffectCommon, EffectParameters};

    fn constant() -> EffectDefinition {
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
    fn semantic_fields_stay_raw() {
        let request = ProviderRequest::DeviceCommand { command: 6 };
        let (op, bytes) = request.encode().unwrap();
        assert_eq!(ProviderRequest::decode(op, &bytes), Ok(request));
        assert!(ProviderDeviceCommand::try_from(6).is_err());

        let start = StartEffectRequest {
            handle: 1,
            iterations: 0,
            flags: 4,
        };
        assert!(!start.arguments_valid());
        let (op, bytes) = ProviderRequest::StartEffect(start).encode().unwrap();
        assert_eq!(
            ProviderRequest::decode(op, &bytes),
            Ok(ProviderRequest::StartEffect(start))
        );

        let effect = EffectRequest {
            handle: 3,
            mask: 0x0100,
            definition: constant(),
        };
        assert_eq!(effect.update_mask(), None);
        assert!(!effect.requires_full_validation());
        let (op, bytes) = ProviderRequest::UpsertEffect(effect.clone())
            .encode()
            .unwrap();
        assert_eq!(
            ProviderRequest::decode(op, &bytes),
            Ok(ProviderRequest::UpsertEffect(effect))
        );
        assert!(ProviderRequest::gain_valid(10_000));
        assert!(!ProviderRequest::gain_valid(10_001));
    }

    #[test]
    fn bind_device_bounds() {
        let too_long = ProviderRequest::BindDevice {
            path: "a".repeat(513),
        };
        assert_eq!(
            too_long.encode(),
            Err(EncodeError::DevicePathLength { len: 513 })
        );
        let empty = ProviderRequest::BindDevice {
            path: String::new(),
        };
        assert_eq!(
            empty.encode(),
            Err(EncodeError::DevicePathLength { len: 0 })
        );
        // A declared length above 512 is refused before anything is read or allocated.
        let mut forged = vec![0x01, 0x02, 0, 0];
        forged.extend(std::iter::repeat_n(b'a', 0x0201));
        assert_eq!(
            ProviderRequest::decode(opcode::BIND_DEVICE, &forged),
            Err(PayloadError::FieldOutOfRange { field: "path" })
        );
        let invalid_utf8 = [1, 0, 0, 0, 0xFF];
        assert_eq!(
            ProviderRequest::decode(opcode::BIND_DEVICE, &invalid_utf8),
            Err(PayloadError::InvalidUtf8)
        );
    }

    #[test]
    fn device_state_flags_round_trip() {
        for bits in 0..32u32 {
            let flags = DeviceStateFlags::from_bits(bits).unwrap();
            let state = device_state_from_flags(flags, 7);
            assert_eq!(device_state_to_flags(&state).bits(), bits);
        }
        assert_eq!(DeviceStateFlags::from_bits(32), None);
        assert_eq!(
            ProviderResponse::decode(opcode::QUERY_DEVICE_STATE, &[32, 0, 0, 0, 0, 0, 0, 0]),
            Err(PayloadError::FieldOutOfRange { field: "flags" })
        );
    }

    #[test]
    fn control_opcodes_have_no_provider_codec() {
        assert_eq!(
            ProviderRequest::decode(opcode::GET_OVERVIEW, &[]),
            Err(PayloadError::UnknownOpcode(opcode::GET_OVERVIEW))
        );
        assert_eq!(
            ProviderResponse::decode(opcode::EMERGENCY_STOP, &[]),
            Err(PayloadError::UnknownOpcode(opcode::EMERGENCY_STOP))
        );
    }
}
