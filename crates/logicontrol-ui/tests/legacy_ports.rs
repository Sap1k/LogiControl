// SPDX-License-Identifier: GPL-3.0-or-later

//! Ports of `tests/LogiControl.UI.Tests/UiPresentationTests.cs`.
//!
//! - `SidebarSelectionMatchesTheVisiblePage` -> `present::tests::page_presentation_round_trips`
//!   (unit test next to the mapping) and `sidebar_selection_matches_the_visible_page` below.
//! - `ApplicationSearchMatchesFriendlyMetadataAndExecutableName` -> below.
//! - `SupportBundleRedactsPathsAndStableIdentifiersByDefault` -> below.

use std::io::{Cursor, Read};

use logicontrol_common::{ConfigurationId, DeviceId, Severity};
use logicontrol_protocol::LifecycleReason;
use logicontrol_protocol::control::*;
use logicontrol_protocol::model::{DeviceLifecycleState, WheelIdentityStatus, WheelModel};
use logicontrol_ui::bundle::build_support_bundle;
use logicontrol_ui::present::{matches_search, page, present};
use logicontrol_ui::state::{AppState, Page};
use time::macros::datetime;
use uuid::Uuid;

#[test]
fn sidebar_selection_matches_the_visible_page() {
    let pages = [
        Page::Overview,
        Page::Wheel,
        Page::Profiles,
        Page::InputTest,
        Page::Diagnostics,
        Page::Settings,
    ];
    for current in pages {
        let state = AppState {
            page: current,
            ..AppState::default()
        };
        let shown = present(&state).app.page;
        for candidate in pages {
            assert_eq!(page(candidate) == shown, candidate == current);
        }
    }
}

#[test]
fn application_search_matches_friendly_metadata_and_executable_name() {
    let app = RecentApplicationInfo {
        executable_path: r"C:\Games\TruckSim.exe".into(),
        product_name: "European Truck Simulator".into(),
        publisher: "SCS Software".into(),
        last_seen_at: datetime!(2026-11-28 12:00 UTC),
    };
    assert!(matches_search(&app, "truck"));
    assert!(matches_search(&app, "SCS"));
    assert!(matches_search(&app, "TruckSim.exe"));
    assert!(!matches_search(&app, "rally"));
}

#[test]
fn support_bundle_redacts_paths_and_stable_identifiers_by_default() {
    let private_path = r"C:\Users\PrivateName\Games\Truck.exe";
    let configuration_id =
        ConfigurationId(Uuid::from_u128(0x1234_5678_9abc_4def_8123_4567_89ab_cdef));
    let wheel = WheelControlInfo {
        configuration_id,
        device_id: DeviceId(1),
        model: WheelModel::DrivingForceGT,
        display_name: "DFGT".into(),
        vendor_id: 0x046D,
        presented_product_id: 0xC29A,
        version_number: 0x1326,
        device_path: r"\\?\hid#private-device".into(),
        lifecycle_state: DeviceLifecycleState::Attached,
        lifecycle_reason: LifecycleReason::OutputReady,
        is_selected: true,
        is_ready: true,
        minimum_range_degrees: 40,
        maximum_range_degrees: 900,
        discrete_ranges: Vec::new(),
        driver_service: Some("HidUsb".into()),
        driver_provider: Some("Microsoft".into()),
        driver_inf_path: Some(r"C:\Windows\INF\input.inf".into()),
        input_report_len: 9,
        output_report_len: 8,
        feature_report_len: 132,
        identity_status: WheelIdentityStatus::Confirmed,
    };
    let overview = Overview {
        revision: 1,
        device_ready: true,
        emergency_stop_latched: false,
        has_active_effects: false,
        provider_session_count: 0,
        downloaded_effect_count: 0,
        is_automatic_selection: true,
        selected_device_id: DeviceId(1),
        active_configuration_id: Some(configuration_id),
        lifecycle_state: DeviceLifecycleState::Attached,
        lifecycle_reason: LifecycleReason::OutputReady,
        active_executable_path: Some(private_path.into()),
        active_application_name: Some("Truck".into()),
        active_profile_name: Some("Default".into()),
        active_settings: WheelTuningSettings::DEFAULT,
        wheels: vec![wheel],
        telemetry: TelemetrySummary::default(),
        store_warning: None,
    };
    let event = DiagnosticEntry {
        timestamp: datetime!(2026-11-28 12:00 UTC),
        severity: Severity::Error,
        area: "test".into(),
        message: format!("Failed at {private_path} for {configuration_id}"),
    };
    let snapshot = DiagnosticSnapshot {
        broker_version: "1.0".into(),
        operating_system: "Windows".into(),
        memory_integrity_enabled: Some(true),
        overview,
        telemetry: BrokerTelemetryStatus::default(),
        recent_events: vec![event.clone()],
    };
    let bundle = build_support_bundle(
        &snapshot,
        &[event],
        false,
        "PrivateName",
        datetime!(2026-11-28 12:00 UTC),
    )
    .unwrap();
    let mut archive = zip::ZipArchive::new(Cursor::new(bundle.bytes)).unwrap();
    assert_eq!(archive.len(), 4);
    let mut json = String::new();
    archive
        .by_name("diagnostics.json")
        .unwrap()
        .read_to_string(&mut json)
        .unwrap();
    let escaped = private_path.replace('\\', "\\\\");
    assert!(
        !json.to_lowercase().contains(&escaped.to_lowercase()),
        "{json}"
    );
    assert!(!json.contains(&configuration_id.to_string()));
    assert!(!json.contains("private-device"));
    assert!(json.to_lowercase().contains("redacted"));
    let mut manifest = String::new();
    archive
        .by_name("manifest.json")
        .unwrap()
        .read_to_string(&mut manifest)
        .unwrap();
    assert!(manifest.contains("\"privateDetailsIncluded\": false"));
}

#[test]
fn support_bundle_keeps_private_details_when_asked() {
    let snapshot = DiagnosticSnapshot {
        broker_version: "1.0".into(),
        operating_system: "Windows".into(),
        memory_integrity_enabled: None,
        overview: Overview {
            revision: 1,
            device_ready: false,
            emergency_stop_latched: false,
            has_active_effects: false,
            provider_session_count: 0,
            downloaded_effect_count: 0,
            is_automatic_selection: true,
            selected_device_id: DeviceId(0),
            active_configuration_id: None,
            lifecycle_state: DeviceLifecycleState::Absent,
            lifecycle_reason: LifecycleReason::NoSupportedWheel,
            active_executable_path: Some(r"C:\Users\Me\g.exe".into()),
            active_application_name: None,
            active_profile_name: None,
            active_settings: WheelTuningSettings::DEFAULT,
            wheels: Vec::new(),
            telemetry: TelemetrySummary::default(),
            store_warning: None,
        },
        telemetry: BrokerTelemetryStatus::default(),
        recent_events: Vec::new(),
    };
    let bundle =
        build_support_bundle(&snapshot, &[], true, "Me", datetime!(2026-11-28 12:00 UTC)).unwrap();
    let mut archive = zip::ZipArchive::new(Cursor::new(bundle.bytes)).unwrap();
    let mut json = String::new();
    archive
        .by_name("diagnostics.json")
        .unwrap()
        .read_to_string(&mut json)
        .unwrap();
    assert!(json.contains(r"C:\\Users\\Me\\g.exe"));
}
