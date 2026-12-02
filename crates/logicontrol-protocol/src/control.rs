// SPDX-License-Identifier: GPL-3.0-or-later

//! JSON control-plane records exchanged between the broker and the UI/CLI.
//!
//! Wire form: UTF-8 JSON, camelCase field names, timestamps as RFC 3339,
//! UUIDs as lowercase hyphenated strings, every enum as a camelCase string.
//! Readers ignore unknown fields so minor versions can add fields.
//!
//! This module is a frozen contract: fields may be added (with a serde
//! default), but existing fields must not be renamed, retyped or removed.

use crate::catalog::WheelDefinition;
use crate::ipc::ErrorKind;
use crate::model::{
    DeviceLifecycleState, ForceTestDirection, RuntimeSettings, WheelIdentityStatus, WheelModel,
};
use logicontrol_common::{ConfigurationId, DeviceId, Severity};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

/// User-facing tuning in percent. Converts to and from [`RuntimeSettings`].
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WheelTuningSettings {
    pub range_degrees: i32,
    pub master_percent: i32,
    pub periodic_percent: i32,
    pub spring_percent: i32,
    pub damper_percent: i32,
    pub friction_percent: i32,
    pub idle_autocenter_percent: i32,
    pub soft_stop_enabled: bool,
    pub soft_stop_percent: i32,
}

impl WheelTuningSettings {
    pub const DEFAULT: Self = Self {
        range_degrees: 900,
        master_percent: 100,
        periodic_percent: 100,
        spring_percent: 100,
        damper_percent: 100,
        friction_percent: 100,
        idle_autocenter_percent: 0,
        soft_stop_enabled: true,
        soft_stop_percent: 30,
    };

    /// Soft-stop percentage remembered when [`RuntimeSettings::boundary_force`] is zero.
    pub const DEFAULT_SOFT_STOP_PERCENT: i32 = 30;

    /// Whether every percentage is within `0..=100`. Range support is checked
    /// against the wheel catalog separately.
    pub const fn percentages_valid(&self) -> bool {
        const fn ok(value: i32) -> bool {
            value >= 0 && value <= 100
        }
        ok(self.master_percent)
            && ok(self.periodic_percent)
            && ok(self.spring_percent)
            && ok(self.damper_percent)
            && ok(self.friction_percent)
            && ok(self.idle_autocenter_percent)
            && ok(self.soft_stop_percent)
    }

    /// Converts to protocol gains (`percent * 100`). Returns `None` on overflow;
    /// callers validate percentages first, so this only guards hostile input.
    pub fn to_runtime_settings(&self) -> Option<RuntimeSettings> {
        fn gain(percent: i32) -> Option<i32> {
            percent.checked_mul(100)
        }
        Some(RuntimeSettings {
            range_degrees: self.range_degrees,
            master_gain: gain(self.master_percent)?,
            periodic_gain: gain(self.periodic_percent)?,
            spring_gain: gain(self.spring_percent)?,
            damper_gain: gain(self.damper_percent)?,
            friction_gain: gain(self.friction_percent)?,
            boundary_force: if self.soft_stop_enabled {
                gain(self.soft_stop_percent)?
            } else {
                0
            },
            idle_autocenter: gain(self.idle_autocenter_percent)?,
        })
    }

    /// Converts protocol gains to percent, rounding half to even and clamping to
    /// `0..=100`, exactly as the legacy implementation did.
    pub fn from_runtime_settings(
        settings: &RuntimeSettings,
        remembered_soft_stop_percent: i32,
    ) -> Self {
        fn percent(gain: i32) -> i32 {
            ((f64::from(gain) / 100.0).round_ties_even() as i32).clamp(0, 100)
        }
        let soft_stop_enabled = settings.boundary_force > 0;
        Self {
            range_degrees: settings.range_degrees,
            master_percent: percent(settings.master_gain),
            periodic_percent: percent(settings.periodic_gain),
            spring_percent: percent(settings.spring_gain),
            damper_percent: percent(settings.damper_gain),
            friction_percent: percent(settings.friction_gain),
            idle_autocenter_percent: percent(settings.idle_autocenter),
            soft_stop_enabled,
            soft_stop_percent: if soft_stop_enabled {
                percent(settings.boundary_force)
            } else {
                remembered_soft_stop_percent.clamp(0, 100)
            },
        }
    }
}

