// SPDX-License-Identifier: GPL-3.0-or-later

//! Trust-boundary validation.
//!
//! The DirectInput provider applies these checks before sending and the broker
//! applies them again on receipt: game-controlled values are never trusted.
//! The accepted ranges match the legacy `EffectDefinitionValidator` exactly.

use crate::ipc::ErrorKind;
use crate::model::{EffectDefinition, EffectParameters, NOMINAL_MAX, RuntimeSettings};

/// Most effects one provider session may have downloaded at once.
pub const MAXIMUM_EFFECTS_PER_SESSION: usize = 16;
/// Most samples in a custom effect.
pub const MAXIMUM_CUSTOM_SAMPLES: usize = 4096;
/// Smallest steering range any wheel supports, degrees lock to lock.
pub const MINIMUM_RANGE_DEGREES: i32 = 40;
/// Largest steering range any wheel supports, degrees lock to lock.
pub const MAXIMUM_RANGE_DEGREES: i32 = 900;

/// Why a value was rejected at the trust boundary. `Display` is [`Self::message`].
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, thiserror::Error)]
#[error("{}", self.message())]
pub enum ValidationError {
    /// Gain or direction is outside the DirectInput range.
    CommonOutOfRange,
    /// Envelope level is outside the DirectInput range.
    EnvelopeOutOfRange,
    /// Effect-specific parameters are invalid.
    ParametersInvalid,
    /// A runtime setting is outside its supported range.
    RuntimeSettingOutOfRange,
}

impl ValidationError {
    /// The English description shown to users and written to logs.
    pub const fn message(self) -> &'static str {
        match self {
            Self::CommonOutOfRange => "Gain or direction is outside the DirectInput range.",
            Self::EnvelopeOutOfRange => "Envelope level is outside the DirectInput range.",
            Self::ParametersInvalid => "Effect-specific parameters are invalid.",
            Self::RuntimeSettingOutOfRange => "Runtime setting is outside its supported range.",
        }
    }
}

const fn in_signed_range(value: i32) -> bool {
    value >= -NOMINAL_MAX && value <= NOMINAL_MAX
}

const fn in_unsigned_range(value: i32) -> bool {
    value >= 0 && value <= NOMINAL_MAX
}

/// Validates a complete effect definition.
pub fn validate_effect(definition: &EffectDefinition) -> Result<(), ValidationError> {
    let common = &definition.common;
    if !in_unsigned_range(common.gain) || !in_signed_range(common.direction) {
        return Err(ValidationError::CommonOutOfRange);
    }

    if let Some(envelope) = &common.envelope
        && (!in_unsigned_range(envelope.attack_level) || !in_unsigned_range(envelope.fade_level))
    {
        return Err(ValidationError::EnvelopeOutOfRange);
    }

    let valid = match &definition.parameters {
        EffectParameters::Constant { magnitude } => in_signed_range(*magnitude),
        EffectParameters::Ramp { start, end } => in_signed_range(*start) && in_signed_range(*end),
        EffectParameters::Periodic {
            magnitude,
            offset,
            period_us,
            ..
        } => in_unsigned_range(*magnitude) && in_signed_range(*offset) && *period_us > 0,
        EffectParameters::Condition(condition) => {
            in_signed_range(condition.offset)
                && in_signed_range(condition.positive_coefficient)
                && in_signed_range(condition.negative_coefficient)
                && in_unsigned_range(condition.positive_saturation)
                && in_unsigned_range(condition.negative_saturation)
                && in_unsigned_range(condition.dead_band)
        }
        EffectParameters::Custom { samples } => {
            (1..=MAXIMUM_CUSTOM_SAMPLES).contains(&samples.len())
                && samples.iter().all(|sample| in_signed_range(*sample))
        }
    };

    if valid {
        Ok(())
    } else {
        Err(ValidationError::ParametersInvalid)
    }
}

/// Validates runtime settings against the protocol-wide bounds.
///
/// Whether a specific wheel supports `range_degrees` (for example the Driving
/// Force Pro's discrete 200/900) is checked separately against the wheel catalog.
pub fn validate_runtime_settings(settings: &RuntimeSettings) -> Result<(), ValidationError> {
    match runtime_setting_out_of_range(settings) {
        None => Ok(()),
        Some(_) => Err(ValidationError::RuntimeSettingOutOfRange),
    }
}

/// A runtime setting outside the protocol-wide bounds.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct RuntimeSettingOutOfRange {
    /// The setting's camelCase name in the control plane's JSON.
    pub field: &'static str,
    /// [`ErrorKind::RangeUnsupported`] for the steering range,
    /// [`ErrorKind::GainOutOfRange`] for a gain or force.
    pub kind: ErrorKind,
}

