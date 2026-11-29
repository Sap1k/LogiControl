// SPDX-License-Identifier: GPL-3.0-or-later

//! Assertions ported from `tests/LogiControl.Protocol.Tests/ProtocolTests.cs`
//! and `ControlModelsTests.cs` that the fixtures do not already pin.

mod common;

use logicontrol_protocol::catalog::{
    self, COMPATIBILITY_PRODUCT_ID, LOGITECH_VENDOR_ID, MAXIMUM_CANDIDATES, WheelCapabilities,
};
use logicontrol_protocol::encoder::{ClassicWheelProtocol, FirmwareSlot, FirmwareSlotOperation};
use logicontrol_protocol::model::{
    ConditionKind, ConditionParameters, LogitechCommand, WheelModel,
};

fn protocol(model: WheelModel) -> ClassicWheelProtocol {
    ClassicWheelProtocol::new(catalog::definition(model)).unwrap()
}

#[test]
fn c294_dfgt_identity_is_revision_gated() {
    let identity = catalog::try_identify(0x046D, 0xC294, 0x1301).unwrap();
    assert_eq!(identity.model(), WheelModel::DrivingForceGT);
    assert_eq!(identity.presented_product_id(), 0xC294);
    assert!(!identity.is_preferred_mode());
}

#[test]
fn dfgt_native_switch_matches_golden_vectors() {
    let identity = catalog::try_identify(0x046D, 0xC294, 0x1301).unwrap();
    let steps = identity.definition.preferred_mode_switch.steps;
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].command.0, [0xF8, 0x0A, 0, 0, 0, 0, 0]);
    assert_eq!(steps[1].command.0, [0xF8, 0x09, 0x03, 0x01, 0, 0, 0]);
    assert_eq!(identity.definition.preferred_product_id(), 0xC29A);
}

#[test]
fn overlapping_classic_revisions_identify_in_specific_order() {
    for (revision, expected) in [
        (0x1234, WheelModel::G27),
        (0x1224, WheelModel::G25),
        (0x1210, WheelModel::G25),
    ] {
        assert_eq!(
            catalog::try_identify(0x046D, 0xC294, revision)
                .unwrap()
                .model(),
            expected
        );
    }
}

#[test]
fn unknown_c294_revision_and_other_vendor_are_rejected() {
    assert_eq!(
        catalog::try_identify(0x046D, COMPATIBILITY_PRODUCT_ID, 0x2000),
        None
    );
    assert_eq!(catalog::try_identify(0x1234, 0xC294, 0x1301), None);
    // A product ID alone never identifies a model: every revision outside the
    // four matchers is unidentified for every PID.
    for version in [0x0000u16, 0x0FFF, 0x2000, 0xFFFF] {
        for product_id in [0xC294u16, 0xC298, 0xC299, 0xC29A, 0xC29B] {
            assert_eq!(
                catalog::try_identify(LOGITECH_VENDOR_ID, product_id, version),
                None
            );
        }
    }
    assert_eq!(MAXIMUM_CANDIDATES, 8);
}

#[test]
fn classic_definitions_describe_preferred_mode_without_model_branches() {
    let cases: [(WheelModel, u16, u16, &[u8]); 4] = [
        (
            WheelModel::DrivingForceGT,
            0x1301,
            0xC29A,
            &[0xF8, 0x0A, 0, 0, 0, 0, 0, 0xF8, 0x09, 0x03, 0x01, 0, 0, 0],
        ),
        (
            WheelModel::G27,
            0x1234,
            0xC29B,
            &[0xF8, 0x0A, 0, 0, 0, 0, 0, 0xF8, 0x09, 0x04, 0x01, 0, 0, 0],
        ),
        (
            WheelModel::G25,
            0x1201,
            0xC299,
            &[0xF8, 0x10, 0, 0, 0, 0, 0],
        ),
        (
            WheelModel::DrivingForcePro,
            0x1001,
            0xC298,
            &[0xF8, 0x01, 0, 0, 0, 0, 0],
        ),
    ];
    for (model, revision, preferred, flattened) in cases {
        let definition = catalog::definition(model);
        assert!(definition.matches_revision(revision));
        assert_eq!(definition.preferred_product_id(), preferred);
        assert_eq!(definition.preferred_presentation().product_id, preferred);
        assert!(definition.preferred_presentation().is_preferred);
        assert_eq!(
            definition.minimum_range_degrees(),
            if model == WheelModel::DrivingForcePro {
                200
            } else {
                40
            }
        );
        assert_eq!(definition.maximum_range_degrees(), 900);
        assert!(
            definition
                .capabilities
                .contains(WheelCapabilities::NATIVE_FRICTION)
        );
        for presentation in definition.presentations {
            assert_eq!(presentation.report_layout.output_report_len, 8);
            assert_eq!(presentation.report_layout.report_id, 0);
            assert_eq!(presentation.report_layout.command_payload_len, 7);
        }
        let commands: Vec<u8> = definition
            .preferred_mode_switch
            .steps
            .iter()
            .flat_map(|step| step.command.0)
            .collect();
        assert_eq!(commands, flattened);
        let steps = definition.preferred_mode_switch.steps;
        assert!(steps[steps.len() - 1].detach_expected);
        assert!(steps[..steps.len() - 1].iter().all(|s| !s.detach_expected));
        assert_eq!(definition.validate(), Ok(()));
    }
}

