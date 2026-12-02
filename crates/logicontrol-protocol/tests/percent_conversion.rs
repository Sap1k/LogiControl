// SPDX-License-Identifier: GPL-3.0-or-later

//! `fixtures/legacy/percent_conversion.json` against `control::WheelTuningSettings`
//! and `control::validate_tuning`.

#![cfg(feature = "control")]

mod common;

use common::*;
use logicontrol_protocol::catalog;
use logicontrol_protocol::control::WheelTuningSettings;
use logicontrol_protocol::control::validate_tuning;
use logicontrol_protocol::model::RuntimeSettings;
use serde_json::Value;

fn tuning(object: &Value) -> WheelTuningSettings {
    WheelTuningSettings {
        range_degrees: i32_of(&object["range_degrees"]),
        master_percent: i32_of(&object["master_percent"]),
        periodic_percent: i32_of(&object["periodic_percent"]),
        spring_percent: i32_of(&object["spring_percent"]),
        damper_percent: i32_of(&object["damper_percent"]),
        friction_percent: i32_of(&object["friction_percent"]),
        idle_autocenter_percent: i32_of(&object["idle_autocenter_percent"]),
        soft_stop_enabled: object["soft_stop_enabled"].as_bool().unwrap(),
        soft_stop_percent: i32_of(&object["soft_stop_percent"]),
    }
}

fn runtime(object: &Value) -> RuntimeSettings {
    RuntimeSettings {
        range_degrees: i32_of(&object["range_degrees"]),
        master_gain: i32_of(&object["master_gain"]),
        periodic_gain: i32_of(&object["periodic_gain"]),
        spring_gain: i32_of(&object["spring_gain"]),
        damper_gain: i32_of(&object["damper_gain"]),
        friction_gain: i32_of(&object["friction_gain"]),
        boundary_force: i32_of(&object["boundary_force"]),
        idle_autocenter: i32_of(&object["idle_autocenter"]),
    }
}

fn rows<'a>(fixture: &'a Value, key: &str) -> &'a Vec<Value> {
    fixture[key].as_array().unwrap_or_else(|| panic!("{key}"))
}

#[test]
fn defaults_match() {
    let fixture = load("percent_conversion.json");
    assert_eq!(
        tuning(&fixture["default_tuning"]),
        WheelTuningSettings::DEFAULT
    );
    assert_eq!(
        runtime(&fixture["default_runtime"]),
        RuntimeSettings::DEFAULT
    );
    assert_eq!(
        int(&fixture["default_remembered_soft_stop_percent"]),
        i64::from(WheelTuningSettings::DEFAULT_SOFT_STOP_PERCENT)
    );
}

#[test]
fn percent_to_gain_matches_including_overflow() {
    let fixture = load("percent_conversion.json");
    let rows = rows(&fixture, "percent_to_gain");
    for row in rows {
        let percent = i32_of(&row["percent"]);
        // All seven percent fields share one conversion; drive it through master.
        let settings = WheelTuningSettings {
            master_percent: percent,
            ..WheelTuningSettings::DEFAULT
        };
        let converted = settings.to_runtime_settings().map(|r| r.master_gain);
        match &row["gain"] {
            Value::Null => {
                assert_eq!(row["error"]["type"], "System.OverflowException");
                assert_eq!(converted, None, "percent {percent}");
            }
            gain => assert_eq!(converted, Some(i32_of(gain)), "percent {percent}"),
        }
        // The same function backs every field, including soft stop when enabled.
        let soft = WheelTuningSettings {
            soft_stop_percent: percent,
            ..WheelTuningSettings::DEFAULT
        };
        assert_eq!(
            soft.to_runtime_settings().map(|r| r.boundary_force),
            row["gain"].as_i64().map(|g| g as i32)
        );
    }
    println!("percent_to_gain: {} of {} checked", rows.len(), rows.len());
}

