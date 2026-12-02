// SPDX-License-Identifier: GPL-3.0-or-later

//! Binary effect-definition encoding shared by the provider pipe.
//!
//! Byte-identical to the legacy `EffectDefinitionCodec` (layout in
//! `docs/ipc-v2.md`, "Effect definition encoding"). All integers are
//! little-endian.
//!
//! * [`encode_effect`] validates first, like the legacy `TryWrite`: an invalid
//!   definition is never put on the wire.
//! * [`decode_effect`] checks shape only (exact length, zero reserved bytes,
//!   known kind and flags, custom count `1..=4096`). Value ranges are
//!   [`crate::validate`]'s job. The broker decodes partial-mask updates
//!   (`handle != 0` and `mask != ALL`) without validation and validates the
//!   merged result; everything else goes through [`decode_validated_effect`]
//!   (the legacy `TryRead(validate: true)`).

use crate::model::{
    ConditionKind, ConditionParameters, EffectCommon, EffectDefinition, EffectEnvelope,
    EffectParameters, ForceEffectKind, Waveform,
};
use crate::validate::{MAXIMUM_CUSTOM_SAMPLES, ValidationError, validate_effect};
use crate::wire::{i32_at, put_i32, put_u32, u32_at};
use std::fmt;

/// Length of the common block.
pub const EFFECT_COMMON_LEN: usize = 28;
/// Length of the optional envelope block.
pub const EFFECT_ENVELOPE_LEN: usize = 16;
/// Flag bit 0 of byte 1: an envelope follows the common block.
pub const EFFECT_FLAG_ENVELOPE: u8 = 1;
/// Longest valid encoding: common + envelope + custom count + 4096 samples (16,432 bytes).
pub const MAX_ENCODED_EFFECT_LEN: usize =
    EFFECT_COMMON_LEN + EFFECT_ENVELOPE_LEN + 4 + 4 * MAXIMUM_CUSTOM_SAMPLES;

const CONSTANT_TAIL: usize = 4;
const RAMP_TAIL: usize = 8;
const PERIODIC_TAIL: usize = 16;
const CONDITION_TAIL: usize = 28;

/// Why an encoded effect definition has the wrong shape.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum EffectDecodeError {
    /// Shorter than the 28-byte common block.
    TooShort {
        /// Received length in bytes.
        actual: usize,
    },
    /// Flag bits other than bit 0 are set.
    UnknownFlags(u8),
    /// Bytes 2..4 of the common block, or the condition tail's reserved word, are not zero.
    ReservedNotZero,
    /// Byte 0 is not a `ForceEffectKind`.
    UnknownKind(u8),
    /// The payload does not end exactly where the layout says it must.
    /// For a custom effect whose count is missing, `expected` is the length up to and including the count.
    WrongLength {
        /// Required length in bytes.
        expected: usize,
        /// Received length in bytes.
        actual: usize,
    },
    /// A custom effect's sample count is outside `1..=4096`.
    CustomCountOutOfRange(u32),
    /// Shape is valid but [`validate_effect`] rejected the values
    /// (only from [`decode_validated_effect`]).
    Invalid(ValidationError),
}

