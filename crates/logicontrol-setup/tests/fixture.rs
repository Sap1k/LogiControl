// SPDX-License-Identifier: GPL-3.0-or-later

//! The plan reproduces `fixtures/legacy/registration_plan.json` (port of
//! `RegistrationPlanTests.cs`, extended to every value and byte).

use logicontrol_protocol::provider_registry as pr;
use logicontrol_setup::Plan;
use logicontrol_setup::plan::{self, Section};
use logicontrol_setup::value::{Hive, KeyLocation, RegValue, View, hex};
use serde_json::Value;

fn fixture() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/legacy/registration_plan.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// Renders a location the way the legacy script printed it. The 32-bit view
/// of `SOFTWARE\Classes` is `WOW6432Node` on disk; the tool reaches it with
/// `KEY_WOW64_32KEY` instead of spelling the path.
fn legacy_path(key: &KeyLocation) -> String {
    let hive = match key.hive {
        Hive::LocalMachine => "HKLM:",
        Hive::CurrentUser => "HKCU:",
    };
    let path = match key.view {
        View::Bits32 if key.path.starts_with(pr::COM_CLASS_KEY_64) => {
            key.path
                .replacen(pr::COM_CLASS_KEY_64, pr::COM_CLASS_KEY_32, 1)
        }
        _ => key.path.clone(),
    };
    format!("{hive}\\{path}")
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn plan_matches_legacy_fixture() {
    let fixture = fixture();
    let legacy = &fixture["plan"];
    let values = &fixture["registry_values"];
    let plan = Plan::new("{X64_DLL}", "{X86_DLL}");

    // RegistrationPlanTests.cs assertions.
    assert!(!legacy["changed"].as_bool().unwrap());
    assert_eq!(legacy["clsid"], pr::PROVIDER_CLSID_STRING);
    let product_ids: Vec<String> = pr::SUPPORTED_PRODUCT_IDS
        .iter()
        .map(|p| format!("{p:04X}"))
        .collect();
    assert_eq!(strings(&legacy["productIds"]), product_ids);
    assert_eq!(
        strings(&legacy["operationOrder"]),
        logicontrol_setup::cli::plan_document(&plan).operation_order
    );
    assert_eq!(legacy["conflictPolicy"], "refuse-unless-explicit-replace");
    assert_eq!(legacy["uninstallPolicy"], "manifest-owned-only");

    // Roots, in order.
    let oem_roots: Vec<String> = plan::oem_targets()
        .map(|(hive, product)| legacy_path(&plan::oem_root(hive, product)))
        .collect();
    assert_eq!(strings(&legacy["oemRoots"]), oem_roots);
    let ff_roots: Vec<String> = plan
        .keys
        .iter()
        .filter(|k| k.key.leaf() == plan::OEM_FORCE_FEEDBACK)
        .map(|k| legacy_path(&k.key))
        .collect();
    assert_eq!(strings(&legacy["forceFeedbackRoots"]), ff_roots);
    let axis_roots: Vec<String> = plan
        .keys
        .iter()
        .filter(|k| k.section == Section::Axes && k.key.leaf() == plan::AXES)
        .map(|k| legacy_path(&k.key))
        .collect();
    assert_eq!(strings(&legacy["axisRoots"]), axis_roots);
    let class_roots: Vec<String> = [View::Bits64, View::Bits32]
        .into_iter()
        .map(|v| legacy_path(&plan::com_class_key(v)))
        .collect();
    assert_eq!(strings(&legacy["classRoots"]), class_roots);

    // COM values.
    let com = &values["com_class"];
    assert_eq!(strings(&com["roots"]), class_roots);
    for view in [View::Bits64, View::Bits32] {
        let class = plan::com_class_key(view);
        assert_eq!(
            plan.value_at(&class, ""),
            Some(&RegValue::string(com["default_value"].as_str().unwrap()))
        );
        let server = class.child(plan::IN_PROC_SERVER_32);
        let expected_dll = com["in_proc_server32"]["default_value_by_root"][legacy_path(&class)]
            .as_str()
            .unwrap();
        assert_eq!(
            plan.value_at(&server, ""),
            Some(&RegValue::string(expected_dll))
        );
        assert_eq!(com["in_proc_server32"]["threading_model"]["type"], "REG_SZ");
        assert_eq!(
            plan.value_at(&server, plan::THREADING_MODEL),
            Some(&RegValue::string(
                com["in_proc_server32"]["threading_model"]["value"]
                    .as_str()
                    .unwrap()
            ))
        );
    }

    // OEM force feedback, effects and axes for every hive and product.
    let ff = &values["oem_force_feedback"];
    let axes = &values["axes"];
    let binary = |v: &Value| {
        assert_eq!(v["type"], "REG_BINARY");
        RegValue::binary(hex::decode(v["hex"].as_str().unwrap()).unwrap())
    };
    let effects = ff["effects"].as_array().unwrap();
    let mut checked = 0;
    for (hive, product) in plan::oem_targets() {
        let root = plan::force_feedback_key(hive, product);
        assert_eq!(
            plan.value_at(&root, "Attributes"),
            Some(&binary(&ff["attributes"]))
        );
        assert_eq!(ff["clsid"]["type"], "REG_SZ");
        assert_eq!(
            plan.value_at(&root, "CLSID"),
            Some(&RegValue::string(ff["clsid"]["value"].as_str().unwrap()))
        );
        // Effect keys, in order, nothing extra.
        let planned_effects: Vec<&plan::PlannedKey> = plan
            .keys
            .iter()
            .filter(|k| {
                k.key.parent().map(|p| p.identity()) == Some(root.child("Effects").identity())
            })
            .collect();
        assert_eq!(planned_effects.len(), effects.len());
        for (planned, expected) in planned_effects.iter().zip(effects) {
            assert_eq!(planned.key.leaf(), expected["guid"].as_str().unwrap());
            assert_eq!(
                planned.values[0].value,
                RegValue::string(expected["name"].as_str().unwrap())
            );
            assert_eq!(planned.values[0].name, "");
            assert_eq!(planned.values[1].name, "Attributes");
            assert_eq!(
                planned.values[1].value,
                RegValue::binary(
                    hex::decode(expected["attributes_hex"].as_str().unwrap()).unwrap()
                )
            );
            checked += 1;
        }
        let axis = plan::oem_root(hive, product).child("Axes").child("0");
        assert_eq!(
            plan.value_at(&axis, "Attributes"),
            Some(&binary(&axes["attributes"]))
        );
        assert_eq!(
            plan.value_at(&axis, "FFAttributes"),
            Some(&binary(&axes["ff_attributes"]))
        );
    }
    assert_eq!(checked, 8 * 12);
    // Every planned value was covered by the comparisons above: 6 COM values,
    // 8 × (2 + 12 × 2) OEM values, 8 × 2 axis values.
    assert_eq!(plan.values().count(), 6 + 8 * 26 + 8 * 2);
}