#[test]
fn lower_presentations_resolve_to_physical_model() {
    for (product_id, revision, model, preferred) in [
        (0xC294, 0x1234, WheelModel::G27, false),
        (0xC298, 0x1234, WheelModel::G27, false),
        (0xC299, 0x1234, WheelModel::G27, false),
        (0xC29B, 0x1234, WheelModel::G27, true),
        (0xC294, 0x1201, WheelModel::G25, false),
        (0xC298, 0x1201, WheelModel::G25, false),
        (0xC299, 0x1201, WheelModel::G25, true),
        (0xC294, 0x1001, WheelModel::DrivingForcePro, false),
        (0xC298, 0x1001, WheelModel::DrivingForcePro, true),
    ] {
        let identity = catalog::try_identify(LOGITECH_VENDOR_ID, product_id, revision).unwrap();
        assert_eq!(identity.model(), model);
        assert_eq!(identity.is_preferred_mode(), preferred);
        assert_eq!(identity.presentation.product_id, product_id);
    }
}

#[test]
fn protocol_profile_without_native_friction_uses_damper_encoding() {
    let dfgt = catalog::definition(WheelModel::DrivingForceGT);
    let mut profile = dfgt.protocol_profile;
    profile.supports_native_friction = false;
    let protocol = ClassicWheelProtocol::from_parts(profile, dfgt.steering_range).unwrap();
    let condition = ConditionParameters {
        kind: ConditionKind::Friction,
        offset: 0,
        positive_coefficient: -700,
        negative_coefficient: -700,
        positive_saturation: 10_000,
        negative_saturation: 10_000,
        dead_band: 0,
    };
    let command = protocol.condition(
        FirmwareSlot::new(1).unwrap(),
        FirmwareSlotOperation::Start,
        &condition,
    );
    assert_eq!(command.0[1], 0x0C);
}

#[test]
fn protocol_range_validation_and_encoding_agree_with_wheel_definition() {
    for model in WheelModel::ALL {
        let definition = catalog::definition(model);
        let protocol = protocol(model);
        for degrees in 0..=901 {
            let supported = definition.steering_range.supports(degrees);
            assert_eq!(protocol.is_range_supported(degrees), supported);
            match protocol.range(degrees) {
                Ok(sequence) => {
                    assert!(supported);
                    assert!(!sequence.is_empty());
                    assert_eq!(sequence.len(), sequence.as_slice().len());
                }
                Err(error) => {
                    assert!(!supported);
                    assert_eq!(error.degrees, degrees);
                }
            }
        }
        assert!(protocol.range(i32::MIN).is_err());
        assert!(protocol.range(i32::MAX).is_err());
    }
}

#[test]
fn continuous_range_wheels_accept_interior_values() {
    for model in [WheelModel::DrivingForceGT, WheelModel::G25, WheelModel::G27] {
        let protocol = protocol(model);
        for degrees in [40, 540, 900] {
            assert!(protocol.is_range_supported(degrees));
        }
    }
    let dfp = protocol(WheelModel::DrivingForcePro);
    assert!(!dfp.is_range_supported(540));
    assert!(dfp.range(540).is_err());
}

