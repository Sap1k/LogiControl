// SPDX-License-Identifier: GPL-3.0-or-later

//! Human-readable and JSON rendering of control records.
//!
//! JSON output is the broker's own record (camelCase, as on the wire),
//! pretty-printed. Text output is plain sentences and aligned tables.

use logicontrol_common::Severity;
use logicontrol_protocol::control::{
    BrokerInfo, BrokerTelemetryStatus, DiagnosticEntry, DiagnosticEventPage, Overview,
    RuntimeSettingsDto, WheelControlInfo, WheelProfileSet, WheelTuningSettings,
};
use logicontrol_protocol::{DeviceLifecycleState, RuntimeSettings, WheelIdentityStatus};
use serde::Serialize;
use std::fmt::Write as _;
use time::OffsetDateTime;

/// Pretty JSON for any record (with a trailing newline).
pub fn json<T: Serialize + ?Sized>(value: &T) -> String {
    match serde_json::to_string_pretty(value) {
        Ok(text) => text + "\n",
        // Control records always serialise; keep the output well-formed anyway.
        Err(error) => format!("{{\"error\": {:?}}}\n", error.to_string()),
    }
}

/// RFC 3339 timestamp.
pub fn timestamp(value: OffsetDateTime) -> String {
    value
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| value.to_string())
}

pub fn severity_label(severity: Severity) -> &'static str {
    match severity {
        Severity::Trace => "trace",
        Severity::Info => "info",
        Severity::Warning => "warning",
        Severity::Error => "error",
    }
}

pub fn lifecycle_label(state: DeviceLifecycleState) -> &'static str {
    match state {
        DeviceLifecycleState::Absent => "absent",
        DeviceLifecycleState::Observed => "observed",
        DeviceLifecycleState::Identified => "identified",
        DeviceLifecycleState::Calibrating => "calibrating",
        DeviceLifecycleState::Switching => "switching mode",
        DeviceLifecycleState::AwaitingNativeMode => "waiting for native mode",
        DeviceLifecycleState::NativeModeReady => "native mode ready",
        DeviceLifecycleState::Attached => "attached",
        DeviceLifecycleState::Faulted => "faulted",
        DeviceLifecycleState::WaitingForPower => "waiting for power",
    }
}

fn identity_label(status: WheelIdentityStatus) -> &'static str {
    match status {
        WheelIdentityStatus::Confirmed => "confirmed",
        WheelIdentityStatus::Conflicting => "conflicting",
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

/// Left-aligned columns separated by two spaces; trailing spaces trimmed.
pub fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let columns = header.len();
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (index, cell) in row.iter().enumerate().take(columns) {
            widths[index] = widths[index].max(cell.chars().count());
        }
    }
    let mut out = String::new();
    let mut line = |cells: Vec<&str>| {
        let mut text = String::new();
        for (index, cell) in cells.iter().enumerate() {
            if index > 0 {
                text.push_str("  ");
            }
            let pad = widths[index].saturating_sub(cell.chars().count());
            text.push_str(cell);
            text.extend(std::iter::repeat_n(' ', pad));
        }
        out.push_str(text.trim_end());
        out.push('\n');
    };
    line(header.to_vec());
    for row in rows {
        line(row.iter().map(String::as_str).collect());
    }
    out
}

/// `label: value` lines with aligned values.
fn fields(pairs: &[(&str, String)]) -> String {
    let width = pairs.iter().map(|(l, _)| l.len()).max().unwrap_or(0) + 1;
    let mut out = String::new();
    for (label, value) in pairs {
        let _ = writeln!(out, "  {:<width$} {value}", format!("{label}:"));
    }
    out
}

/// Tuning in the user's terms (percent).
pub fn tuning_summary(settings: &WheelTuningSettings) -> String {
    let soft_stop = if settings.soft_stop_enabled {
        format!("{}%", settings.soft_stop_percent)
    } else {
        "off".to_owned()
    };
    format!(
        "{} degrees, master {}%, periodic {}%, spring {}%, damper {}%, friction {}%, \
         idle autocenter {}%, soft stop {soft_stop}",
        settings.range_degrees,
        settings.master_percent,
        settings.periodic_percent,
        settings.spring_percent,
        settings.damper_percent,
        settings.friction_percent,
        settings.idle_autocenter_percent,
    )
}