impl Default for WheelTuningSettings {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Why a tuning cannot be applied to a wheel. The English text is the legacy
/// `WheelTuningSettings.TryValidate` text.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, thiserror::Error)]
pub enum TuningValidationError {
    /// The wheel cannot be set to this range.
    #[error("{display_name} does not support a {degrees}-degree range.")]
    RangeUnsupported {
        /// Display name of the wheel.
        display_name: &'static str,
        /// The rejected range in degrees.
        degrees: i32,
    },
    /// A percentage is outside `0..=100`.
    #[error("Force-feedback percentages must be between 0 and 100.")]
    PercentOutOfRange,
}

impl TuningValidationError {
    /// The matching IPC error kind.
    pub const fn error_kind(&self) -> ErrorKind {
        match self {
            Self::RangeUnsupported { .. } => ErrorKind::RangeUnsupported,
            Self::PercentOutOfRange => ErrorKind::PercentOutOfRange,
        }
    }
}

/// Checks a tuning against a wheel exactly as the legacy
/// `WheelTuningSettings.TryValidate` did: the range first, then the percentages.
pub fn validate_tuning(
    tuning: &WheelTuningSettings,
    definition: &WheelDefinition,
) -> Result<(), TuningValidationError> {
    if !definition.steering_range.supports(tuning.range_degrees) {
        return Err(TuningValidationError::RangeUnsupported {
            display_name: definition.display_name,
            degrees: tuning.range_degrees,
        });
    }
    if !tuning.percentages_valid() {
        return Err(TuningValidationError::PercentOutOfRange);
    }
    Ok(())
}

/// One connected or saved wheel.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WheelControlInfo {
    pub configuration_id: ConfigurationId,
    /// Zero when the wheel is saved but not connected.
    pub device_id: DeviceId,
    pub model: WheelModel,
    pub display_name: String,
    pub vendor_id: u16,
    /// The USB PID the wheel currently presents (a mode, not a model). Zero when disconnected.
    pub presented_product_id: u16,
    /// USB `bcdDevice`. Zero when unknown.
    pub version_number: u16,
    pub device_path: String,
    pub lifecycle_state: DeviceLifecycleState,
    pub lifecycle_reason: String,
    pub is_selected: bool,
    pub is_ready: bool,
    pub minimum_range_degrees: i32,
    pub maximum_range_degrees: i32,
    /// Non-empty when the wheel supports only these ranges (Driving Force Pro: 200 and 900).
    #[serde(default)]
    pub discrete_ranges: Vec<i32>,
    #[serde(default)]
    pub driver_service: Option<String>,
    #[serde(default)]
    pub driver_provider: Option<String>,
    #[serde(default)]
    pub driver_inf_path: Option<String>,
    #[serde(default)]
    pub input_report_len: u16,
    #[serde(default)]
    pub output_report_len: u16,
    #[serde(default)]
    pub feature_report_len: u16,
    pub identity_status: WheelIdentityStatus,
}

/// The three telemetry counters shown outside the Diagnostics page.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetrySummary {
    pub ticks: u64,
    pub missed_deadlines: u64,
    pub write_failures: u64,
}

/// Everything the UI needs for its header, Overview and Wheel pages, in one reply.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Overview {
    /// Increases whenever any other field changes. Pass it back as
    /// [`OverviewRequest::if_changed_since`] to skip unchanged replies.
    pub revision: u64,
    pub device_ready: bool,
    pub emergency_stop_latched: bool,
    pub has_active_effects: bool,
    pub provider_session_count: u32,
    pub downloaded_effect_count: u32,
    pub is_automatic_selection: bool,
    /// Zero when no wheel is selected.
    pub selected_device_id: DeviceId,
    pub active_configuration_id: Option<ConfigurationId>,
    pub lifecycle_state: DeviceLifecycleState,
    pub lifecycle_reason: String,
    pub active_executable_path: Option<String>,
    pub active_application_name: Option<String>,
    pub active_profile_name: Option<String>,
    pub active_settings: WheelTuningSettings,
    pub wheels: Vec<WheelControlInfo>,
    pub telemetry: TelemetrySummary,
    /// Set when the profile store could not be loaded and was quarantined.
    #[serde(default)]
    pub store_warning: Option<String>,
}

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OverviewRequest {
    /// When equal to the broker's current revision the reply has an empty payload.
    #[serde(default)]
    pub if_changed_since: Option<u64>,
}

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectWheelRequest {
    /// Zero selects automatic mode.
    pub device_id: DeviceId,
}

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WheelConfigurationRequest {
    pub wheel_configuration_id: ConfigurationId,
}

