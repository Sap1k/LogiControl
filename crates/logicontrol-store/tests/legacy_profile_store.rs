// SPDX-License-Identifier: GPL-3.0-or-later

//! Ports of `tests/LogiControl.Broker.Tests/BrokerProfileStoreTests.cs`.
//!
//! Four of the ten legacy tests exercise other components through the store
//! and are ported here only for their store-facing part:
//! - `wheel_removal_rejects_providers_malformed_requests_and_connected_wheels`:
//!   the pipe-role and connected-wheel checks belong to the service; the store
//!   part (malformed/unknown IDs) is here.
//! - `profile_settings_apply_before_first_effect_starts_and_default_returns_on_release`
//!   tests the session coordinator; its store part (resolving per-executable
//!   and default runtime settings) is here.
//!
//! `InputMonitorPublishesNormalizedFakeReportsAndStopsCleanly` does not touch
//! the store at all and is not ported here (it belongs to the service crate).

mod common;

use common::*;
use logicontrol_protocol::control::{SetWheelDefaultRequest, WheelTuningSettings};
use logicontrol_protocol::ipc::{ErrorKind, ResultCode};
use logicontrol_protocol::model::{RuntimeSettings, WheelIdentityStatus, WheelModel};
use std::fs::OpenOptions;
use std::os::windows::fs::OpenOptionsExt;

fn with_range(degrees: i32) -> WheelTuningSettings {
    WheelTuningSettings {
        range_degrees: degrees,
        ..WheelTuningSettings::DEFAULT
    }
}

fn set_default(
    store: &logicontrol_store::ProfileStore,
    wheel: logicontrol_common::ConfigurationId,
    settings: WheelTuningSettings,
) {
    store
        .set_wheel_default(&SetWheelDefaultRequest {
            wheel_configuration_id: wheel,
            settings,
        })
        .unwrap();
}

#[test]
fn removing_wheel_persists_and_forgets_only_its_profiles_defaults_and_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let store = h.open(dir.path());
    let wheel = store
        .resolve_wheel(
            WheelModel::G27,
            0x1234,
            "G27",
            &["container:old-wheel".into()],
        )
        .unwrap()
        .configuration_id;
    let kept = wheel_id(99);
    set_default(&store, wheel, with_range(540));
    let executable = exe(dir.path(), "Game.exe");
    store
        .upsert_profile(&request(
            wheel,
            "Game",
            &executable,
            WheelTuningSettings::DEFAULT,
        ))
        .unwrap();
    store
        .ensure_wheel(kept, WheelModel::DrivingForceGT, "DFGT")
        .unwrap();
    set_default(&store, kept, WheelTuningSettings::DEFAULT);
    store
        .record_application(&executable, "Game", "Publisher")
        .unwrap();

    store.remove_wheel_configuration(wheel).unwrap();
    let restarted = h.open(dir.path());
    let wheels = restarted.wheel_configurations();
    assert_eq!(wheels.len(), 1);
    assert_eq!(wheels[0].configuration_id, kept);
    assert!(
        restarted
            .resolve_for_executable(wheel, &executable)
            .is_none()
    );
    assert_eq!(restarted.recent_applications().len(), 1);
    let reconnected = restarted
        .resolve_wheel(
            WheelModel::G27,
            0x1234,
            "G27",
            &["container:old-wheel".into()],
        )
        .unwrap();
    assert!(reconnected.created);
    assert_ne!(reconnected.configuration_id, wheel);
    let fresh = restarted.profiles(reconnected.configuration_id).unwrap();
    assert!(fresh.profiles.is_empty());
    assert_eq!(fresh.default_settings, WheelTuningSettings::DEFAULT);
}

#[test]
fn failed_wheel_removal_keeps_memory_and_disk_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let store = h.open(dir.path());
    let wheel = wheel_id(1);
    store.ensure_wheel(wheel, WheelModel::G27, "G27").unwrap();
    set_default(&store, wheel, WheelTuningSettings::DEFAULT);
    let path = store_file(dir.path());
    let before = std::fs::read(&path).unwrap();
    let locked = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .share_mode(0)
        .open(logicontrol_test_tmp(&path))
        .unwrap();

    let error = store.remove_wheel_configuration(wheel).unwrap_err();
    assert_eq!(error.code, ResultCode::StorageError);
    assert_eq!(error.kind, ErrorKind::StoreWriteFailed);
    assert_eq!(store.wheel_configurations().len(), 1);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    drop(locked);
    let reopened = h.open(dir.path());
    assert_eq!(reopened.wheel_configurations()[0].configuration_id, wheel);
}