fn selected_wheel(overview: &Overview) -> Option<&WheelControlInfo> {
    overview
        .wheels
        .iter()
        .find(|wheel| wheel.is_selected)
        .or_else(|| {
            overview
                .wheels
                .iter()
                .find(|w| w.device_id == overview.selected_device_id && w.device_id.0 != 0)
        })
}

/// `status`.
pub fn overview_text(overview: &Overview) -> String {
    let selection = if overview.is_automatic_selection {
        "automatic selection"
    } else {
        "manual selection"
    };
    let wheel = match selected_wheel(overview) {
        Some(wheel) => format!(
            "{}, {}{} (device {}, {selection})",
            wheel.display_name,
            lifecycle_label(overview.lifecycle_state),
            if overview.device_ready {
                " and ready"
            } else {
                ", not ready"
            },
            wheel.device_id
        ),
        None if overview.wheels.is_empty() => format!("none connected ({selection})"),
        None => format!("none selected ({selection})"),
    };
    let reason = if overview.lifecycle_reason.is_empty() {
        None
    } else {
        Some(overview.lifecycle_reason.clone())
    };
    let effects = if overview.has_active_effects {
        "effects playing"
    } else {
        "no active effects"
    };
    let mut pairs = vec![("Wheel", wheel)];
    if let Some(reason) = reason {
        pairs.push(("State detail", reason));
    }
    pairs.extend([
        (
            "Emergency Stop",
            if overview.emergency_stop_latched {
                "LATCHED (force output is off until it is reset)".to_owned()
            } else {
                "not latched".to_owned()
            },
        ),
        (
            "Provider sessions",
            format!(
                "{} ({} effects downloaded, {effects})",
                overview.provider_session_count, overview.downloaded_effect_count
            ),
        ),
        (
            "Active application",
            overview
                .active_application_name
                .clone()
                .or_else(|| overview.active_executable_path.clone())
                .unwrap_or_else(|| "none".to_owned()),
        ),
        (
            "Active profile",
            overview
                .active_profile_name
                .clone()
                .unwrap_or_else(|| "wheel default".to_owned()),
        ),
        ("Settings", tuning_summary(&overview.active_settings)),
        (
            "Telemetry",
            format!(
                "{} ticks, {} missed deadlines, {} write failures",
                overview.telemetry.ticks,
                overview.telemetry.missed_deadlines,
                overview.telemetry.write_failures
            ),
        ),
    ]);
    if let Some(warning) = &overview.store_warning {
        pairs.push(("Profile store", format!("WARNING: {warning}")));
    }
    format!(
        "LogiControl broker overview (revision {}):\n{}",
        overview.revision,
        fields(&pairs)
    )
}

/// `devices`.
pub fn devices_text(overview: &Overview) -> String {
    if overview.wheels.is_empty() {
        return "No wheels are connected or saved.\n".to_owned();
    }
    let rows: Vec<Vec<String>> = overview
        .wheels
        .iter()
        .map(|wheel| {
            vec![
                if wheel.device_id.0 == 0 {
                    "-".to_owned()
                } else {
                    wheel.device_id.to_string()
                },
                wheel.display_name.clone(),
                if wheel.presented_product_id == 0 {
                    "-".to_owned()
                } else {
                    format!("{:04X}", wheel.presented_product_id)
                },
                if wheel.version_number == 0 {
                    "-".to_owned()
                } else {
                    format!("{:04X}", wheel.version_number)
                },
                lifecycle_label(wheel.lifecycle_state).to_owned(),
                yes_no(wheel.is_ready).to_owned(),
                yes_no(wheel.is_selected).to_owned(),
                identity_label(wheel.identity_status).to_owned(),
                wheel.configuration_id.to_string(),
            ]
        })
        .collect();
    let mut out = table(
        &[
            "DEVICE",
            "MODEL",
            "PID",
            "REV",
            "STATE",
            "READY",
            "SELECTED",
            "IDENTITY",
            "CONFIGURATION",
        ],
        &rows,
    );
    let _ = writeln!(
        out,
        "Selection: {}.",
        if overview.is_automatic_selection {
            "automatic"
        } else {
            "manual"
        }
    );
    out
}

/// `select` (the reply is the new overview).
pub fn selected_text(overview: &Overview) -> String {
    if overview.is_automatic_selection {
        return "Automatic wheel selection is on.\n".to_owned();
    }
    match selected_wheel(overview) {
        Some(wheel) => format!(
            "Selected wheel {} ({}).\n",
            wheel.device_id, wheel.display_name
        ),
        None => format!("Selected wheel {}.\n", overview.selected_device_id),
    }
}

