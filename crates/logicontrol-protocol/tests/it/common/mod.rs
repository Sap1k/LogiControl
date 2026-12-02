// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared helpers for loading the legacy fixtures in `fixtures/legacy`.

#![allow(dead_code)]

use logicontrol_protocol::model::{
    ConditionKind, ConditionParameters, EffectCommon, EffectDefinition, EffectEnvelope,
    EffectParameters, Waveform, WheelModel,
};
use serde_json::Value;
use std::path::PathBuf;

pub fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/legacy")
        .join(name)
}

pub fn load(name: &str) -> Value {
    let path = fixture_path(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

pub fn hex(text: &str) -> Vec<u8> {
    assert!(text.len().is_multiple_of(2), "odd hex length: {text}");
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).expect("hex digit"))
        .collect()
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn int(value: &Value) -> i64 {
    if let Some(v) = value.as_i64() {
        return v;
    }
    if let Some(v) = value.as_u64() {
        return v as i64;
    }
    if let Some(text) = value.as_str() {
        let digits = text.trim_start_matches("0x").trim_start_matches("0X");
        return i64::from_str_radix(digits, 16).expect("hex integer string");
    }
    panic!("not an integer: {value}")
}

pub fn i32_of(value: &Value) -> i32 {
    i32::try_from(int(value)).expect("i32")
}

pub fn u32_of(value: &Value) -> u32 {
    u32::try_from(int(value)).expect("u32")
}

pub fn u16_of(value: &Value) -> u16 {
    u16::try_from(int(value)).expect("u16")
}

/// The `name` of an enum value, which the fixtures write either as a plain
/// string or as `{"name": ..., "value": ...}`.
pub fn enum_name(value: &Value) -> &str {
    match value {
        Value::String(name) => name,
        Value::Object(map) => map["name"].as_str().expect("enum name"),
        other => panic!("not an enum: {other}"),
    }
}

pub fn model(value: &Value) -> WheelModel {
    match enum_name(value) {
        "driving_force_pro" => WheelModel::DrivingForcePro,
        "g25" => WheelModel::G25,
        "driving_force_g_t" => WheelModel::DrivingForceGT,
        "g27" => WheelModel::G27,
        other => panic!("unknown model {other}"),
    }
}

pub fn model_name(model: WheelModel) -> &'static str {
    match model {
        WheelModel::DrivingForcePro => "driving_force_pro",
        WheelModel::G25 => "g25",
        WheelModel::DrivingForceGT => "driving_force_g_t",
        WheelModel::G27 => "g27",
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

/// Condition parameters from an object carrying `kind` and the six condition fields.
pub fn condition_parameters(object: &Value) -> ConditionParameters {
    ConditionParameters {
        kind: condition_kind(enum_name(&object["kind"])).expect("condition kind"),
        offset: i32_of(&object["offset"]),
        positive_coefficient: i32_of(&object["positive_coefficient"]),
        negative_coefficient: i32_of(&object["negative_coefficient"]),
        positive_saturation: i32_of(&object["positive_saturation"]),
        negative_saturation: i32_of(&object["negative_saturation"]),
        dead_band: i32_of(&object["dead_band"]),
    }
}

fn common(object: &Value) -> EffectCommon {
    let envelope = match &object["envelope"] {
        Value::Null => None,
        envelope => Some(EffectEnvelope {
            attack_level: i32_of(&envelope["attack_level"]),
            attack_time_us: u32_of(&envelope["attack_time_us"]),
            fade_level: i32_of(&envelope["fade_level"]),
            fade_time_us: u32_of(&envelope["fade_time_us"]),
        }),
    };
    EffectCommon {
        duration_us: u32_of(&object["duration_us"]),
        start_delay_us: u32_of(&object["start_delay_us"]),
        sample_period_us: u32_of(&object["sample_period_us"]),
        gain: i32_of(&object["gain"]),
        direction: i32_of(&object["direction"]),
        envelope,
        axis: u32_of(&object["axis_identifier"]),
    }
}

/// Builds an effect definition from the fixture schema. Returns `Err` when the
/// object's fields do not match its kind (a combination the legacy class
/// hierarchy could construct but the Rust model cannot represent).
pub fn effect_definition(object: &Value) -> Result<EffectDefinition, String> {
    let kind = enum_name(&object["kind"]);
    let keys: Vec<&str> = object
        .as_object()
        .expect("definition object")
        .keys()
        .map(String::as_str)
        .filter(|key| !matches!(*key, "kind" | "kind_id" | "common"))
        .collect();
    let expect_keys = |expected: &[&str]| -> Result<(), String> {
        let mut actual = keys.clone();
        actual.sort_unstable();
        let mut wanted = expected.to_vec();
        wanted.sort_unstable();
        if actual == wanted {
            Ok(())
        } else {
            Err(format!("kind {kind} carries fields {actual:?}"))
        }
    };
    let waveform = match kind {
        "square" => Some(Waveform::Square),
        "sine" => Some(Waveform::Sine),
        "triangle" => Some(Waveform::Triangle),
        "sawtooth_up" => Some(Waveform::SawtoothUp),
        "sawtooth_down" => Some(Waveform::SawtoothDown),
        _ => None,
    };
    let parameters = if kind == "constant" {
        expect_keys(&["magnitude"])?;
        EffectParameters::Constant {
            magnitude: i32_of(&object["magnitude"]),
        }
    } else if kind == "ramp" {
        expect_keys(&["start", "end"])?;
        EffectParameters::Ramp {
            start: i32_of(&object["start"]),
            end: i32_of(&object["end"]),
        }
    } else if let Some(waveform) = waveform {
        expect_keys(&["magnitude", "offset", "phase_hundredths_deg", "period_us"])?;
        EffectParameters::Periodic {
            waveform,
            magnitude: i32_of(&object["magnitude"]),
            offset: i32_of(&object["offset"]),
            phase: u32_of(&object["phase_hundredths_deg"]),
            period_us: u32_of(&object["period_us"]),
        }
    } else if condition_kind(kind).is_some() {
        expect_keys(&[
            "offset",
            "positive_coefficient",
            "negative_coefficient",
            "positive_saturation",
            "negative_saturation",
            "dead_band",
        ])?;
        EffectParameters::Condition(condition_parameters(object))
    } else if kind == "custom" {
        expect_keys(&["samples"])?;
        EffectParameters::Custom {
            samples: object["samples"]
                .as_array()
                .expect("samples")
                .iter()
                .map(i32_of)
                .collect(),
        }
    } else {
        return Err(format!("unknown kind {kind}"));
    };
    let definition = EffectDefinition {
        common: common(&object["common"]),
        parameters,
    };
    assert_eq!(
        definition.kind() as i64,
        int(&object["kind_id"]),
        "kind_id disagrees with kind"
    );
    Ok(definition)
}
