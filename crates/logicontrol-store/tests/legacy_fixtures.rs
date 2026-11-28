// SPDX-License-Identifier: GPL-3.0-or-later

//! The legacy fixtures are the oracle: alias hashes and the sample store.

mod common;

use common::*;
use logicontrol_common::ConfigurationId;
use logicontrol_protocol::control::{SetWheelDefaultRequest, WheelTuningSettings};
use logicontrol_protocol::model::WheelModel;
use logicontrol_store::{alias_hashes, hash_alias};
use serde_json::Value;
use time::{OffsetDateTime, UtcOffset};

fn load_json(name: &str) -> Value {
    serde_json::from_slice(&std::fs::read(fixture(name)).unwrap()).unwrap()
}

#[test]
fn alias_hash_pairs_match_legacy() {
    let fixture = load_json("alias_hashes.json");
    let pairs = fixture["pairs"].as_array().unwrap();
    assert!(!pairs.is_empty());
    for pair in pairs {
        let alias = pair["alias"].as_str().unwrap();
        assert_eq!(
            logicontrol_store::to_upper_invariant(alias.trim()),
            pair["hashed_text"].as_str().unwrap(),
            "hashed text of {alias:?}"
        );
        assert_eq!(
            hash_alias(alias),
            pair["hash"].as_str().unwrap(),
            "hash of {alias:?}"
        );
    }
    println!("alias pairs checked: {}", pairs.len());
}