#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameProfileInfo {
    pub id: Uuid,
    pub wheel_configuration_id: ConfigurationId,
    pub name: String,
    pub executable_path: String,
    pub product_name: String,
    pub publisher: String,
    pub settings: WheelTuningSettings,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub last_used_at: Option<OffsetDateTime>,
}

#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WheelProfileSet {
    pub wheel_configuration_id: ConfigurationId,
    pub model: WheelModel,
    pub wheel_display_name: String,
    pub default_settings: WheelTuningSettings,
    pub profiles: Vec<GameProfileInfo>,
}

#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertProfileRequest {
    pub wheel_configuration_id: ConfigurationId,
    /// `None` creates a profile; `Some` updates that profile.
    #[serde(default)]
    pub id: Option<Uuid>,
    pub name: String,
    pub executable_path: String,
    #[serde(default)]
    pub product_name: String,
    #[serde(default)]
    pub publisher: String,
    pub settings: WheelTuningSettings,
}

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteProfileRequest {
    pub wheel_configuration_id: ConfigurationId,
    pub profile_id: Uuid,
}

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetWheelDefaultRequest {
    pub wheel_configuration_id: ConfigurationId,
    pub settings: WheelTuningSettings,
}

/// One problem found by validation. `field` uses the request's camelCase field
/// path (for example `name`, `executablePath`, `settings.rangeDegrees`).
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidationIssue {
    pub field: String,
    pub kind: ErrorKind,
    pub message: String,
}

#[derive(Clone, Eq, PartialEq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidationReport {
    pub issues: Vec<ValidationIssue>,
}

/// A profile as written to an export file.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedProfile {
    pub name: String,
    /// Empty when the exporter chose not to include local paths.
    #[serde(default)]
    pub executable_path: String,
    #[serde(default)]
    pub executable_name: String,
    #[serde(default)]
    pub product_name: String,
    #[serde(default)]
    pub publisher: String,
    pub settings: WheelTuningSettings,
}

#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileExportDocument {
    pub schema_version: u32,
    pub model: WheelModel,
    pub profiles: Vec<ExportedProfile>,
}

impl ProfileExportDocument {
    pub const SCHEMA_VERSION: u32 = 1;
}

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ImportConflictPolicy {
    /// Keep the existing profile for an executable that already has one.
    Skip,
    /// Overwrite the existing profile for that executable.
    Replace,
}

#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportRequest {
    pub wheel_configuration_id: ConfigurationId,
    pub document: ProfileExportDocument,
    pub conflict: ImportConflictPolicy,
    /// When true nothing is written; the reply previews what would happen.
    pub dry_run: bool,
}

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ImportAction {
    Add,
    Replace,
    Skip,
    Reject,
}

/// Outcome for one profile in an import document, in document order.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportEntry {
    pub index: u32,
    pub name: String,
    pub executable_path: String,
    pub action: ImportAction,
    /// Present when `action` is `reject`.
    #[serde(default)]
    pub issue: Option<ValidationIssue>,
}

/// Result of an import or of its dry run. An import is all-or-nothing: when any
/// entry is rejected nothing is written and `committed` is false.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportSummary {
    pub added: u32,
    pub replaced: u32,
    pub skipped: u32,
    pub rejected: u32,
    pub committed: bool,
    pub entries: Vec<ImportEntry>,
}