fn logicontrol_test_tmp(path: &std::path::Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".tmp");
    name.into()
}

#[test]
fn wheel_removal_rejects_providers_malformed_requests_and_connected_wheels() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let store = h.open(dir.path());
    let wheel = wheel_id(1);
    store.ensure_wheel(wheel, WheelModel::G27, "G27").unwrap();
    // A nil ID is malformed; an unknown ID is not found; neither changes anything.
    let nil = logicontrol_common::ConfigurationId(uuid::Uuid::nil());
    assert_eq!(
        store.remove_wheel_configuration(nil).unwrap_err().kind,
        ErrorKind::WheelNotFound
    );
    assert_eq!(
        store
            .ensure_wheel(nil, WheelModel::G27, "G27")
            .unwrap_err()
            .code,
        ResultCode::InvalidArgument
    );
    assert_eq!(
        store
            .remove_wheel_configuration(wheel_id(2))
            .unwrap_err()
            .code,
        ResultCode::NotFound
    );
    assert_eq!(store.wheel_configurations().len(), 1);
    store.remove_wheel_configuration(wheel).unwrap();
    assert!(store.wheel_configurations().is_empty());
}

#[test]
fn profiles_are_atomic_fixed_snapshots_and_match_normalized_executable_path() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let store = h.open(dir.path());
    let wheel = wheel_id(1);
    store
        .ensure_wheel(wheel, WheelModel::DrivingForceGT, "Driving Force GT")
        .unwrap();
    let first = WheelTuningSettings {
        range_degrees: 540,
        master_percent: 75,
        ..WheelTuningSettings::DEFAULT
    };
    let mut upsert = request(wheel, "Truck profile", &exe(dir.path(), "Game.EXE"), first);
    upsert.product_name = "Truck Game".into();
    upsert.publisher = "Publisher".into();
    let saved = store.upsert_profile(&upsert).unwrap();
    set_default(
        &store,
        wheel,
        WheelTuningSettings {
            master_percent: 40,
            ..WheelTuningSettings::DEFAULT
        },
    );

    let reloaded = h.open(dir.path());
    let (resolved, runtime) = reloaded
        .resolve_for_executable(wheel, &exe(dir.path(), "game.exe"))
        .expect("resolved case-insensitively");
    assert_eq!(resolved.id, saved.id);
    assert_eq!(resolved.settings, first);
    assert_eq!(runtime, first.to_runtime_settings().unwrap());
    assert!(store_file(dir.path()).exists());
    assert!(dir.path().join("profiles.v1.json.bak").exists());
}

#[test]
fn corrupt_primary_recovers_last_known_good_backup() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let wheel = wheel_id(1);
    let store = h.open(dir.path());
    store.ensure_wheel(wheel, WheelModel::G27, "G27").unwrap();
    set_default(&store, wheel, with_range(720));
    set_default(&store, wheel, with_range(540));
    std::fs::write(store_file(dir.path()), "not json").unwrap();

    let recovered = h.open(dir.path());
    assert_eq!(
        recovered
            .profiles(wheel)
            .unwrap()
            .default_settings
            .range_degrees,
        720
    );
}

#[test]
fn wheel_configuration_aliases_are_hashed_and_survive_store_restart() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let private_location = "PCIROOT(0)#USBROOT(0)#USB(2)";
    let aliases = vec![format!("location:{private_location}")];
    let first = h
        .open(dir.path())
        .resolve_wheel(
            WheelModel::DrivingForceGT,
            0x1326,
            "Driving Force GT",
            &aliases,
        )
        .unwrap();
    let second = h
        .open(dir.path())
        .resolve_wheel(
            WheelModel::DrivingForceGT,
            0x1326,
            "Driving Force GT",
            &aliases,
        )
        .unwrap();
    assert_eq!(first.configuration_id, second.configuration_id);
    assert_eq!(second.identity_status, WheelIdentityStatus::Confirmed);
    assert!(!second.created);
    let text = std::fs::read_to_string(store_file(dir.path())).unwrap();
    assert!(!text.to_ascii_uppercase().contains(private_location));
}

