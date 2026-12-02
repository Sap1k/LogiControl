// SPDX-License-Identifier: GPL-3.0-or-later

//! Every vector in `fixtures/legacy/golden_reports.json` reproduced through the
//! Rust catalog and encoders.
//!
//! One deviation is applied as a rule rather than a table: the constant-force
//! vectors pin the legacy, reversed sign, so the fixture byte for magnitude
//! `m` is expected for `-m` (see `evaluate`).

mod common;

use common::*;
use logicontrol_protocol::catalog::{self, SteeringRangeStrategy, UsbPresentationMode};
use logicontrol_protocol::encoder::{ClassicWheelProtocol, FirmwareSlot, FirmwareSlotOperation};
use logicontrol_protocol::model::{
    ConditionKind, ConditionParameters, LogitechCommand, WheelModel,
};
use serde_json::Value;

const EXPECTED_VECTORS: usize = 2118;
const EXPECTED_IDENTITY_ROWS: usize = 216;
/// The legacy `WheelCapabilities` value of every classic wheel (all five flags).
const LEGACY_ALL_CAPABILITIES: i64 = 0x1F;

/// Mirrors the HID crate's report formatter (`HidOutputReportFormatter`):
/// report ID, the seven command bytes, zero padding. `None` when the report
/// cannot hold the command.
fn format_report(
    command: &LogitechCommand,
    report_id: u8,
    output_report_len: usize,
) -> Option<Vec<u8>> {
    if output_report_len < LogitechCommand::LENGTH + 1 {
        return None;
    }
    let mut report = vec![0u8; output_report_len];
    report[0] = report_id;
    report[1..=LogitechCommand::LENGTH].copy_from_slice(command.bytes());
    Some(report)
}

fn protocol(model: WheelModel, native_friction: bool) -> ClassicWheelProtocol {
    let mut definition = *catalog::definition(model);
    definition.protocol_profile.supports_native_friction = native_friction;
    ClassicWheelProtocol::new(&definition)
}

fn reports(protocol: &ClassicWheelProtocol, commands: &[LogitechCommand]) -> Vec<String> {
    commands
        .iter()
        .map(|command| {
            to_hex(
                &format_report(command, protocol.report_id(), protocol.report_len())
                    .expect("report"),
            )
        })
        .collect()
}

/// The fixture's slot (any integer; the legacy encoders threw outside `0..=3`).
fn firmware_slot(value: &Value) -> Option<FirmwareSlot> {
    u8::try_from(i32_of(value)).ok().and_then(FirmwareSlot::new)
}

fn operation(value: &Value) -> FirmwareSlotOperation {
    match enum_name(value) {
        "start" => FirmwareSlotOperation::Start,
        "stop" => FirmwareSlotOperation::Stop,
        "update" => FirmwareSlotOperation::Update,
        other => panic!("unknown operation {other}"),
    }
}

fn mode_name(mode: UsbPresentationMode) -> (&'static str, i64) {
    match mode {
        UsbPresentationMode::DrivingForceCompatibility => ("driving_force_compatibility", 0),
        UsbPresentationMode::DrivingForcePro => ("driving_force_pro", 1),
        UsbPresentationMode::G25 => ("g25", 2),
        UsbPresentationMode::DrivingForceGT => ("driving_force_g_t", 3),
        UsbPresentationMode::G27 => ("g27", 4),
    }
}

/// `ClassicWheelProtocol::spring`, `damper` or `friction`.
type ConditionWriter = fn(
    &ClassicWheelProtocol,
    FirmwareSlot,
    FirmwareSlotOperation,
    &ConditionParameters,
) -> LogitechCommand;

/// What a vector maps to. `Ok(None)` means the entry is outside this crate's API.
type Outcome = Result<Option<Vec<String>>, String>;

fn model_of(inputs: &Value) -> WheelModel {
    model(&inputs["model"])
}