impl fmt::Display for EffectDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort { actual } => write!(
                f,
                "effect definition is {actual} bytes, shorter than the {EFFECT_COMMON_LEN}-byte common block"
            ),
            Self::UnknownFlags(flags) => write!(f, "unknown effect flags {flags:#04x}"),
            Self::ReservedNotZero => f.write_str("reserved effect field is not zero"),
            Self::UnknownKind(kind) => write!(f, "unknown effect kind {kind}"),
            Self::WrongLength { expected, actual } => {
                write!(
                    f,
                    "effect definition is {actual} bytes, expected {expected}"
                )
            }
            Self::CustomCountOutOfRange(count) => {
                write!(f, "custom sample count {count} is outside 1..=4096")
            }
            Self::Invalid(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for EffectDecodeError {}

/// Exact encoded length of `definition` (no validation).
pub fn encoded_len(definition: &EffectDefinition) -> usize {
    let envelope = if definition.common.envelope.is_some() {
        EFFECT_ENVELOPE_LEN
    } else {
        0
    };
    let tail = match &definition.parameters {
        EffectParameters::Constant { .. } => CONSTANT_TAIL,
        EffectParameters::Ramp { .. } => RAMP_TAIL,
        EffectParameters::Periodic { .. } => PERIODIC_TAIL,
        EffectParameters::Condition(_) => CONDITION_TAIL,
        EffectParameters::Custom { samples } => {
            4usize.saturating_add(samples.len().saturating_mul(4))
        }
    };
    EFFECT_COMMON_LEN
        .saturating_add(envelope)
        .saturating_add(tail)
}

/// Validates and encodes `definition`.
pub fn encode_effect(definition: &EffectDefinition) -> Result<Vec<u8>, ValidationError> {
    validate_effect(definition)?;
    let mut out = Vec::with_capacity(encoded_len(definition));
    write_effect(definition, &mut out);
    Ok(out)
}

/// Validates `definition` and appends its encoding to `out`. Nothing is
/// appended when validation fails.
pub fn encode_effect_into(
    definition: &EffectDefinition,
    out: &mut Vec<u8>,
) -> Result<(), ValidationError> {
    validate_effect(definition)?;
    out.reserve(encoded_len(definition));
    write_effect(definition, out);
    Ok(())
}

/// Appends the encoding without validating. Callers must have validated.
fn write_effect(definition: &EffectDefinition, out: &mut Vec<u8>) {
    let common = &definition.common;
    out.push(u8::from(definition.kind()));
    out.push(if common.envelope.is_some() {
        EFFECT_FLAG_ENVELOPE
    } else {
        0
    });
    out.extend_from_slice(&[0, 0]);
    put_u32(out, common.duration_us);
    put_u32(out, common.start_delay_us);
    put_u32(out, common.sample_period_us);
    put_i32(out, common.gain);
    put_i32(out, common.direction);
    put_u32(out, common.axis);
    if let Some(envelope) = &common.envelope {
        put_i32(out, envelope.attack_level);
        put_u32(out, envelope.attack_time_us);
        put_i32(out, envelope.fade_level);
        put_u32(out, envelope.fade_time_us);
    }
    match &definition.parameters {
        EffectParameters::Constant { magnitude } => put_i32(out, *magnitude),
        EffectParameters::Ramp { start, end } => {
            put_i32(out, *start);
            put_i32(out, *end);
        }
        EffectParameters::Periodic {
            magnitude,
            offset,
            phase,
            period_us,
            ..
        } => {
            put_i32(out, *magnitude);
            put_i32(out, *offset);
            put_u32(out, *phase);
            put_u32(out, *period_us);
        }
        EffectParameters::Condition(condition) => {
            put_i32(out, condition.offset);
            put_i32(out, condition.positive_coefficient);
            put_i32(out, condition.negative_coefficient);
            put_i32(out, condition.positive_saturation);
            put_i32(out, condition.negative_saturation);
            put_i32(out, condition.dead_band);
            put_i32(out, 0);
        }
        EffectParameters::Custom { samples } => {
            put_u32(out, samples.len() as u32);
            for sample in samples {
                put_i32(out, *sample);
            }
        }
    }
}

fn expect_len(bytes: &[u8], expected: usize) -> Result<(), EffectDecodeError> {
    if bytes.len() == expected {
        Ok(())
    } else {
        Err(EffectDecodeError::WrongLength {
            expected,
            actual: bytes.len(),
        })
    }
}

/// Decodes the shape of an encoded effect definition without validating values.
pub fn decode_effect(bytes: &[u8]) -> Result<EffectDefinition, EffectDecodeError> {
    if bytes.len() < EFFECT_COMMON_LEN {
        return Err(EffectDecodeError::TooShort {
            actual: bytes.len(),
        });
    }
    let flags = bytes[1];
    if flags & !EFFECT_FLAG_ENVELOPE != 0 {
        return Err(EffectDecodeError::UnknownFlags(flags));
    }
    if bytes[2] != 0 || bytes[3] != 0 {
        return Err(EffectDecodeError::ReservedNotZero);
    }
    let kind = ForceEffectKind::try_from(bytes[0])
        .map_err(|_| EffectDecodeError::UnknownKind(bytes[0]))?;

    let mut offset = EFFECT_COMMON_LEN;
    let envelope = if flags & EFFECT_FLAG_ENVELOPE != 0 {
        if bytes.len() < offset + EFFECT_ENVELOPE_LEN {
            return Err(EffectDecodeError::WrongLength {
                expected: offset + EFFECT_ENVELOPE_LEN,
                actual: bytes.len(),
            });
        }
        let envelope = EffectEnvelope {
            attack_level: i32_at(bytes, offset),
            attack_time_us: u32_at(bytes, offset + 4),
            fade_level: i32_at(bytes, offset + 8),
            fade_time_us: u32_at(bytes, offset + 12),
        };
        offset += EFFECT_ENVELOPE_LEN;
        Some(envelope)
    } else {
        None
    };

    let common = EffectCommon {
        duration_us: u32_at(bytes, 4),
        start_delay_us: u32_at(bytes, 8),
        sample_period_us: u32_at(bytes, 12),
        gain: i32_at(bytes, 16),
        direction: i32_at(bytes, 20),
        envelope,
        axis: u32_at(bytes, 24),
    };

    let parameters = match kind {
        ForceEffectKind::Constant => {
            expect_len(bytes, offset + CONSTANT_TAIL)?;
            EffectParameters::Constant {
                magnitude: i32_at(bytes, offset),
            }
        }
        ForceEffectKind::Ramp => {
            expect_len(bytes, offset + RAMP_TAIL)?;
            EffectParameters::Ramp {
                start: i32_at(bytes, offset),
                end: i32_at(bytes, offset + 4),
            }
        }
        ForceEffectKind::Square
        | ForceEffectKind::Sine
        | ForceEffectKind::Triangle
        | ForceEffectKind::SawtoothUp
        | ForceEffectKind::SawtoothDown => {
            expect_len(bytes, offset + PERIODIC_TAIL)?;
            let waveform =
                Waveform::from_kind(kind).ok_or(EffectDecodeError::UnknownKind(bytes[0]))?;
            EffectParameters::Periodic {
                waveform,
                magnitude: i32_at(bytes, offset),
                offset: i32_at(bytes, offset + 4),
                phase: u32_at(bytes, offset + 8),
                period_us: u32_at(bytes, offset + 12),
            }
        }
        ForceEffectKind::Spring
        | ForceEffectKind::Damper
        | ForceEffectKind::Friction
        | ForceEffectKind::Inertia => {
            expect_len(bytes, offset + CONDITION_TAIL)?;
            if i32_at(bytes, offset + 24) != 0 {
                return Err(EffectDecodeError::ReservedNotZero);
            }
            let condition_kind =
                ConditionKind::from_kind(kind).ok_or(EffectDecodeError::UnknownKind(bytes[0]))?;
            EffectParameters::Condition(ConditionParameters {
                kind: condition_kind,
                offset: i32_at(bytes, offset),
                positive_coefficient: i32_at(bytes, offset + 4),
                negative_coefficient: i32_at(bytes, offset + 8),
                positive_saturation: i32_at(bytes, offset + 12),
                negative_saturation: i32_at(bytes, offset + 16),
                dead_band: i32_at(bytes, offset + 20),
            })
        }
        ForceEffectKind::Custom => {
            if bytes.len() < offset + 4 {
                return Err(EffectDecodeError::WrongLength {
                    expected: offset + 4,
                    actual: bytes.len(),
                });
            }
            let count = u32_at(bytes, offset);
            if count == 0 || count as usize > MAXIMUM_CUSTOM_SAMPLES {
                return Err(EffectDecodeError::CustomCountOutOfRange(count));
            }
            // `count` is at most 4096 here, so neither the length nor the allocation can overflow.
            let count = count as usize;
            offset += 4;
            expect_len(bytes, offset + count * 4)?;
            let samples = bytes[offset..]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|chunk| i32::from_le_bytes(*chunk))
                .collect();
            EffectParameters::Custom { samples }
        }
    };

    Ok(EffectDefinition { common, parameters })
}