/// `profiles`.
pub fn profiles_text(set: &WheelProfileSet) -> String {
    let mut out = format!(
        "Profiles for {} ({}):\n  Wheel default: {}\n",
        set.wheel_display_name,
        set.wheel_configuration_id,
        tuning_summary(&set.default_settings)
    );
    if set.profiles.is_empty() {
        out.push_str("No game profiles.\n");
        return out;
    }
    let rows: Vec<Vec<String>> = set
        .profiles
        .iter()
        .map(|profile| {
            vec![
                profile.name.clone(),
                profile.executable_path.clone(),
                format!("{}", profile.settings.range_degrees),
                format!("{}%", profile.settings.master_percent),
                profile
                    .last_used_at
                    .map_or_else(|| "never".to_owned(), timestamp),
            ]
        })
        .collect();
    out.push_str(&table(
        &["NAME", "EXECUTABLE", "RANGE", "MASTER", "LAST USED"],
        &rows,
    ));
    out
}

/// `settings`.
pub fn settings_text(settings: &RuntimeSettings) -> String {
    fields(&[
        ("Range", format!("{} degrees", settings.range_degrees)),
        ("Master gain", settings.master_gain.to_string()),
        ("Periodic gain", settings.periodic_gain.to_string()),
        ("Spring gain", settings.spring_gain.to_string()),
        ("Damper gain", settings.damper_gain.to_string()),
        ("Friction gain", settings.friction_gain.to_string()),
        ("Boundary force", settings.boundary_force.to_string()),
        ("Idle autocenter", settings.idle_autocenter.to_string()),
    ])
}

pub fn settings_json(settings: &RuntimeSettings) -> String {
    json(&RuntimeSettingsDto::from(*settings))
}

/// `telemetry`.
pub fn telemetry_text(t: &BrokerTelemetryStatus) -> String {
    format!(
        "Broker telemetry (totals since start):\n{}",
        fields(&[
            ("Ticks", t.ticks.to_string()),
            ("Missed deadlines", t.missed_deadlines.to_string()),
            ("Overruns", t.overruns.to_string()),
            ("Commands", t.commands.to_string()),
            ("Desired publications", t.desired_publications.to_string()),
            ("Barrier publications", t.barrier_publications.to_string()),
            ("Coalesced reports", t.coalesced_reports.to_string()),
            ("HID submissions", t.hid_submissions.to_string()),
            ("HID completions", t.hid_completions.to_string()),
            ("Write failures", t.write_failures.to_string()),
            ("Maximum queue depth", t.maximum_queue_depth.to_string()),
        ])
    )
}

fn entry_line(entry: &DiagnosticEntry) -> String {
    format!(
        "{}  {:<7}  {:<10}  {}",
        timestamp(entry.timestamp),
        severity_label(entry.severity),
        entry.area,
        entry.message
    )
}

/// `diagnostics`.
pub fn diagnostics_text(page: &DiagnosticEventPage) -> String {
    if page.entries.is_empty() {
        return format!(
            "No diagnostic events match ({} recorded).\n",
            page.total_count
        );
    }
    let mut out = format!(
        "{} of {} diagnostic events, newest first:\n",
        page.entries.len(),
        page.total_count
    );
    for entry in &page.entries {
        out.push_str(&entry_line(entry));
        out.push('\n');
    }
    out
}