fn evaluate(entry: &Value) -> Outcome {
    let inputs = &entry["inputs"];
    let call = entry["call"].as_str().expect("call");
    let has = |key: &str| inputs.get(key).is_some();

    // v1 IPC header: replaced by the v2 header golden vectors in `ipc_golden.rs`.
    if has("major") && has("session_id") {
        return Ok(None);
    }

    // HidOutputReportFormatter vectors: checked against the formatter mirror above.
    if has("command") && has("output_report_byte_length") && !has("steps") {
        let command = LogitechCommand(
            hex(inputs["command"].as_str().expect("command"))
                .try_into()
                .expect("7 bytes"),
        );
        let length = usize::try_from(int(&inputs["output_report_byte_length"])).expect("length");
        let report_id = u8::try_from(int(&inputs["report_id"])).expect("report id");
        return format_report(&command, report_id, length)
            .map(|r| Some(vec![to_hex(&r)]))
            .ok_or_else(|| "report too short".to_owned());
    }

    // Mode-switch plans: full definition shape plus formatted reports.
    if has("steps") {
        let definition = catalog::definition(model_of(inputs));
        assert_eq!(
            definition.display_name,
            inputs["display_name"].as_str().unwrap()
        );
        assert_eq!(
            i64::from(definition.preferred_product_id()),
            int(&inputs["preferred_product_id"])
        );
        assert_eq!(
            definition.minimum_range_degrees() as i64,
            int(&inputs["min_range_degrees"])
        );
        assert_eq!(
            definition.maximum_range_degrees() as i64,
            int(&inputs["max_range_degrees"])
        );
        let discrete: Vec<i64> = inputs["discrete_ranges"]
            .as_array()
            .unwrap()
            .iter()
            .map(int)
            .collect();
        let ours: Vec<i64> = definition
            .steering_range
            .discrete_degrees
            .iter()
            .map(|d| i64::from(*d))
            .collect();
        assert_eq!(ours, discrete);
        // Recorded deviation: the legacy `WheelCapabilities` flags are not
        // modelled. Every classic wheel had all five (native mode switch,
        // steering range, autocenter, force feedback, native friction =
        // 0x1F); native friction is `supports_native_friction`, checked below.
        assert_eq!(int(&inputs["capabilities"]), LEGACY_ALL_CAPABILITIES);
        let strategy = match definition.protocol_profile.steering_range {
            SteeringRangeStrategy::ExtendedCommand81 => ("extended_command81", 0),
            SteeringRangeStrategy::DrivingForceProDiscrete => ("driving_force_pro_discrete", 1),
        };
        assert_eq!(enum_name(&inputs["range_strategy"]), strategy.0);
        assert_eq!(int(&inputs["range_strategy"]["value"]), strategy.1);
        assert_eq!(
            definition.protocol_profile.supports_native_friction,
            inputs["supports_native_friction"].as_bool().unwrap()
        );
        let matchers = inputs["revision_matchers"].as_array().unwrap();
        assert_eq!(matchers.len(), definition.revision_matchers.len());
        for (matcher, expected) in definition.revision_matchers.iter().zip(matchers) {
            assert_eq!(i64::from(matcher.mask), int(&expected["mask"]));
            assert_eq!(i64::from(matcher.expected), int(&expected["expected"]));
        }
        let presentations = inputs["presentations"].as_array().unwrap();
        assert_eq!(presentations.len(), definition.presentations.len());
        for (presentation, expected) in definition.presentations.iter().zip(presentations) {
            assert_eq!(
                i64::from(presentation.product_id),
                int(&expected["product_id"])
            );
            let (name, value) = mode_name(presentation.mode);
            assert_eq!(enum_name(&expected["mode"]), name);
            assert_eq!(int(&expected["mode"]["value"]), value);
            assert_eq!(
                presentation.is_preferred,
                expected["is_preferred"].as_bool().unwrap()
            );
            assert_eq!(
                presentation.report_layout.output_report_len as i64,
                int(&expected["report_length"])
            );
            assert_eq!(
                i64::from(presentation.report_layout.report_id),
                int(&expected["report_id"])
            );
        }
        let steps = inputs["steps"].as_array().unwrap();
        assert_eq!(steps.len(), definition.preferred_mode_switch.steps.len());
        for (step, expected) in definition.preferred_mode_switch.steps.iter().zip(steps) {
            assert_eq!(
                to_hex(step.command.bytes()),
                expected["command"].as_str().unwrap()
            );
            assert_eq!(i64::from(step.report_id), int(&expected["report_id"]));
            assert_eq!(
                step.detach_expected,
                expected["detach_expected"].as_bool().unwrap()
            );
        }
        let length = usize::try_from(int(&inputs["output_report_byte_length"])).unwrap();
        return Ok(Some(
            definition
                .preferred_mode_switch
                .steps
                .iter()
                .map(|step| to_hex(&format_report(&step.command, step.report_id, length).unwrap()))
                .collect(),
        ));
    }

    // Mode-switch commands (7 bytes) by identity or by model.
    if call.contains("PreferredModeSwitch.Steps[*].Command") {
        let definition = if has("vendor_id") {
            catalog::try_identify(
                u16_of(&inputs["vendor_id"]),
                u16_of(&inputs["product_id"]),
                u16_of(&inputs["version_number"]),
            )
            .ok_or("not identified")?
            .definition
        } else {
            catalog::definition(model_of(inputs))
        };
        return Ok(Some(
            definition
                .preferred_mode_switch
                .steps
                .iter()
                .map(|step| to_hex(step.command.bytes()))
                .collect(),
        ));
    }

    let native_friction = inputs
        .get("native_friction")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let p = protocol(model_of(inputs), native_friction);
    let slot = || firmware_slot(&inputs["slot"]).ok_or_else(|| "slot out of range".to_owned());

    // Raw spring/damper/friction writers. Their legacy arguments map onto
    // `ConditionParameters`: centre = offset, left = negative, right = positive.
    if has("method") {
        let (kind, write): (ConditionKind, ConditionWriter) =
            match inputs["method"].as_str().unwrap() {
                "write_spring" => (ConditionKind::Spring, ClassicWheelProtocol::spring),
                "write_damper" => (ConditionKind::Damper, ClassicWheelProtocol::damper),
                "write_friction" => (ConditionKind::Friction, ClassicWheelProtocol::friction),
                other => panic!("unknown method {other}"),
            };
        let parameters = ConditionParameters {
            kind,
            offset: i32_of(&inputs["center"]),
            dead_band: i32_of(&inputs["dead_band"]),
            negative_coefficient: i32_of(&inputs["left_coefficient"]),
            positive_coefficient: i32_of(&inputs["right_coefficient"]),
            negative_saturation: i32_of(&inputs["left_saturation"]),
            positive_saturation: i32_of(&inputs["right_saturation"]),
        };
        let command = write(&p, slot()?, operation(&inputs["operation"]), &parameters);
        return Ok(Some(reports(&p, &[command])));
    }

    // WriteCondition, with the condition either nested or flat.
    if has("condition") || has("kind") {
        let object = if has("condition") {
            &inputs["condition"]
        } else {
            inputs
        };
        let parameters = condition_parameters(object);
        return Ok(Some(reports(
            &p,
            &[p.condition(slot()?, operation(&inputs["operation"]), &parameters)],
        )));
    }

    if has("degrees") {
        let degrees = i32_of(&inputs["degrees"]);
        if let Some(supported) = inputs.get("supported") {
            assert_eq!(p.is_range_supported(degrees), supported.as_bool().unwrap());
        }
        return p
            .range(degrees)
            .map(|sequence| Some(reports(&p, sequence.as_slice())))
            .map_err(|error| error.to_string());
    }

    if has("magnitude") && has("slot") {
        // Recorded deviation: the legacy encoder had the constant-force sign
        // reversed (on a physical wheel, a "left" force turned it right;
        // hardware observation 2026-11-29). The fixture byte for magnitude m
        // is now produced for -m, so every constant-force vector is checked
        // through that one transformation instead of a per-row table.
        // `saturating_neg` maps i32::MIN to i32::MAX; both clamp to the full
        // scale, so the rule holds at the extremes too.
        let command = p.constant(
            slot()?,
            operation(&inputs["operation"]),
            i32_of(&inputs["magnitude"]).saturating_neg(),
        );
        return Ok(Some(reports(&p, &[command])));
    }

    if has("magnitude") {
        return Ok(Some(reports(
            &p,
            &[p.autocenter_parameters(i32_of(&inputs["magnitude"]))],
        )));
    }

    if has("slot") {
        return Ok(Some(reports(&p, &[p.slot_stop(slot()?)])));
    }

    let command = if call.ends_with("WriteStopAll") {
        p.stop_all()
    } else if call.ends_with("WriteDisableAutocenter") {
        p.disable_autocenter()
    } else if call.ends_with("WriteEnableAutocenter") {
        p.enable_autocenter()
    } else {
        panic!("unmapped golden vector: {entry}");
    };
    Ok(Some(reports(&p, &[command])))
}

