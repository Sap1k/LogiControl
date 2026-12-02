// SPDX-License-Identifier: GPL-3.0-or-later

//! The provider registration table against `fixtures/legacy/registration_plan.json`,
//! `provider_mapping.json` and the DirectInput GUIDs in `di_layout.*.json`.

mod common;

use common::*;
use logicontrol_protocol::catalog;
use logicontrol_protocol::model::{ForceEffectKind, WheelModel};
use logicontrol_protocol::provider_registry::*;

fn kind_name(kind: ForceEffectKind) -> &'static str {
    match kind {
        ForceEffectKind::Constant => "constant",
        ForceEffectKind::Ramp => "ramp",
        ForceEffectKind::Square => "square",
        ForceEffectKind::Sine => "sine",
        ForceEffectKind::Triangle => "triangle",
        ForceEffectKind::SawtoothUp => "sawtooth_up",
        ForceEffectKind::SawtoothDown => "sawtooth_down",
        ForceEffectKind::Spring => "spring",
        ForceEffectKind::Damper => "damper",
        ForceEffectKind::Friction => "friction",
        ForceEffectKind::Inertia => "inertia",
        ForceEffectKind::Custom => "custom",
    }
}

#[test]
fn registry_values_match_the_plan_byte_for_byte() {
    let fixture = load("registration_plan.json");
    let plan = &fixture["plan"];
    let values = &fixture["registry_values"];

    assert_eq!(plan["clsid"], PROVIDER_CLSID_STRING);
    let product_ids: Vec<String> = SUPPORTED_PRODUCT_IDS
        .iter()
        .map(|p| format!("{p:04X}"))
        .collect();
    let expected_ids: Vec<&str> = plan["productIds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(product_ids, expected_ids);

    // OEM roots: HKLM then HKCU, each product in order.
    let oem_roots: Vec<String> = ["HKLM", "HKCU"]
        .iter()
        .flat_map(|hive| {
            SUPPORTED_PRODUCT_IDS
                .iter()
                .map(move |pid| format!("{hive}:\\{OEM_BASE_KEY}\\{}", oem_key_name(*pid)))
        })
        .collect();
    let expected_roots: Vec<&str> = plan["oemRoots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(oem_roots, expected_roots);
    let class_roots: Vec<String> = [COM_CLASS_KEY_64, COM_CLASS_KEY_32]
        .iter()
        .map(|k| format!("HKLM:\\{k}"))
        .collect();
    let expected_class: Vec<&str> = plan["classRoots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(class_roots, expected_class);

    let com = &values["com_class"];
    assert_eq!(com["default_value"], COM_CLASS_NAME);
    assert_eq!(
        com["in_proc_server32"]["threading_model"]["value"],
        COM_THREADING_MODEL
    );

    let oem = &values["oem_force_feedback"];
    assert_eq!(
        oem["attributes"]["hex"],
        to_hex(&OEM_FORCE_FEEDBACK_ATTRIBUTES)
    );
    assert_eq!(oem["clsid"]["value"], PROVIDER_CLSID_STRING);
    assert_eq!(
        int(&oem["software_params"]),
        i64::from(SOFTWARE_EFFECT_PARAMS)
    );
    assert_eq!(
        int(&oem["condition_params"]),
        i64::from(CONDITION_EFFECT_PARAMS)
    );

    let effects = oem["effects"].as_array().unwrap();
    assert_eq!(effects.len(), EFFECT_REGISTRATIONS.len());
    for (registration, expected) in EFFECT_REGISTRATIONS.iter().zip(effects) {
        assert_eq!(registration.guid_string, expected["guid"].as_str().unwrap());
        assert_eq!(registration.name, expected["name"].as_str().unwrap());
        assert_eq!(
            i64::from(registration.effect_id),
            int(&expected["effect_id"])
        );
        assert_eq!(
            i64::from(registration.effect_type),
            int(&expected["effect_type"])
        );
        assert_eq!(
            i64::from(registration.static_params),
            int(&expected["static_params"])
        );
        assert_eq!(
            i64::from(registration.dynamic_params),
            int(&expected["dynamic_params"])
        );
        assert_eq!(i64::from(registration.coords), int(&expected["coords"]));
        assert_eq!(
            to_hex(&registration.attributes()),
            expected["attributes_hex"].as_str().unwrap()
        );
    }

    assert_eq!(
        values["axes"]["attributes"]["hex"],
        to_hex(&AXIS_ATTRIBUTES)
    );
    assert_eq!(
        values["axes"]["ff_attributes"]["hex"],
        to_hex(&AXIS_FF_ATTRIBUTES)
    );
    println!(
        "registration_plan.json: {} effects, 4 product IDs, OEM/axis/COM values checked",
        effects.len()
    );
}

#[test]
fn effect_guids_match_directinput_on_both_architectures() {
    for file in ["di_layout.x64.json", "di_layout.x86.json"] {
        let layout = load(file);
        let guids = &layout["guids"];
        let names = [
            "GUID_ConstantForce",
            "GUID_RampForce",
            "GUID_Square",
            "GUID_Sine",
            "GUID_Triangle",
            "GUID_SawtoothUp",
            "GUID_SawtoothDown",
            "GUID_Spring",
            "GUID_Damper",
            "GUID_Inertia",
            "GUID_Friction",
            "GUID_CustomForce",
        ];
        for (registration, name) in EFFECT_REGISTRATIONS.iter().zip(names) {
            assert_eq!(
                guids[name].as_str().unwrap(),
                registration.guid_string,
                "{file} {name}"
            );
            let parsed =
                uuid::Uuid::parse_str(registration.guid_string.trim_matches(['{', '}'])).unwrap();
            assert_eq!(parsed, registration.guid);
            assert_eq!(registration_for_guid(&parsed), Some(registration));
        }
        let constants = &layout["constants"];
        assert_eq!(int(&constants["DIEFF_CARTESIAN"]), i64::from(EFFECT_COORDS));
    }
}

#[test]
fn effect_ids_map_to_kinds_as_the_provider_does() {
    let mapping = load("provider_mapping.json");
    let entries = mapping["effect_id_to_kind"]["entries"].as_array().unwrap();
    assert_eq!(entries.len(), EFFECT_REGISTRATIONS.len());
    for entry in entries {
        let id = u32_of(&entry["effect_id"]);
        let kind = kind_for_effect_id(id).unwrap_or_else(|| panic!("effect id {id}"));
        assert_eq!(kind_name(kind), enum_name(&entry["kind"]));
        assert_eq!(i64::from(kind as u8), int(&entry["kind_id"]));
    }
    for id in [11, 12, 0xFF, 0x101, u32::MAX] {
        assert_eq!(kind_for_effect_id(id), None);
    }
}

#[test]
fn supported_product_ids_are_the_native_presentations() {
    let natives: Vec<u16> = [
        WheelModel::DrivingForceGT,
        WheelModel::G27,
        WheelModel::G25,
        WheelModel::DrivingForcePro,
    ]
    .iter()
    .map(|model| catalog::definition(*model).preferred_product_id())
    .collect();
    assert_eq!(natives, SUPPORTED_PRODUCT_IDS);
}
