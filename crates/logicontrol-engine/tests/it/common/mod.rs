// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared test helpers: effect builders and legacy-fixture JSON decoding.

#![allow(dead_code)]

use logicontrol_common::{Micros, SessionId};
use logicontrol_engine::{ConditionSlotChange, Coordinator, EffectEngine, Mixer};
use logicontrol_protocol::ipc::StartFlags;
use logicontrol_protocol::{
    ConditionKind, ConditionParameters, EffectCommon, EffectDefinition, EffectEnvelope,
    EffectParameters, EffectPlaybackState, EffectUpdateMask, RuntimeSettings, Waveform,
};
use serde_json::Value;

pub const INFINITE: u32 = EffectCommon::INFINITE_DURATION;

pub fn common(duration_us: u32) -> EffectCommon {
    common_with_period(duration_us, 0)
}

pub fn common_with_period(duration_us: u32, sample_period_us: u32) -> EffectCommon {
    EffectCommon {
        duration_us,
        start_delay_us: 0,
        sample_period_us,
        gain: 10_000,
        direction: 10_000,
        envelope: None,
        axis: 0,
    }
}

pub fn constant(common: EffectCommon, magnitude: i32) -> EffectDefinition {
    EffectDefinition {
        common,
        parameters: EffectParameters::Constant { magnitude },
    }
}

pub fn ramp(common: EffectCommon, start: i32, end: i32) -> EffectDefinition {
    EffectDefinition {
        common,
        parameters: EffectParameters::Ramp { start, end },
    }
}

pub fn periodic(
    common: EffectCommon,
    waveform: Waveform,
    magnitude: i32,
    offset: i32,
    phase: u32,
    period_us: u32,
) -> EffectDefinition {
    EffectDefinition {
        common,
        parameters: EffectParameters::Periodic {
            waveform,
            magnitude,
            offset,
            phase,
            period_us,
        },
    }
}

pub fn custom(common: EffectCommon, samples: &[i32]) -> EffectDefinition {
    EffectDefinition {
        common,
        parameters: EffectParameters::Custom {
            samples: samples.to_vec(),
        },
    }
}

/// Spring, infinite, coefficients ±5000, saturations 10000 (the legacy tests' `Condition()`).
pub fn spring() -> EffectDefinition {
    condition(common(INFINITE), ConditionKind::Spring, 5_000, -5_000)
}

pub fn condition(
    common: EffectCommon,
    kind: ConditionKind,
    positive_coefficient: i32,
    negative_coefficient: i32,
) -> EffectDefinition {
    EffectDefinition {
        common,
        parameters: EffectParameters::Condition(ConditionParameters {
            kind,
            offset: 0,
            positive_coefficient,
            negative_coefficient,
            positive_saturation: 10_000,
            negative_saturation: 10_000,
            dead_band: 0,
        }),
    }
}

pub fn download(engine: &mut EffectEngine, definition: EffectDefinition) -> u32 {
    engine.upsert(0, definition).expect("upsert")
}

pub fn download_constant(coordinator: &mut Coordinator, session: SessionId) -> u32 {
    coordinator
        .upsert_effect(
            Micros::ZERO,
            session,
            0,
            EffectUpdateMask::ALL,
            &constant(common(INFINITE), 1_000),
        )
        .expect("download constant")
}

pub fn drain_changes(mixer: &mut dyn Mixer) -> Vec<ConditionSlotChange> {
    std::iter::from_fn(|| mixer.pop_condition_change()).collect()
}

/// `StartFlags` from the two booleans of the legacy `Start` signature.
pub fn start_flags(solo: bool, restart: bool) -> StartFlags {
    let mut flags = StartFlags::empty();
    flags.set(StartFlags::SOLO, solo);
    flags.set(StartFlags::RESTART, restart);
    flags
}

pub fn us(value: i64) -> Micros {
    Micros(value)
}

// ------------------------------------------------------------------ JSON

pub fn i(value: &Value) -> i64 {
    value
        .as_i64()
        .unwrap_or_else(|| panic!("expected integer, got {value}"))
}

pub fn i32v(value: &Value) -> i32 {
    i32::try_from(i(value)).expect("i32")
}

pub fn u32v(value: &Value) -> u32 {
    u32::try_from(i(value)).expect("u32")
}

pub fn b(value: &Value) -> bool {
    value
        .as_bool()
        .unwrap_or_else(|| panic!("expected bool, got {value}"))
}