#[test]
fn every_wheel_uses_direct_constant_encoding_in_every_firmware_slot() {
    for model in WheelModel::ALL {
        let protocol = protocol(model);
        for index in 0..4u8 {
            let slot = FirmwareSlot::new(index).unwrap();
            let command = protocol.constant(slot, FirmwareSlotOperation::Start, 10_000);
            let report = [&[protocol.report_id()][..], &command.0[..]].concat();
            let slot = usize::from(index);
            assert_eq!(report[2], 0x00);
            // Full positive force (turn right) is 0x01 since the sign fix of
            // 2026-11-29; the legacy encoder produced 0xFF.
            assert_eq!(report[3 + slot], 0x01);
            assert!(report[3..3 + slot].iter().all(|b| *b == 0));
            assert!(report[4 + slot..].iter().all(|b| *b == 0));
        }
    }
}

#[test]
fn constant_force_midpoints() {
    // ±5000 are the only inputs whose scaled value is an exact midpoint
    // (±63.5); away-from-zero and half-to-even both give ±64 there. The bytes
    // are mirrored about 0x80 relative to the legacy encoder: positive turns
    // right, which is below 0x80 (hardware observation, 2026-11-29).
    let protocol = protocol(WheelModel::DrivingForceGT);
    let slot = FirmwareSlot::CONSTANT;
    assert_eq!(
        protocol
            .constant(slot, FirmwareSlotOperation::Start, 5_000)
            .0[2],
        0x40
    );
    assert_eq!(
        protocol
            .constant(slot, FirmwareSlotOperation::Start, -5_000)
            .0[2],
        0xC0
    );
    assert_eq!(
        protocol.constant(slot, FirmwareSlotOperation::Start, 39).0[2],
        0x80
    );
    assert_eq!(
        protocol.constant(slot, FirmwareSlotOperation::Start, 40).0[2],
        0x7F
    );
}

#[test]
fn command_storage_is_a_value() {
    let source = [0xF8, 0x0A, 0, 0, 0, 0, 0];
    let command = LogitechCommand(source);
    let mut copy = *command.bytes();
    copy[1] = 0;
    assert_ne!(copy, *command.bytes());
    assert_eq!(command.bytes()[1], 0x0A);
}

#[cfg(feature = "control")]
mod control_models {
    use logicontrol_protocol::catalog::{self, TuningValidationError, validate_tuning};
    use logicontrol_protocol::control::WheelTuningSettings;
    use logicontrol_protocol::ipc::ErrorKind;
    use logicontrol_protocol::model::WheelModel;

    #[test]
    fn percentage_settings_round_trip_and_keep_disabled_soft_stop_strength() {
        let settings = WheelTuningSettings {
            range_degrees: 540,
            master_percent: 75,
            periodic_percent: 60,
            spring_percent: 50,
            damper_percent: 40,
            friction_percent: 30,
            idle_autocenter_percent: 20,
            soft_stop_enabled: false,
            soft_stop_percent: 35,
        };
        let runtime = settings.to_runtime_settings().unwrap();
        let round_trip =
            WheelTuningSettings::from_runtime_settings(&runtime, settings.soft_stop_percent);
        assert_eq!(runtime.master_gain, 7_500);
        assert_eq!(runtime.boundary_force, 0);
        assert!(!round_trip.soft_stop_enabled);
        assert_eq!(round_trip.soft_stop_percent, 35);
        assert_eq!(
            validate_tuning(&round_trip, catalog::definition(WheelModel::DrivingForceGT)),
            Ok(())
        );
    }

    #[test]
    fn discrete_driving_force_pro_range_rejects_intermediate_value() {
        let settings = WheelTuningSettings {
            range_degrees: 540,
            ..WheelTuningSettings::DEFAULT
        };
        let error = validate_tuning(&settings, catalog::definition(WheelModel::DrivingForcePro))
            .unwrap_err();
        assert!(error.to_string().contains("does not support"));
        assert_eq!(error.error_kind(), ErrorKind::RangeUnsupported);
        let percent = WheelTuningSettings {
            master_percent: 101,
            ..WheelTuningSettings::DEFAULT
        };
        assert_eq!(
            validate_tuning(&percent, catalog::definition(WheelModel::G27)),
            Err(TuningValidationError::PercentOutOfRange)
        );
    }
}