#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentApplicationInfo {
    pub executable_path: String,
    pub product_name: String,
    pub publisher: String,
    #[serde(with = "time::serde::rfc3339")]
    pub last_seen_at: OffsetDateTime,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputControlValue {
    pub usage_page: u16,
    pub usage: u16,
    pub name: String,
    pub raw_value: i32,
    pub logical_minimum: i32,
    pub logical_maximum: i32,
    /// `0.0..=1.0`.
    pub normalized_value: f64,
}

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputSnapshotRequest {
    /// The reply has an empty payload when no newer snapshot exists.
    #[serde(default)]
    pub after_sequence: u64,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InputSnapshot {
    pub is_monitoring: bool,
    pub sequence: u64,
    #[serde(with = "time::serde::rfc3339")]
    pub sampled_at: OffsetDateTime,
    pub axes: Vec<InputControlValue>,
    /// One-based HID button numbers currently pressed.
    pub pressed_buttons: Vec<u16>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticEntry {
    #[serde(with = "time::serde::rfc3339")]
    pub timestamp: OffsetDateTime,
    pub severity: Severity,
    pub area: String,
    pub message: String,
}

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticPageRequest {
    /// Zero is the newest event.
    pub offset: u32,
    /// `1..=256`.
    pub count: u32,
    #[serde(default)]
    pub min_severity: Option<Severity>,
}

#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticEventPage {
    pub offset: u32,
    pub total_count: u32,
    pub entries: Vec<DiagnosticEntry>,
}

/// Runtime counters. All are totals since the broker started.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerTelemetryStatus {
    pub ticks: u64,
    pub missed_deadlines: u64,
    pub overruns: u64,
    pub commands: u64,
    pub desired_publications: u64,
    pub barrier_publications: u64,
    pub coalesced_reports: u64,
    pub hid_submissions: u64,
    pub hid_completions: u64,
    pub write_failures: u64,
    pub maximum_queue_depth: u64,
}

#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticSnapshot {
    pub broker_version: String,
    pub operating_system: String,
    /// `None` when the Memory Integrity state could not be read.
    pub memory_integrity_enabled: Option<bool>,
    pub overview: Overview,
    pub telemetry: BrokerTelemetryStatus,
    pub recent_events: Vec<DiagnosticEntry>,
}

/// Starts, renews or stops the low-force direction test.
///
/// The identity fields must echo what the UI displayed to the user; the broker
/// refuses the request when they do not match the selected wheel.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForceTestRequest {
    pub wheel_configuration_id: ConfigurationId,
    pub direction: ForceTestDirection,
    pub model: WheelModel,
    pub vendor_id: u16,
    pub product_id: u16,
    pub revision: u16,
}

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForceTestLease {
    /// The test stops unless renewed within this many milliseconds.
    pub lease_ms: u32,
}

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResetEmergencyStopRequest {
    /// Must be true: the user confirmed the wheel is safe.
    pub confirm: bool,
}

#[derive(Clone, Eq, PartialEq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShutdownRequest {
    #[serde(default)]
    pub reason: String,
}

/// Raw runtime settings as used by the CLI (`0..=10_000` gains).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSettingsDto {
    pub range_degrees: i32,
    pub master_gain: i32,
    pub periodic_gain: i32,
    pub spring_gain: i32,
    pub damper_gain: i32,
    pub friction_gain: i32,
    pub boundary_force: i32,
    pub idle_autocenter: i32,
}

impl From<RuntimeSettings> for RuntimeSettingsDto {
    fn from(value: RuntimeSettings) -> Self {
        Self {
            range_degrees: value.range_degrees,
            master_gain: value.master_gain,
            periodic_gain: value.periodic_gain,
            spring_gain: value.spring_gain,
            damper_gain: value.damper_gain,
            friction_gain: value.friction_gain,
            boundary_force: value.boundary_force,
            idle_autocenter: value.idle_autocenter,
        }
    }
}

impl From<RuntimeSettingsDto> for RuntimeSettings {
    fn from(value: RuntimeSettingsDto) -> Self {
        Self {
            range_degrees: value.range_degrees,
            master_gain: value.master_gain,
            periodic_gain: value.periodic_gain,
            spring_gain: value.spring_gain,
            damper_gain: value.damper_gain,
            friction_gain: value.friction_gain,
            boundary_force: value.boundary_force,
            idle_autocenter: value.idle_autocenter,
        }
    }
}