pub fn s(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("expected string, got {value}"))
}

pub fn parse_settings(value: &Value) -> RuntimeSettings {
    RuntimeSettings {
        range_degrees: i32v(&value["range_degrees"]),
        master_gain: i32v(&value["master_gain"]),
        periodic_gain: i32v(&value["periodic_gain"]),
        spring_gain: i32v(&value["spring_gain"]),
        damper_gain: i32v(&value["damper_gain"]),
        friction_gain: i32v(&value["friction_gain"]),
        boundary_force: i32v(&value["boundary_force"]),
        idle_autocenter: i32v(&value["idle_autocenter"]),
    }
}

pub fn parse_common(value: &Value) -> EffectCommon {
    let envelope = match &value["envelope"] {
        Value::Null => None,
        envelope => Some(EffectEnvelope {
            attack_level: i32v(&envelope["attack_level"]),
            attack_time_us: u32v(&envelope["attack_time_us"]),
            fade_level: i32v(&envelope["fade_level"]),
            fade_time_us: u32v(&envelope["fade_time_us"]),
        }),
    };
    EffectCommon {
        duration_us: u32v(&value["duration_us"]),
        start_delay_us: u32v(&value["start_delay_us"]),
        sample_period_us: u32v(&value["sample_period_us"]),
        gain: i32v(&value["gain"]),
        direction: i32v(&value["direction"]),
        envelope,
        axis: u32v(&value["axis_identifier"]),
    }
}

pub fn condition_kind(name: &str) -> Option<ConditionKind> {
    Some(match name {
        "spring" => ConditionKind::Spring,
        "damper" => ConditionKind::Damper,
        "friction" => ConditionKind::Friction,
        "inertia" => ConditionKind::Inertia,
        _ => return None,
    })
}

pub fn parse_condition(value: &Value) -> ConditionParameters {
    ConditionParameters {
        kind: condition_kind(s(&value["kind"])).expect("condition kind"),
        offset: i32v(&value["offset"]),
        positive_coefficient: i32v(&value["positive_coefficient"]),
        negative_coefficient: i32v(&value["negative_coefficient"]),
        positive_saturation: i32v(&value["positive_saturation"]),
        negative_saturation: i32v(&value["negative_saturation"]),
        dead_band: i32v(&value["dead_band"]),
    }
}

pub fn parse_definition(value: &Value) -> EffectDefinition {
    let common = parse_common(&value["common"]);
    let kind = s(&value["kind"]);
    let waveform = match kind {
        "square" => Some(Waveform::Square),
        "sine" => Some(Waveform::Sine),
        "triangle" => Some(Waveform::Triangle),
        "sawtooth_up" => Some(Waveform::SawtoothUp),
        "sawtooth_down" => Some(Waveform::SawtoothDown),
        _ => None,
    };
    let parameters = if let Some(waveform) = waveform {
        EffectParameters::Periodic {
            waveform,
            magnitude: i32v(&value["magnitude"]),
            offset: i32v(&value["offset"]),
            phase: u32v(&value["phase_hundredths_deg"]),
            period_us: u32v(&value["period_us"]),
        }
    } else if condition_kind(kind).is_some() {
        EffectParameters::Condition(parse_condition(value))
    } else {
        match kind {
            "constant" => EffectParameters::Constant {
                magnitude: i32v(&value["magnitude"]),
            },
            "ramp" => EffectParameters::Ramp {
                start: i32v(&value["start"]),
                end: i32v(&value["end"]),
            },
            "custom" => EffectParameters::Custom {
                samples: value["samples"]
                    .as_array()
                    .expect("samples")
                    .iter()
                    .map(i32v)
                    .collect(),
            },
            other => panic!("unknown effect kind {other}"),
        }
    };
    let definition = EffectDefinition { common, parameters };
    assert_eq!(
        definition.kind() as i64,
        i(&value["kind_id"]),
        "kind_id mismatch"
    );
    definition
}

pub fn state_name(state: EffectPlaybackState) -> &'static str {
    match state {
        EffectPlaybackState::Downloaded => "downloaded",
        EffectPlaybackState::Delayed => "delayed",
        EffectPlaybackState::Playing => "playing",
        EffectPlaybackState::Paused => "paused",
        EffectPlaybackState::Stopped => "stopped",
        EffectPlaybackState::Completed => "completed",
    }
}