#[test]
fn gain_to_percent_rounds_half_to_even() {
    let fixture = load("percent_conversion.json");
    let rows = rows(&fixture, "gain_to_percent");
    for row in rows {
        let gain = i32_of(&row["gain"]);
        let settings = RuntimeSettings {
            master_gain: gain,
            periodic_gain: gain,
            spring_gain: gain,
            damper_gain: gain,
            friction_gain: gain,
            idle_autocenter: gain,
            ..RuntimeSettings::DEFAULT
        };
        let tuning = WheelTuningSettings::from_runtime_settings(&settings, 30);
        let expected = i32_of(&row["percent"]);
        for actual in [
            tuning.master_percent,
            tuning.periodic_percent,
            tuning.spring_percent,
            tuning.damper_percent,
            tuning.friction_percent,
            tuning.idle_autocenter_percent,
        ] {
            assert_eq!(actual, expected, "gain {gain}");
        }
    }
    println!("gain_to_percent: {} of {} checked", rows.len(), rows.len());
}

#[test]
fn soft_stop_from_boundary_force_matches() {
    let fixture = load("percent_conversion.json");
    let rows = rows(&fixture, "soft_stop_from_boundary_force");
    for row in rows {
        let settings = RuntimeSettings {
            boundary_force: i32_of(&row["boundary_force"]),
            ..RuntimeSettings::DEFAULT
        };
        let tuning = WheelTuningSettings::from_runtime_settings(
            &settings,
            i32_of(&row["remembered_soft_stop_percent"]),
        );
        assert_eq!(
            tuning.soft_stop_enabled,
            row["soft_stop_enabled"].as_bool().unwrap(),
            "{row}"
        );
        assert_eq!(
            tuning.soft_stop_percent,
            i32_of(&row["soft_stop_percent"]),
            "{row}"
        );
    }
    println!(
        "soft_stop_from_boundary_force: {} of {} checked",
        rows.len(),
        rows.len()
    );
}

#[test]
fn full_conversions_match_both_ways() {
    let fixture = load("percent_conversion.json");
    let forward = rows(&fixture, "tuning_to_runtime");
    for row in forward {
        let input = tuning(&row["tuning"]);
        let converted = input.to_runtime_settings().expect("no overflow");
        assert_eq!(converted, runtime(&row["runtime"]), "{row}");
        assert_eq!(
            WheelTuningSettings::from_runtime_settings(&converted, 30),
            tuning(&row["round_trip_tuning_remembered_30"]),
            "{row}"
        );
        // Includes the "soft stop enabled at 0 %" row: it round-trips as disabled
        // and keeps the remembered strength.
        assert_eq!(
            WheelTuningSettings::from_runtime_settings(&converted, input.soft_stop_percent),
            tuning(&row["round_trip_tuning_remembered_input"]),
            "{row}"
        );
    }
    let backward = rows(&fixture, "runtime_to_tuning");
    for row in backward {
        let input = runtime(&row["runtime"]);
        let remembered = i32_of(&row["remembered_soft_stop_percent"]);
        assert_eq!(
            WheelTuningSettings::from_runtime_settings(&input, remembered),
            tuning(&row["tuning"]),
            "{row}"
        );
        assert_eq!(
            WheelTuningSettings::from_runtime_settings(&input, 77),
            tuning(&row["tuning_remembered_77"]),
            "{row}"
        );
    }
    println!(
        "tuning_to_runtime: {} of {0} checked; runtime_to_tuning: {} of {1} checked",
        forward.len(),
        backward.len()
    );
}

#[test]
fn tuning_validation_matches_per_model() {
    let fixture = load("percent_conversion.json");
    let rows = rows(&fixture, "tuning_validation");
    for row in rows {
        let definition = catalog::definition(model(&row["model"]));
        let result = validate_tuning(&tuning(&row["tuning"]), definition);
        assert_eq!(result.is_ok(), row["valid"].as_bool().unwrap(), "{row}");
        match (&result, &row["error"]) {
            (Ok(()), Value::Null) => {}
            (Err(error), Value::String(message)) => {
                assert_eq!(&error.to_string(), message, "{row}")
            }
            other => panic!("mismatch {other:?}"),
        }
    }
    println!(
        "tuning_validation: {} of {} checked",
        rows.len(),
        rows.len()
    );
}