#[test]
fn every_golden_report_vector_reproduces() {
    let fixture = load("golden_reports.json");
    let vectors = fixture["vectors"].as_array().expect("vectors");
    assert_eq!(vectors.len(), EXPECTED_VECTORS);

    let mut checked = 0usize;
    let mut not_mapped = Vec::new();
    let mut failures = Vec::new();
    for entry in vectors {
        let name = entry["name"].as_str().unwrap();
        let expected_bytes: Option<Vec<String>> = entry["bytes"].as_array().map(|list| {
            list.iter()
                .map(|b| b.as_str().unwrap().to_owned())
                .collect()
        });
        let expected_error = !entry["error"].is_null();
        match evaluate(entry) {
            Ok(None) => not_mapped.push(name.to_owned()),
            Ok(Some(actual)) => {
                if expected_error || expected_bytes.as_ref() != Some(&actual) {
                    failures.push(format!(
                        "{name}: expected {expected_bytes:?}, got {actual:?}"
                    ));
                }
                checked += 1;
            }
            Err(error) => {
                if !expected_error {
                    failures.push(format!("{name}: unexpected rejection {error}"));
                }
                checked += 1;
            }
        }
    }
    println!(
        "golden_reports.json: {checked} of {} vectors checked; not mapped: {not_mapped:?}",
        vectors.len()
    );
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures.join("\n")
    );
    // Only the v1 IPC header vector is outside the v2 API.
    assert_eq!(not_mapped, ["ipc_header_start_effect"]);
    assert_eq!(checked, EXPECTED_VECTORS - 1);
    assert_eq!(fixture["existing_test_vectors_verified"].as_i64(), Some(33));
}

