// SPDX-License-Identifier: GPL-3.0-or-later

//! The v1 control JSON samples in `fixtures/legacy/control_json` prove that
//! UUIDs and timestamps written by .NET parse with the v2 serde attributes.
//! Shapes differ between v1 and v2, so only compatible records are parsed whole.

#![cfg(feature = "control")]

mod common;

use common::fixture_path;
use logicontrol_common::ConfigurationId;
use logicontrol_protocol::control::{
    DeleteProfileRequest, GameProfileInfo, ProfileExportDocument, RecentApplicationInfo,
    WheelTuningSettings,
};
use logicontrol_protocol::model::WheelModel;
use serde::Deserialize;
use time::OffsetDateTime;
use time::macros::datetime;
use uuid::Uuid;

fn read(name: &str) -> String {
    std::fs::read_to_string(fixture_path(&format!("control_json/{name}"))).expect(name)
}

#[derive(Deserialize)]
struct Timestamp(#[serde(with = "time::serde::rfc3339")] OffsetDateTime);

#[test]
fn dotnet_guids_parse() {
    let guid: Uuid = serde_json::from_str(&read("Guid.json")).unwrap();
    assert_eq!(
        guid,
        Uuid::parse_str("3c6a7f2e-9b1d-4e58-a1c4-5d2e8f0b7a13").unwrap()
    );
    let empty: ConfigurationId = serde_json::from_str(&read("Guid.Empty.json")).unwrap();
    assert_eq!(empty, ConfigurationId(Uuid::nil()));
}

#[test]
fn dotnet_timestamps_parse() {
    // Seven fractional digits and an explicit "+00:00".
    let Timestamp(utc) = serde_json::from_str(&read("DateTimeOffset.json")).unwrap();
    assert_eq!(utc, datetime!(2026-03-01 12:00:00.1234567 UTC));
    // No fraction and a non-zero offset.
    let Timestamp(offset) = serde_json::from_str(&read("DateTimeOffset.Offset.json")).unwrap();
    assert_eq!(offset, datetime!(2026-03-02 08:30:15 +02:00));
}

#[test]
fn shape_compatible_records_parse() {
    let profile: GameProfileInfo = serde_json::from_str(&read("GameProfileInfo.json")).unwrap();
    assert_eq!(profile.last_used_at, None);
    assert_eq!(profile.settings.range_degrees, 540);
    assert_eq!(profile.updated_at, datetime!(2026-03-02 08:30:15 +02:00));
    let used: GameProfileInfo = serde_json::from_str(&read("GameProfileInfo.Used.json")).unwrap();
    assert_eq!(used.last_used_at, Some(datetime!(2026-03-05 19:45:00 UTC)));

    // v1 also wrote a computed `executableName`; v2 readers ignore unknown fields.
    let recent: RecentApplicationInfo =
        serde_json::from_str(&read("RecentApplicationInfo.json")).unwrap();
    assert_eq!(
        recent.last_seen_at,
        datetime!(2026-03-01 12:00:00.1234567 UTC)
    );

    let delete: DeleteProfileRequest =
        serde_json::from_str(&read("DeleteProfileRequest.json")).unwrap();
    assert_eq!(
        delete.profile_id,
        Uuid::parse_str("11111111-2222-4333-8444-555555555501").unwrap()
    );

    let tuning: WheelTuningSettings =
        serde_json::from_str(&read("WheelTuningSettings.json")).unwrap();
    assert_eq!(tuning.master_percent, 85);
    let default: WheelTuningSettings =
        serde_json::from_str(&read("WheelTuningSettings.Default.json")).unwrap();
    assert_eq!(default, WheelTuningSettings::DEFAULT);
}

#[test]
fn legacy_export_document_parses() {
    // The legacy UI wrote `ProfileExportPackage(SchemaVersion, Model, Profiles)`
    // with `JsonSerializerDefaults.Web` and `WriteIndented = true`
    // (`src/LogiControl.UI/MainViewModel.cs`); the settings object is the
    // legacy serialiser's own output from the fixture.
    let settings = read("WheelTuningSettings.json");
    let document = format!(
        "{{\r\n  \"schemaVersion\": 1,\r\n  \"model\": 2,\r\n  \"profiles\": [\r\n    {{\r\n      \"name\": \"Rally Example\",\r\n      \"executablePath\": \"\",\r\n      \"executableName\": \"rally.exe\",\r\n      \"productName\": \"Rally Example\",\r\n      \"publisher\": \"Example Studio\",\r\n      \"settings\": {settings}\r\n    }}\r\n  ]\r\n}}"
    );
    let parsed: ProfileExportDocument = serde_json::from_str(&document).unwrap();
    assert_eq!(parsed.schema_version, ProfileExportDocument::SCHEMA_VERSION);
    assert_eq!(parsed.model, WheelModel::DrivingForceGT);
    assert_eq!(parsed.profiles.len(), 1);
    assert_eq!(parsed.profiles[0].executable_name, "rally.exe");
    assert_eq!(parsed.profiles[0].executable_path, "");
    assert_eq!(parsed.profiles[0].settings.soft_stop_percent, 45);
}