/// The first runtime setting outside the protocol-wide bounds (the steering
/// range first, then the gains in field order), or `None` when
/// [`validate_runtime_settings`] accepts `settings`.
pub fn runtime_setting_out_of_range(
    settings: &RuntimeSettings,
) -> Option<RuntimeSettingOutOfRange> {
    if !(MINIMUM_RANGE_DEGREES..=MAXIMUM_RANGE_DEGREES).contains(&settings.range_degrees) {
        return Some(RuntimeSettingOutOfRange {
            field: "rangeDegrees",
            kind: ErrorKind::RangeUnsupported,
        });
    }
    [
        ("masterGain", settings.master_gain),
        ("periodicGain", settings.periodic_gain),
        ("springGain", settings.spring_gain),
        ("damperGain", settings.damper_gain),
        ("frictionGain", settings.friction_gain),
        ("boundaryForce", settings.boundary_force),
        ("idleAutocenter", settings.idle_autocenter),
    ]
    .into_iter()
    .find(|&(_, value)| !in_unsigned_range(value))
    .map(|(field, _)| RuntimeSettingOutOfRange {
        field,
        kind: ErrorKind::GainOutOfRange,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        ConditionKind, ConditionParameters, EffectCommon, EffectEnvelope, Waveform,
    };

    fn common() -> EffectCommon {
        EffectCommon {
            duration_us: EffectCommon::INFINITE_DURATION,
            start_delay_us: 0,
            sample_period_us: 0,
            gain: 10_000,
            direction: 10_000,
            envelope: None,
            axis: 0,
        }
    }

    fn effect(parameters: EffectParameters) -> EffectDefinition {
        EffectDefinition {
            common: common(),
            parameters,
        }
    }

    #[test]
    fn accepts_boundary_values() {
        for magnitude in [-10_000, 0, 10_000] {
            assert_eq!(
                validate_effect(&effect(EffectParameters::Constant { magnitude })),
                Ok(())
            );
        }
        assert_eq!(
            validate_effect(&effect(EffectParameters::Custom {
                samples: vec![0; MAXIMUM_CUSTOM_SAMPLES]
            })),
            Ok(())
        );
    }

    #[test]
    fn rejects_out_of_range_common_fields() {
        let mut definition = effect(EffectParameters::Constant { magnitude: 0 });
        definition.common.gain = 10_001;
        assert_eq!(
            validate_effect(&definition),
            Err(ValidationError::CommonOutOfRange)
        );
        definition.common.gain = 0;
        definition.common.direction = -10_001;
        assert_eq!(
            validate_effect(&definition),
            Err(ValidationError::CommonOutOfRange)
        );
    }

    #[test]
    fn rejects_out_of_range_envelope() {
        let mut definition = effect(EffectParameters::Constant { magnitude: 0 });
        definition.common.envelope = Some(EffectEnvelope {
            attack_level: -1,
            attack_time_us: 0,
            fade_level: 0,
            fade_time_us: 0,
        });
        assert_eq!(
            validate_effect(&definition),
            Err(ValidationError::EnvelopeOutOfRange)
        );
    }

    #[test]
    fn rejects_invalid_type_specific_parameters() {
        let invalid = [
            EffectParameters::Constant { magnitude: 10_001 },
            EffectParameters::Ramp {
                start: 0,
                end: -10_001,
            },
            EffectParameters::Periodic {
                waveform: Waveform::Sine,
                magnitude: -1,
                offset: 0,
                phase: 0,
                period_us: 1,
            },
            EffectParameters::Periodic {
                waveform: Waveform::Sine,
                magnitude: 1,
                offset: 0,
                phase: 0,
                period_us: 0,
            },
            EffectParameters::Condition(ConditionParameters {
                kind: ConditionKind::Spring,
                offset: 0,
                positive_coefficient: 0,
                negative_coefficient: 0,
                positive_saturation: 10_001,
                negative_saturation: 0,
                dead_band: 0,
            }),
            EffectParameters::Custom { samples: vec![] },
            EffectParameters::Custom {
                samples: vec![0; MAXIMUM_CUSTOM_SAMPLES + 1],
            },
            EffectParameters::Custom {
                samples: vec![10_001],
            },
        ];
        for parameters in invalid {
            assert_eq!(
                validate_effect(&effect(parameters)),
                Err(ValidationError::ParametersInvalid)
            );
        }
    }

    #[test]
    fn validates_runtime_settings_bounds() {
        assert_eq!(validate_runtime_settings(&RuntimeSettings::DEFAULT), Ok(()));
        for range_degrees in [39, 901] {
            let settings = RuntimeSettings {
                range_degrees,
                ..RuntimeSettings::DEFAULT
            };
            assert_eq!(
                validate_runtime_settings(&settings),
                Err(ValidationError::RuntimeSettingOutOfRange)
            );
        }
        let settings = RuntimeSettings {
            boundary_force: 10_001,
            ..RuntimeSettings::DEFAULT
        };
        assert_eq!(
            validate_runtime_settings(&settings),
            Err(ValidationError::RuntimeSettingOutOfRange)
        );
    }

    #[test]
    fn the_offending_runtime_setting_is_named() {
        assert_eq!(
            runtime_setting_out_of_range(&RuntimeSettings::DEFAULT),
            None
        );
        let issue = |settings| runtime_setting_out_of_range(&settings).map(|i| (i.field, i.kind));
        assert_eq!(
            issue(RuntimeSettings {
                range_degrees: 901,
                master_gain: -1,
                ..RuntimeSettings::DEFAULT
            }),
            Some(("rangeDegrees", ErrorKind::RangeUnsupported)),
            "the range is reported first"
        );
        assert_eq!(
            issue(RuntimeSettings {
                master_gain: 10_001,
                ..RuntimeSettings::DEFAULT
            }),
            Some(("masterGain", ErrorKind::GainOutOfRange))
        );
        assert_eq!(
            issue(RuntimeSettings {
                idle_autocenter: -1,
                ..RuntimeSettings::DEFAULT
            }),
            Some(("idleAutocenter", ErrorKind::GainOutOfRange))
        );
    }
}