/// `info`.
pub fn info_text(info: &BrokerInfo) -> String {
    let build = if info.build_id.is_empty() {
        "dev".to_owned()
    } else {
        info.build_id.clone()
    };
    format!(
        "LogiControl broker {} ({build}):\n{}",
        info.version,
        fields(&[
            (
                "Protocol",
                format!("{}.{}", info.protocol_major, info.protocol_minor)
            ),
            ("Process ID", info.pid.to_string()),
            ("Executable", info.executable_path.clone()),
            ("Profile store", info.profile_store_path.clone()),
            ("Log directory", info.log_directory.clone()),
            (
                "HID backend",
                if info.fake_hid {
                    "fake (synthetic Driving Force GT)".to_owned()
                } else {
                    "Windows HID".to_owned()
                }
            ),
            (
                "Soft stop",
                if info.soft_stop_enabled {
                    "enabled (experimental)".to_owned()
                } else {
                    "disabled".to_owned()
                }
            ),
        ])
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use logicontrol_common::{ConfigurationId, DeviceId};
    use logicontrol_protocol::WheelModel;
    use logicontrol_protocol::control::{GameProfileInfo, TelemetrySummary};

    pub fn wheel() -> WheelControlInfo {
        WheelControlInfo {
            configuration_id: ConfigurationId(uuid::Uuid::from_u128(
                0x4322029f_bbeb_48df_9757_9cb1d9bfd0ad,
            )),
            device_id: DeviceId(1),
            model: WheelModel::DrivingForceGT,
            display_name: "Driving Force GT".into(),
            vendor_id: 0x046D,
            presented_product_id: 0xC29A,
            version_number: 0x1326,
            device_path: "fake-hid".into(),
            lifecycle_state: DeviceLifecycleState::Attached,
            lifecycle_reason: String::new(),
            is_selected: true,
            is_ready: true,
            minimum_range_degrees: 40,
            maximum_range_degrees: 900,
            discrete_ranges: Vec::new(),
            driver_service: None,
            driver_provider: None,
            driver_inf_path: None,
            input_report_len: 9,
            output_report_len: 8,
            feature_report_len: 0,
            identity_status: WheelIdentityStatus::Confirmed,
        }
    }

    pub fn overview() -> Overview {
        Overview {
            revision: 7,
            device_ready: true,
            emergency_stop_latched: false,
            has_active_effects: false,
            provider_session_count: 0,
            downloaded_effect_count: 0,
            is_automatic_selection: true,
            selected_device_id: DeviceId(1),
            active_configuration_id: Some(wheel().configuration_id),
            lifecycle_state: DeviceLifecycleState::Attached,
            lifecycle_reason: String::new(),
            active_executable_path: None,
            active_application_name: None,
            active_profile_name: None,
            active_settings: WheelTuningSettings::DEFAULT,
            wheels: vec![wheel()],
            telemetry: TelemetrySummary {
                ticks: 100,
                missed_deadlines: 2,
                write_failures: 0,
            },
            store_warning: None,
        }
    }

    #[test]
    fn tables_align_columns() {
        let text = table(
            &["A", "LONG"],
            &[
                vec!["xyz".into(), "1".into()],
                vec!["q".into(), "22".into()],
            ],
        );
        assert_eq!(text, "A    LONG\nxyz  1\nq    22\n");
    }

    #[test]
    fn overview_text_reads_as_sentences() {
        let text = overview_text(&overview());
        assert!(text.starts_with("LogiControl broker overview (revision 7):\n"));
        assert!(text.contains(
            "Wheel:              Driving Force GT, attached and ready (device 1, automatic selection)"
        ));
        assert!(text.contains("Emergency Stop:     not latched"));
        assert!(text.contains("Provider sessions:  0 (0 effects downloaded, no active effects)"));
        assert!(text.contains("Active profile:     wheel default"));
        assert!(text.contains("900 degrees, master 100%"));
        assert!(text.contains("soft stop 30%"));
        assert!(text.contains("100 ticks, 2 missed deadlines, 0 write failures"));

        let mut latched = overview();
        latched.emergency_stop_latched = true;
        latched.wheels.clear();
        latched.device_ready = false;
        latched.store_warning = Some("quarantined".into());
        let text = overview_text(&latched);
        assert!(text.contains("LATCHED"));
        assert!(text.contains("none connected (automatic selection)"));
        assert!(text.contains("WARNING: quarantined"));
    }

    #[test]
    fn devices_text_is_a_table() {
        let text = devices_text(&overview());
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("DEVICE  MODEL"));
        assert!(lines[1].starts_with("1       Driving Force GT  C29A  1326  attached  yes    yes"));
        assert!(lines[1].ends_with("4322029f-bbeb-48df-9757-9cb1d9bfd0ad"));
        assert_eq!(lines[2], "Selection: automatic.");
        let mut empty = overview();
        empty.wheels.clear();
        assert_eq!(devices_text(&empty), "No wheels are connected or saved.\n");
    }

    #[test]
    fn select_text_names_the_mode_or_wheel() {
        assert_eq!(
            selected_text(&overview()),
            "Automatic wheel selection is on.\n"
        );
        let mut manual = overview();
        manual.is_automatic_selection = false;
        assert_eq!(
            selected_text(&manual),
            "Selected wheel 1 (Driving Force GT).\n"
        );
    }

    #[test]
    fn profiles_text_lists_profiles() {
        let mut set = WheelProfileSet {
            wheel_configuration_id: wheel().configuration_id,
            model: WheelModel::DrivingForceGT,
            wheel_display_name: "Driving Force GT".into(),
            default_settings: WheelTuningSettings::DEFAULT,
            profiles: Vec::new(),
        };
        let text = profiles_text(&set);
        assert!(text.contains("Profiles for Driving Force GT (4322029f-"));
        assert!(text.ends_with("No game profiles.\n"));
        set.profiles.push(GameProfileInfo {
            id: uuid::Uuid::nil(),
            wheel_configuration_id: set.wheel_configuration_id,
            name: "Racer".into(),
            executable_path: r"C:\Games\racer.exe".into(),
            product_name: String::new(),
            publisher: String::new(),
            settings: WheelTuningSettings {
                range_degrees: 540,
                ..WheelTuningSettings::DEFAULT
            },
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
            last_used_at: None,
        });
        let text = profiles_text(&set);
        assert!(text.contains("NAME   EXECUTABLE          RANGE  MASTER  LAST USED"));
        assert!(text.contains(r"Racer  C:\Games\racer.exe  540    100%    never"));
    }

    #[test]
    fn settings_render_as_text_and_camel_case_json() {
        let text = settings_text(&RuntimeSettings::DEFAULT);
        assert!(text.contains("Range:           900 degrees"));
        assert!(text.contains("Boundary force:  3000"));
        let value: serde_json::Value =
            serde_json::from_str(&settings_json(&RuntimeSettings::DEFAULT)).unwrap();
        assert_eq!(value["rangeDegrees"], 900);
        assert_eq!(value["idleAutocenter"], 0);
    }

    #[test]
    fn telemetry_and_info_text() {
        let text = telemetry_text(&BrokerTelemetryStatus {
            ticks: 5,
            write_failures: 1,
            ..Default::default()
        });
        assert!(
            text.lines()
                .any(|l| l.trim_start().starts_with("Ticks:") && l.ends_with(" 5"))
        );
        assert!(
            text.lines()
                .any(|l| l.trim_start().starts_with("Write failures:") && l.ends_with(" 1"))
        );
        let info = BrokerInfo {
            version: "0.3.0".into(),
            protocol_major: 2,
            protocol_minor: 0,
            pid: 42,
            executable_path: "x.exe".into(),
            profile_store_path: "p.json".into(),
            log_directory: "logs".into(),
            build_id: String::new(),
            fake_hid: true,
            soft_stop_enabled: false,
        };
        let text = info_text(&info);
        assert!(text.starts_with("LogiControl broker 0.3.0 (dev):"));
        let field = |label: &str| {
            text.lines()
                .find_map(|l| l.trim_start().strip_prefix(label).map(str::trim))
                .unwrap_or_else(|| panic!("{label} missing in {text}"))
                .to_owned()
        };
        assert_eq!(field("Process ID:"), "42");
        assert!(field("HID backend:").starts_with("fake"));
        assert_eq!(field("Soft stop:"), "disabled");
    }

    #[test]
    fn diagnostics_text_lists_entries() {
        let page = DiagnosticEventPage {
            offset: 0,
            total_count: 3,
            entries: vec![DiagnosticEntry {
                timestamp: OffsetDateTime::UNIX_EPOCH,
                severity: Severity::Warning,
                area: "lifecycle".into(),
                message: "hello".into(),
            }],
        };
        assert_eq!(
            diagnostics_text(&page),
            "1 of 3 diagnostic events, newest first:\n\
             1970-01-01T00:00:00Z  warning  lifecycle   hello\n"
        );
        let empty = DiagnosticEventPage {
            offset: 0,
            total_count: 3,
            entries: Vec::new(),
        };
        assert_eq!(
            diagnostics_text(&empty),
            "No diagnostic events match (3 recorded).\n"
        );
    }

    #[test]
    fn json_is_the_wire_record() {
        let value: serde_json::Value = serde_json::from_str(&json(&overview())).unwrap();
        assert_eq!(value["revision"], 7);
        assert_eq!(value["wheels"][0]["lifecycleState"], "attached");
        assert_eq!(value["wheels"][0]["model"], "drivingForceGt");
    }
}