/// The constant-force sign deviation applied in `evaluate` still exists: every
/// legacy constant-force vector off centre differs from the current encoder
/// when the magnitude is NOT negated, and the centred ones do not. Fails if
/// the deviation rule became unnecessary or the fixture stopped covering it.
#[test]
fn constant_force_sign_deviation_still_applies() {
    let fixture = load("golden_reports.json");
    let mut off_centre = 0usize;
    for entry in fixture["vectors"].as_array().expect("vectors") {
        let inputs = &entry["inputs"];
        let Some(bytes) = entry["bytes"].as_array() else {
            continue;
        };
        if inputs.get("magnitude").is_none() || inputs.get("slot").is_none() {
            continue;
        }
        let Some(slot) = firmware_slot(&inputs["slot"]) else {
            continue;
        };
        let p = protocol(model_of(inputs), true);
        let unmirrored = p.constant(
            slot,
            operation(&inputs["operation"]),
            i32_of(&inputs["magnitude"]),
        );
        let unmirrored = reports(&p, &[unmirrored]);
        let expected: Vec<String> = bytes
            .iter()
            .map(|b| b.as_str().unwrap().to_owned())
            .collect();
        let legacy_byte = hex(&expected[0])[3 + usize::from(slot.index())];
        let name = entry["name"].as_str().unwrap();
        if legacy_byte == 0x80 {
            assert_eq!(unmirrored, expected, "{name}: centre must not change");
        } else {
            assert_ne!(unmirrored, expected, "{name}: deviation no longer occurs");
            off_centre += 1;
        }
    }
    assert!(off_centre > 0, "no off-centre constant-force vectors left");
}

#[test]
fn identity_matrix_reproduces() {
    let fixture = load("golden_reports.json");
    let rows = fixture["identity_matrix"]
        .as_array()
        .expect("identity_matrix");
    assert_eq!(rows.len(), EXPECTED_IDENTITY_ROWS);
    let mut identified = 0;
    for row in rows {
        let vendor_id = u16_of(&row["vendor_id"]);
        let product_id = u16_of(&row["product_id"]);
        let version = u16_of(&row["version_number"]);
        let identity = catalog::try_identify(vendor_id, product_id, version);
        let context = format!("{vendor_id:04X}:{product_id:04X} rev {version:04X}");
        assert_eq!(
            identity.is_some(),
            row["identified"].as_bool().unwrap(),
            "{context}"
        );
        match identity {
            None => {
                assert!(row["model"].is_null(), "{context}");
                assert!(row["presentation_mode"].is_null(), "{context}");
            }
            Some(identity) => {
                identified += 1;
                assert_eq!(
                    model_name(identity.model()),
                    enum_name(&row["model"]),
                    "{context}"
                );
                assert_eq!(
                    i64::from(u8::from(identity.model())),
                    int(&row["model"]["value"]),
                    "{context}"
                );
                let (name, value) = mode_name(identity.presentation.mode);
                assert_eq!(name, enum_name(&row["presentation_mode"]), "{context}");
                assert_eq!(value, int(&row["presentation_mode"]["value"]), "{context}");
                assert_eq!(
                    identity.is_preferred_mode(),
                    row["is_preferred_mode"].as_bool().unwrap(),
                    "{context}"
                );
                assert_eq!(
                    i64::from(identity.definition.preferred_product_id()),
                    int(&row["preferred_product_id"]),
                    "{context}"
                );
                assert_eq!(identity.presented_product_id(), product_id);
                assert_eq!(identity.version_number, version);
                assert_eq!(identity.vendor_id, vendor_id);
            }
        }
    }
    println!(
        "golden_reports.json identity_matrix: {} of {} rows checked ({identified} identified)",
        rows.len(),
        rows.len()
    );
}