#[test]
fn alias_matching_multiple_saved_wheels_is_read_only_and_reported_as_a_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let store = h.open(dir.path());
    store
        .resolve_wheel(
            WheelModel::G27,
            0x1234,
            "First G27",
            &["parent:first".into()],
        )
        .unwrap();
    store
        .resolve_wheel(
            WheelModel::G27,
            0x1234,
            "Second G27",
            &["parent:second".into()],
        )
        .unwrap();
    let path = store_file(dir.path());
    let mut root: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let shared = root["wheels"][0]["aliasHashes"][0].clone();
    root["wheels"][1]["aliasHashes"]
        .as_array_mut()
        .unwrap()
        .push(shared);
    std::fs::write(&path, serde_json::to_string_pretty(&root).unwrap()).unwrap();
    let conflicted = h.open(dir.path());
    let before = std::fs::read(&path).unwrap();

    let resolution = conflicted
        .resolve_wheel(
            WheelModel::G27,
            0x1234,
            "Detected G27",
            &["parent:first".into()],
        )
        .unwrap();
    assert_eq!(resolution.identity_status, WheelIdentityStatus::Conflicting);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let wheels = conflicted.wheel_configurations();
    assert_eq!(wheels.len(), 2);
    assert!(wheels.iter().all(|w| w.has_identity_conflict));
    // The lowest ID (in .NET Guid order) is returned.
    let lowest = wheels.iter().map(|w| w.configuration_id).min().unwrap();
    assert_eq!(resolution.configuration_id, lowest);
    // Refusing SetWheelDefault on a conflicting wheel is the service's job
    // (it checks `has_identity_conflict`); the legacy test asserted it there.
}

#[test]
fn unsupported_profile_schema_is_rejected_without_overwriting_it() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let path = store_file(dir.path());
    let content = r#"{"schemaVersion":99,"wheels":[],"recentApplications":[]}"#;
    std::fs::write(&path, content).unwrap();

    // Deliberate change: legacy threw InvalidDataException and the broker did
    // not start. Now the file is preserved under a quarantine name and the
    // store starts empty with a StoreSchemaUnsupported warning.
    let store = h.open(dir.path());
    let warning = store.store_warning_detail().expect("warning");
    assert_eq!(warning.kind, ErrorKind::StoreSchemaUnsupported);
    assert_eq!(warning.preserved.len(), 1);
    assert_eq!(
        std::fs::read_to_string(&warning.preserved[0]).unwrap(),
        content
    );
    assert!(store.store_warning().unwrap().contains("99"));
    store
        .ensure_wheel(wheel_id(1), WheelModel::G27, "G27")
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(&warning.preserved[0]).unwrap(),
        content
    );
}

#[test]
fn profile_settings_apply_before_first_effect_starts_and_default_returns_on_release() {
    // Store part of the legacy test: the resolver hands the profile's runtime
    // settings for its executable and the wheel default for anything else.
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let store = h.open(dir.path());
    let wheel = wheel_id(1);
    store.ensure_wheel(wheel, WheelModel::G27, "G27").unwrap();
    let profile = WheelTuningSettings {
        range_degrees: 540,
        master_percent: 50,
        ..WheelTuningSettings::DEFAULT
    };
    store
        .upsert_profile(&request(wheel, "Truck", r"C:\Games\Truck.exe", profile))
        .unwrap();
    let (_, settings) = store
        .resolve_for_executable(wheel, r"C:\Games\Truck.exe")
        .unwrap();
    assert_eq!(
        settings,
        RuntimeSettings {
            range_degrees: 540,
            master_gain: 5_000,
            ..RuntimeSettings::DEFAULT
        }
    );
    assert!(
        store
            .resolve_for_executable(wheel, r"C:\Games\Other.exe")
            .is_none()
    );
    assert_eq!(
        store.default_runtime_settings(wheel),
        Some(RuntimeSettings::DEFAULT)
    );
}