/// Decodes and then validates (the legacy `TryRead(validate: true)`).
pub fn decode_validated_effect(bytes: &[u8]) -> Result<EffectDefinition, EffectDecodeError> {
    let definition = decode_effect(bytes)?;
    validate_effect(&definition).map_err(EffectDecodeError::Invalid)?;
    Ok(definition)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn common() -> EffectCommon {
        EffectCommon {
            duration_us: 3_000,
            start_delay_us: 0,
            sample_period_us: 1_000,
            gain: 10_000,
            direction: 10_000,
            envelope: None,
            axis: 0,
        }
    }

    // Port of SemanticEffectPayloadRoundTripsWithoutNativeLayouts.
    #[test]
    fn periodic_with_envelope_round_trips() {
        let original = EffectDefinition {
            common: EffectCommon {
                duration_us: 2_000_000,
                start_delay_us: 10_000,
                sample_period_us: 2_000,
                gain: 7_500,
                direction: -10_000,
                envelope: Some(EffectEnvelope {
                    attack_level: 1_000,
                    attack_time_us: 20_000,
                    fade_level: 2_000,
                    fade_time_us: 30_000,
                }),
                axis: 0,
            },
            parameters: EffectParameters::Periodic {
                waveform: Waveform::Triangle,
                magnitude: 8_000,
                offset: -500,
                phase: 9_000,
                period_us: 100_000,
            },
        };
        let payload = encode_effect(&original).unwrap();
        assert_eq!(payload.len(), encoded_len(&original));
        assert_eq!(decode_validated_effect(&payload), Ok(original));
    }

    // Port of SemanticEffectPayloadRejectsTruncationAndOversizedCustomCount.
    #[test]
    fn rejects_truncation_and_oversized_custom_count() {
        let original = EffectDefinition {
            common: common(),
            parameters: EffectParameters::Custom {
                samples: vec![1, 2, 3],
            },
        };
        let mut payload = encode_effect(&original).unwrap();
        assert!(decode_effect(&payload[..payload.len() - 1]).is_err());
        payload[28] = 0x01;
        payload[29] = 0x10;
        assert_eq!(
            decode_effect(&payload),
            Err(EffectDecodeError::CustomCountOutOfRange(0x1001))
        );
    }

    #[test]
    fn encode_into_appends_nothing_on_failure() {
        let mut out = vec![9];
        let invalid = EffectDefinition {
            common: EffectCommon {
                gain: 10_001,
                ..common()
            },
            parameters: EffectParameters::Constant { magnitude: 0 },
        };
        assert_eq!(
            encode_effect_into(&invalid, &mut out),
            Err(ValidationError::CommonOutOfRange)
        );
        assert_eq!(out, [9]);
    }

    #[test]
    fn maximum_length_fits_provider_payload() {
        assert_eq!(MAX_ENCODED_EFFECT_LEN, 16_432);
        assert!(MAX_ENCODED_EFFECT_LEN + 8 <= crate::ipc::limits::PROVIDER_MAX_PAYLOAD as usize);
    }
}