#[test]
fn alias_resolution_cross_check_matches_legacy() {
    let fixture = load_json("alias_hashes.json");
    for case in fixture["resolve_wheel_configuration"].as_array().unwrap() {
        let aliases: Vec<String> = case["input_aliases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap().to_owned())
            .collect();
        let expected: Vec<String> = case["stored_alias_hashes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(alias_hashes(&aliases), expected);
        // And through the real store file.
        let dir = tempfile::tempdir().unwrap();
        let store = Harness::new().open(dir.path());
        store
            .resolve_wheel(WheelModel::DrivingForceGT, 0x1326, "DFGT", &aliases)
            .unwrap();
        let written: Value =
            serde_json::from_slice(&std::fs::read(store_file(dir.path())).unwrap()).unwrap();
        assert_eq!(
            written["wheels"][0]["aliasHashes"],
            serde_json::json!(expected)
        );
    }
}

/// RFC 3339 UTC with up to 7 fractional digits, trailing zeros trimmed.
fn utc_text(value: OffsetDateTime) -> String {
    let utc = value.to_offset(UtcOffset::UTC);
    let mut text = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        utc.year(),
        u8::from(utc.month()),
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second()
    );
    let ticks = utc.nanosecond() / 100;
    if ticks != 0 {
        text.push('.');
        text.push_str(format!("{ticks:07}").trim_end_matches('0'));
    }
    text.push('Z');
    text
}

fn settings_value(settings: &WheelTuningSettings) -> Value {
    serde_json::json!({
        "range_degrees": settings.range_degrees,
        "master_percent": settings.master_percent,
        "periodic_percent": settings.periodic_percent,
        "spring_percent": settings.spring_percent,
        "damper_percent": settings.damper_percent,
        "friction_percent": settings.friction_percent,
        "idle_autocenter_percent": settings.idle_autocenter_percent,
        "soft_stop_enabled": settings.soft_stop_enabled,
        "soft_stop_percent": settings.soft_stop_percent,
    })
}

fn runtime_value(settings: &WheelTuningSettings) -> Value {
    let r = settings.to_runtime_settings().unwrap();
    serde_json::json!({
        "range_degrees": r.range_degrees,
        "master_gain": r.master_gain,
        "periodic_gain": r.periodic_gain,
        "spring_gain": r.spring_gain,
        "damper_gain": r.damper_gain,
        "friction_gain": r.friction_gain,
        "boundary_force": r.boundary_force,
        "idle_autocenter": r.idle_autocenter,
    })
}

/// Compares the store's state with `profiles.v1.sample.expected.json`, field by field.
fn assert_matches_expected(store: &logicontrol_store::ProfileStore) {
    let expected = load_json("profiles.v1.sample.expected.json");
    let wheels = store.wheel_configurations();
    let expected_wheels = expected["wheels"].as_array().unwrap();
    assert_eq!(wheels.len(), expected_wheels.len());
    let raw: Value = serde_json::from_slice(&std::fs::read(store.storage_path()).unwrap()).unwrap();
    for (index, (wheel, want)) in wheels.iter().zip(expected_wheels).enumerate() {
        assert_eq!(
            wheel.configuration_id.0.to_string(),
            want["configuration_id"].as_str().unwrap()
        );
        assert_eq!(
            i64::from(wheel.model.as_u8()),
            want["model"]["value"].as_i64().unwrap()
        );
        assert_eq!(
            i64::from(wheel.version_number),
            want["version_number"].as_i64().unwrap()
        );
        assert_eq!(wheel.display_name, want["display_name"].as_str().unwrap());
        assert_eq!(
            wheel.has_identity_conflict,
            want["has_identity_conflict"].as_bool().unwrap()
        );
        // Source aliases hash to the stored hashes, in order.
        let aliases: Vec<String> = want["aliases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            serde_json::json!(alias_hashes(&aliases)),
            want["alias_hashes"]
        );
        assert_eq!(raw["wheels"][index]["aliasHashes"], want["alias_hashes"]);

        let set = store.profiles(wheel.configuration_id).unwrap();
        assert_eq!(
            settings_value(&set.default_settings),
            want["default_settings"]
        );
        assert_eq!(
            runtime_value(&set.default_settings),
            want["default_runtime_settings"]
        );
        assert_eq!(
            serde_json::to_value(
                store
                    .default_runtime_settings(wheel.configuration_id)
                    .map(
                        |r| logicontrol_protocol::control::RuntimeSettingsDto::from(r)
                            .range_degrees
                    )
            )
            .unwrap(),
            want["default_runtime_settings"]["range_degrees"]
        );
        let sorted: Vec<&str> = set.profiles.iter().map(|p| p.name.as_str()).collect();
        let want_sorted: Vec<&str> = want["profiles_sorted_by_name"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_str().unwrap())
            .collect();
        assert_eq!(sorted, want_sorted);
        for want_profile in want["profiles_in_file_order"].as_array().unwrap() {
            let id = want_profile["id"].as_str().unwrap();
            let profile = set
                .profiles
                .iter()
                .find(|p| p.id.to_string() == id)
                .expect("profile present");
            assert_eq!(profile.name, want_profile["name"].as_str().unwrap());
            assert_eq!(
                profile.executable_path,
                want_profile["executable_path"].as_str().unwrap()
            );
            assert_eq!(
                profile.product_name,
                want_profile["product_name"].as_str().unwrap()
            );
            assert_eq!(
                profile.publisher,
                want_profile["publisher"].as_str().unwrap()
            );
            assert_eq!(settings_value(&profile.settings), want_profile["settings"]);
            assert_eq!(
                runtime_value(&profile.settings),
                want_profile["runtime_settings"]
            );
            assert_eq!(
                utc_text(profile.created_at),
                want_profile["created_at"].as_str().unwrap()
            );
            assert_eq!(
                utc_text(profile.updated_at),
                want_profile["updated_at"].as_str().unwrap()
            );
            assert_eq!(
                serde_json::json!(profile.last_used_at.map(utc_text)),
                want_profile["last_used_at"]
            );
            let (resolved, runtime) = store
                .resolve_for_executable(wheel.configuration_id, &profile.executable_path)
                .unwrap();
            assert_eq!(resolved.id, profile.id);
            assert_eq!(
                serde_json::to_value(logicontrol_protocol::control::RuntimeSettingsDto::from(
                    runtime
                ))
                .unwrap()["springGain"],
                want_profile["runtime_settings"]["spring_gain"]
            );
        }
        // File order is preserved.
        let file_order: Vec<&str> = raw["wheels"][index]["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_str().unwrap())
            .collect();
        let want_order: Vec<&str> = want["profiles_in_file_order"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_str().unwrap())
            .collect();
        assert_eq!(file_order, want_order);
    }
    let recent = store.recent_applications();
    let want_recent = expected["recent_applications_newest_first"]
        .as_array()
        .unwrap();
    assert_eq!(recent.len(), want_recent.len());
    for (app, want) in recent.iter().zip(want_recent) {
        assert_eq!(
            app.executable_path,
            want["executable_path"].as_str().unwrap()
        );
        assert_eq!(
            logicontrol_store::file_name(&app.executable_path),
            want["executable_name"].as_str().unwrap()
        );
        assert_eq!(app.product_name, want["product_name"].as_str().unwrap());
        assert_eq!(app.publisher, want["publisher"].as_str().unwrap());
        assert_eq!(
            utc_text(app.last_seen_at),
            want["last_seen_at"].as_str().unwrap()
        );
    }
}

#[test]
fn sample_store_loads_saves_byte_identically_and_reloads() {
    let original = std::fs::read(fixture("profiles.v1.sample.json")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = store_file(dir.path());
    std::fs::write(&path, &original).unwrap();
    let h = Harness::new();
    let store = h.open(dir.path());
    assert!(store.store_warning().is_none());
    assert_matches_expected(&store);

    // Trigger a real save with an unchanged default, as the fixture generator did.
    let first: ConfigurationId = store.wheel_configurations()[0].configuration_id;
    let unchanged = store.profiles(first).unwrap().default_settings;
    store
        .set_wheel_default(&SetWheelDefaultRequest {
            wheel_configuration_id: first,
            settings: unchanged,
        })
        .unwrap();
    let written = std::fs::read(&path).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&written),
        String::from_utf8_lossy(&original),
        "saved bytes differ from the legacy fixture"
    );
    assert_eq!(written, original);
    // The previous file became the backup.
    assert_eq!(
        std::fs::read(dir.path().join("profiles.v1.json.bak")).unwrap(),
        original
    );

    let reloaded = h.open(dir.path());
    assert_matches_expected(&reloaded);
}