#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrokerInfo {
    pub version: String,
    pub protocol_major: u16,
    pub protocol_minor: u16,
    pub pid: u32,
    pub executable_path: String,
    pub profile_store_path: String,
    pub log_directory: String,
    pub build_id: String,
    /// True when the broker runs against the synthetic HID backend.
    pub fake_hid: bool,
    /// True when the broker was started with the experimental soft stop enabled.
    /// When false, the soft-stop tuning values are stored but have no effect.
    #[serde(default)]
    pub soft_stop_enabled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_conversion_rounds_half_to_even_and_clamps() {
        let settings = |gain: i32| RuntimeSettings {
            master_gain: gain,
            ..RuntimeSettings::DEFAULT
        };
        let percent = |gain: i32| {
            WheelTuningSettings::from_runtime_settings(&settings(gain), 30).master_percent
        };
        assert_eq!(percent(50), 0);
        assert_eq!(percent(150), 2);
        assert_eq!(percent(250), 2);
        assert_eq!(percent(350), 4);
        assert_eq!(percent(149), 1);
        assert_eq!(percent(10_000), 100);
        assert_eq!(percent(20_000), 100);
        assert_eq!(percent(-500), 0);
    }

    #[test]
    fn soft_stop_maps_to_boundary_force() {
        let mut tuning = WheelTuningSettings::DEFAULT;
        assert_eq!(
            tuning.to_runtime_settings().unwrap(),
            RuntimeSettings::DEFAULT
        );
        tuning.soft_stop_enabled = false;
        let runtime = tuning.to_runtime_settings().unwrap();
        assert_eq!(runtime.boundary_force, 0);
        let back = WheelTuningSettings::from_runtime_settings(&runtime, 45);
        assert!(!back.soft_stop_enabled);
        assert_eq!(back.soft_stop_percent, 45);
        assert_eq!(
            WheelTuningSettings::from_runtime_settings(&runtime, 500).soft_stop_percent,
            100
        );
    }

    #[test]
    fn hostile_percentages_do_not_overflow() {
        let tuning = WheelTuningSettings {
            master_percent: i32::MAX,
            ..WheelTuningSettings::DEFAULT
        };
        assert!(!tuning.percentages_valid());
        assert_eq!(tuning.to_runtime_settings(), None);
    }

    #[test]
    fn wire_form_is_camel_case_with_string_enums() {
        let request = ForceTestRequest {
            wheel_configuration_id: ConfigurationId(Uuid::nil()),
            direction: ForceTestDirection::Left,
            model: WheelModel::DrivingForceGT,
            vendor_id: 0x046D,
            product_id: 0xC29A,
            revision: 0x1326,
        };
        let json = serde_json::to_value(request).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "wheelConfigurationId": "00000000-0000-0000-0000-000000000000",
                "direction": "left",
                "model": "drivingForceGt",
                "vendorId": 1133,
                "productId": 49818,
                "revision": 4902
            })
        );
        assert_eq!(
            serde_json::from_value::<ForceTestRequest>(json).unwrap(),
            request
        );
    }

    #[test]
    fn export_documents_round_trip() {
        let json = r#"{
            "schemaVersion": 1,
            "model": "drivingForcePro",
            "profiles": [{
                "name": "Example",
                "executablePath": "",
                "executableName": "game.exe",
                "productName": "Example Game",
                "publisher": "Example Studio",
                "settings": {
                    "rangeDegrees": 200, "masterPercent": 80, "periodicPercent": 100,
                    "springPercent": 100, "damperPercent": 100, "frictionPercent": 100,
                    "idleAutocenterPercent": 0, "softStopEnabled": true, "softStopPercent": 30
                }
            }]
        }"#;
        let document: ProfileExportDocument = serde_json::from_str(json).unwrap();
        assert_eq!(document.model, WheelModel::DrivingForcePro);
        assert_eq!(document.profiles[0].settings.range_degrees, 200);
    }

    #[test]
    fn unknown_fields_are_ignored_and_optional_fields_default() {
        let json = r#"{"deviceId": 3, "futureField": true}"#;
        let request: SelectWheelRequest = serde_json::from_str(json).unwrap();
        assert_eq!(request.device_id, DeviceId(3));
        let request: OverviewRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(request.if_changed_since, None);
    }
}
