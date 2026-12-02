// SPDX-License-Identifier: GPL-3.0-or-later

//! JSON control-plane records exchanged between the broker and the UI/CLI.
//!
//! Wire form: UTF-8 JSON, camelCase field names, timestamps as RFC 3339,
//! UUIDs as lowercase hyphenated strings, every enum as a camelCase string.
//! Readers ignore unknown fields so minor versions can add fields. The
//! records are also what `profiles.v2.json` and export files store, so a
//! field may be added (with a serde default) but never renamed, retyped or
//! removed.
//!
//! The control-pipe operations themselves are listed once, at the end of the
//! module: [`ControlRequest`] ties each opcode to its request body and reply
//! type, and [`AnyControlRequest`] decodes any of them by opcode.

use crate::catalog::WheelDefinition;
use crate::ipc::ErrorKind;
use crate::ipc::opcode;
use crate::lifecycle::LifecycleReason;
use crate::model::{
    DeviceLifecycleState, ForceTestDirection, RuntimeSettings, WheelIdentityStatus, WheelModel,
};
use logicontrol_common::{ConfigurationId, DeviceId, Severity};
use serde::de::DeserializeOwned;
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
    /// `None` when the wheel is saved but not connected.
    pub device_id: Option<DeviceId>,
    pub model: WheelModel,
    pub display_name: String,
    pub vendor_id: u16,
    /// The USB PID the wheel currently presents (a mode, not a model). Zero when disconnected.
    pub presented_product_id: u16,
    /// USB `bcdDevice`. Zero when unknown.
    pub version_number: u16,
    pub device_path: String,
    pub lifecycle_state: DeviceLifecycleState,
    pub lifecycle_reason: LifecycleReason,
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
    /// The wheel chosen with SelectWheel; `None` for automatic selection.
    /// The wheel in use is the entry of [`wheels`](Self::wheels) with
    /// `is_selected`.
    pub pinned_device_id: Option<DeviceId>,
    pub active_configuration_id: Option<ConfigurationId>,
    pub lifecycle_state: DeviceLifecycleState,
    pub lifecycle_reason: LifecycleReason,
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
    /// The wheel to use; `None` selects automatic mode.
    pub device_id: Option<DeviceId>,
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

/// An empty ResetEmergencyStop payload means the default, `confirm: false`.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default, Serialize, Deserialize)]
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

// ---------------------------------------------------------------------------
// Typed control requests.

/// How a control request's payload is shaped.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum RequestBody {
    /// The request has no body; a non-empty payload is malformed.
    Empty,
    /// The request has no body and any payload is ignored unread
    /// (Emergency Stop must never wait on a parse).
    Ignored,
    /// A JSON body is required; an empty payload is malformed JSON.
    Json,
    /// An empty payload means the body's `Default`. Encoding always sends JSON.
    JsonOrEmpty,
    /// An empty payload means the body's `Default`. Encoding sends an empty
    /// payload for the default and JSON otherwise.
    DefaultAsEmpty,
}

/// How a successful control reply's payload is shaped.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum ReplyBody {
    /// The reply is empty (`Response = ()`); a client ignores any payload.
    Empty,
    /// The reply is one JSON record.
    Json,
    /// The reply is one JSON record, or empty for "unchanged" / "nothing
    /// newer" (`Response = Option<record>`, empty = `None`).
    OptionalJson,
}

/// Why a control payload cannot be encoded or decoded.
#[derive(Debug, thiserror::Error)]
pub enum ControlCodecError {
    /// The opcode is not a control request (unknown, or another role's).
    /// The broker answers `Unsupported` / `UnsupportedOperation`.
    #[error("opcode {0:#06x} is not supported")]
    UnknownOpcode(u16),
    /// A request without a body ([`RequestBody::Empty`]) carried a payload.
    #[error("this request takes no payload")]
    UnexpectedPayload,
    /// JSON (de)serialisation failed. `Display` is serde_json's message alone,
    /// so callers can add their own context.
    #[error("{0}")]
    Json(serde_json::Error),
}

/// One control-pipe operation: its opcode, the shape of its payload and of
/// its successful reply, and the codecs for both. Implemented by one type per
/// opcode (unit structs for requests without a body, newtypes over the body
/// record otherwise); [`AnyControlRequest`] is the union of all of them.
///
/// A failed reply (`status != Ok`) carries an
/// [`crate::ipc::error_body::ErrorBody`] instead and is not decoded here.
pub trait ControlRequest: Sized {
    /// The opcode (`0x0100..`, see [`crate::ipc::opcode`]).
    const OPCODE: u16;
    /// How the request payload is shaped.
    const BODY: RequestBody;
    /// How a successful reply is shaped.
    const REPLY: ReplyBody;
    /// A successful reply: the JSON record, `Option<record>` for
    /// [`ReplyBody::OptionalJson`], or `()` for [`ReplyBody::Empty`].
    type Response;

    /// Encodes the request payload according to [`Self::BODY`].
    fn encode(&self) -> Result<Vec<u8>, ControlCodecError>;
    /// Decodes a request payload received with [`Self::OPCODE`].
    fn decode(payload: &[u8]) -> Result<Self, ControlCodecError>;
    /// Encodes a successful reply according to [`Self::REPLY`].
    fn encode_response(response: &Self::Response) -> Result<Vec<u8>, ControlCodecError>;
    /// Decodes the payload of a successful reply.
    fn decode_response(payload: &[u8]) -> Result<Self::Response, ControlCodecError>;
}

fn to_json<T: Serialize>(value: &T) -> Result<Vec<u8>, ControlCodecError> {
    serde_json::to_vec(value).map_err(ControlCodecError::Json)
}

fn from_json<T: DeserializeOwned>(payload: &[u8]) -> Result<T, ControlCodecError> {
    serde_json::from_slice(payload).map_err(ControlCodecError::Json)
}

fn from_json_or_default<T: DeserializeOwned + Default>(
    payload: &[u8],
) -> Result<T, ControlCodecError> {
    if payload.is_empty() {
        Ok(T::default())
    } else {
        from_json(payload)
    }
}

fn to_json_unless_default<T: Serialize + Default + PartialEq>(
    value: &T,
) -> Result<Vec<u8>, ControlCodecError> {
    if *value == T::default() {
        Ok(Vec::new())
    } else {
        to_json(value)
    }
}

fn expect_no_payload(payload: &[u8]) -> Result<(), ControlCodecError> {
    if payload.is_empty() {
        Ok(())
    } else {
        Err(ControlCodecError::UnexpectedPayload)
    }
}

fn ignore_payload(_payload: &[u8]) -> Result<(), ControlCodecError> {
    Ok(())
}

fn encode_no_reply(_response: &()) -> Result<Vec<u8>, ControlCodecError> {
    Ok(Vec::new())
}

fn decode_optional<T: DeserializeOwned>(payload: &[u8]) -> Result<Option<T>, ControlCodecError> {
    if payload.is_empty() {
        Ok(None)
    } else {
        from_json(payload).map(Some)
    }
}

fn encode_optional<T: Serialize>(response: &Option<T>) -> Result<Vec<u8>, ControlCodecError> {
    response.as_ref().map_or_else(|| Ok(Vec::new()), to_json)
}

/// Generates, from one list, a [`ControlRequest`] type per opcode and
/// [`AnyControlRequest`]. Entry syntax:
/// `Name(Body?) = OPCODE, body_kind => reply_kind(Record?);` where
/// `body_kind` is `empty`, `ignored`, `json`, `json_or_empty` or
/// `default_as_empty` and `reply_kind` is `empty()`, `json(T)` or `optional(T)`.
macro_rules! control_requests {
    (@body empty) => { RequestBody::Empty };
    (@body ignored) => { RequestBody::Ignored };
    (@body json) => { RequestBody::Json };
    (@body json_or_empty) => { RequestBody::JsonOrEmpty };
    (@body default_as_empty) => { RequestBody::DefaultAsEmpty };

    (@check_unit empty) => { expect_no_payload };
    (@check_unit ignored) => { ignore_payload };

    (@encode_body json) => { to_json };
    (@encode_body json_or_empty) => { to_json };
    (@encode_body default_as_empty) => { to_json_unless_default };
    (@decode_body json) => { from_json };
    (@decode_body json_or_empty) => { from_json_or_default };
    (@decode_body default_as_empty) => { from_json_or_default };

    (@reply empty) => { ReplyBody::Empty };
    (@reply json) => { ReplyBody::Json };
    (@reply optional) => { ReplyBody::OptionalJson };
    (@response empty ()) => { () };
    (@response json ($record:ty)) => { $record };
    (@response optional ($record:ty)) => { Option<$record> };
    (@encode_reply empty) => { encode_no_reply };
    (@encode_reply json) => { to_json };
    (@encode_reply optional) => { encode_optional };
    // An empty reply ignores whatever payload arrived, as the client always has.
    (@decode_reply empty) => { ignore_payload };
    (@decode_reply json) => { from_json };
    (@decode_reply optional) => { decode_optional };

    (@one [$($doc:tt)*] $name:ident () $op:ident $body:ident $reply:ident ($($record:ty)?)) => {
        $($doc)*
        #[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
        pub struct $name;

        impl ControlRequest for $name {
            const OPCODE: u16 = opcode::$op;
            const BODY: RequestBody = control_requests!(@body $body);
            const REPLY: ReplyBody = control_requests!(@reply $reply);
            type Response = control_requests!(@response $reply ($($record)?));

            fn encode(&self) -> Result<Vec<u8>, ControlCodecError> {
                Ok(Vec::new())
            }

            fn decode(payload: &[u8]) -> Result<Self, ControlCodecError> {
                let check = control_requests!(@check_unit $body);
                check(payload).map(|()| Self)
            }

            fn encode_response(response: &Self::Response) -> Result<Vec<u8>, ControlCodecError> {
                let encode = control_requests!(@encode_reply $reply);
                encode(response)
            }

            fn decode_response(payload: &[u8]) -> Result<Self::Response, ControlCodecError> {
                let decode = control_requests!(@decode_reply $reply);
                decode(payload)
            }
        }
    };

    (@one [$($doc:tt)*] $name:ident ($request:ty) $op:ident $body:ident $reply:ident ($($record:ty)?)) => {
        $($doc)*
        #[derive(Clone, Eq, PartialEq, Debug)]
        pub struct $name(pub $request);

        impl ControlRequest for $name {
            const OPCODE: u16 = opcode::$op;
            const BODY: RequestBody = control_requests!(@body $body);
            const REPLY: ReplyBody = control_requests!(@reply $reply);
            type Response = control_requests!(@response $reply ($($record)?));

            fn encode(&self) -> Result<Vec<u8>, ControlCodecError> {
                let encode = control_requests!(@encode_body $body);
                encode(&self.0)
            }

            fn decode(payload: &[u8]) -> Result<Self, ControlCodecError> {
                let decode = control_requests!(@decode_body $body);
                decode(payload).map(Self)
            }

            fn encode_response(response: &Self::Response) -> Result<Vec<u8>, ControlCodecError> {
                let encode = control_requests!(@encode_reply $reply);
                encode(response)
            }

            fn decode_response(payload: &[u8]) -> Result<Self::Response, ControlCodecError> {
                let decode = control_requests!(@decode_reply $reply);
                decode(payload)
            }
        }
    };

    ($(
        $(#[doc = $doc:literal])+
        $name:ident($($request:ty)?) = $op:ident, $body:ident => $reply:ident($($record:ty)?);
    )+) => {
        $(control_requests!(
            @one [$(#[doc = $doc])+] $name ($($request)?) $op $body $reply ($($record)?)
        );)+

        /// Any control-pipe request, one variant per opcode, each holding that
        /// opcode's [`ControlRequest`] type. The broker decodes a frame with
        /// [`AnyControlRequest::decode`] and matches on the variant.
        #[derive(Clone, Eq, PartialEq, Debug)]
        pub enum AnyControlRequest {
            $(
                $(#[doc = $doc])+
                $name($name),
            )+
        }

        impl AnyControlRequest {
            /// Every control opcode, in the order of the variants.
            pub const OPCODES: &'static [u16] = &[$(opcode::$op),+];

            /// Decodes the payload of a control request with `opcode`.
            /// Opcodes that are not control requests (including Hello,
            /// Goodbye and every provider opcode) are
            /// [`ControlCodecError::UnknownOpcode`].
            pub fn decode(opcode: u16, payload: &[u8]) -> Result<Self, ControlCodecError> {
                match opcode {
                    $(opcode::$op => $name::decode(payload).map(Self::$name),)+
                    other => Err(ControlCodecError::UnknownOpcode(other)),
                }
            }

            /// The opcode of this request.
            pub const fn opcode(&self) -> u16 {
                match self {
                    $(Self::$name(_) => opcode::$op,)+
                }
            }

            /// Encodes the request payload.
            pub fn encode(&self) -> Result<Vec<u8>, ControlCodecError> {
                match self {
                    $(Self::$name(request) => request.encode(),)+
                }
            }
        }

        $(
            impl From<$name> for AnyControlRequest {
                fn from(request: $name) -> Self {
                    Self::$name(request)
                }
            }
        )+
    };
}

control_requests! {
    /// GetOverview (`0x0100`): the overview. With a revision in
    /// `if_changed_since` the reply is empty (`None`) when nothing changed;
    /// the default request travels as an empty payload.
    GetOverview(OverviewRequest) = GET_OVERVIEW, default_as_empty => optional(Overview);
    /// SelectWheel (`0x0101`): selects a wheel (no device ID = automatic).
    SelectWheel(SelectWheelRequest) = SELECT_WHEEL, json => json(Overview);
    /// GetProfiles (`0x0102`): one saved wheel's default settings and profiles.
    GetProfiles(WheelConfigurationRequest) = GET_PROFILES, json => json(WheelProfileSet);
    /// ValidateProfile (`0x0103`): checks a profile without saving it.
    ValidateProfile(UpsertProfileRequest) = VALIDATE_PROFILE, json => json(ValidationReport);
    /// UpsertProfile (`0x0104`): creates or updates a profile.
    UpsertProfile(UpsertProfileRequest) = UPSERT_PROFILE, json => json(GameProfileInfo);
    /// DeleteProfile (`0x0105`).
    DeleteProfile(DeleteProfileRequest) = DELETE_PROFILE, json => empty();
    /// SetWheelDefault (`0x0106`): a saved wheel's default settings.
    SetWheelDefault(SetWheelDefaultRequest) = SET_WHEEL_DEFAULT, json => json(WheelProfileSet);
    /// ImportProfiles (`0x0107`): imports, or previews, an export document.
    ImportProfiles(ImportRequest) = IMPORT_PROFILES, json => json(ImportSummary);
    /// RemoveWheelConfiguration (`0x0108`): forgets a saved wheel.
    RemoveWheelConfiguration(WheelConfigurationRequest) = REMOVE_WHEEL_CONFIGURATION, json => empty();
    /// GetRecentApplications (`0x0109`).
    GetRecentApplications() = GET_RECENT_APPLICATIONS, empty => json(Vec<RecentApplicationInfo>);
    /// StartInputMonitor (`0x010A`).
    StartInputMonitor() = START_INPUT_MONITOR, empty => empty();
    /// GetInputSnapshot (`0x010B`): the reply is empty (`None`) when no
    /// snapshot newer than `after_sequence` exists. An empty payload means
    /// `after_sequence = 0`.
    GetInputSnapshot(InputSnapshotRequest) = GET_INPUT_SNAPSHOT, json_or_empty => optional(InputSnapshot);
    /// StopInputMonitor (`0x010C`).
    StopInputMonitor() = STOP_INPUT_MONITOR, empty => empty();
    /// GetDiagnostics (`0x010D`): the support snapshot.
    GetDiagnostics() = GET_DIAGNOSTICS, empty => json(DiagnosticSnapshot);
    /// GetDiagnosticEvents (`0x010E`): one page of the event ring.
    GetDiagnosticEvents(DiagnosticPageRequest) = GET_DIAGNOSTIC_EVENTS, json => json(DiagnosticEventPage);
    /// GetTelemetry (`0x010F`).
    GetTelemetry() = GET_TELEMETRY, empty => json(BrokerTelemetryStatus);
    /// GetRuntimeSettings (`0x0110`): the live tuning (`0..=10_000` gains).
    GetRuntimeSettings() = GET_RUNTIME_SETTINGS, empty => json(RuntimeSettings);
    /// SetRuntimeSettings (`0x0111`).
    SetRuntimeSettings(RuntimeSettings) = SET_RUNTIME_SETTINGS, json => empty();
    /// EmergencyStop (`0x0112`): always succeeds; any payload is ignored.
    EmergencyStop() = EMERGENCY_STOP, ignored => empty();
    /// ResetEmergencyStop (`0x0113`): an empty payload means `confirm: false`.
    ResetEmergencyStop(ResetEmergencyStopRequest) = RESET_EMERGENCY_STOP, json_or_empty => empty();
    /// SetForceTest (`0x0114`): starts, renews or stops the force test.
    SetForceTest(ForceTestRequest) = SET_FORCE_TEST, json => json(ForceTestLease);
    /// Shutdown (`0x0115`): an empty payload means no reason.
    Shutdown(ShutdownRequest) = SHUTDOWN, json_or_empty => empty();
    /// GetBrokerInfo (`0x0116`).
    GetBrokerInfo() = GET_BROKER_INFO, empty => json(BrokerInfo);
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
    fn runtime_settings_wire_form() {
        let json = serde_json::to_value(RuntimeSettings::DEFAULT).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "rangeDegrees": 900,
                "masterGain": 10000,
                "periodicGain": 10000,
                "springGain": 10000,
                "damperGain": 10000,
                "frictionGain": 10000,
                "boundaryForce": 3000,
                "idleAutocenter": 0
            })
        );
        assert_eq!(
            serde_json::to_string(&RuntimeSettings::DEFAULT).unwrap(),
            r#"{"rangeDegrees":900,"masterGain":10000,"periodicGain":10000,"springGain":10000,"damperGain":10000,"frictionGain":10000,"boundaryForce":3000,"idleAutocenter":0}"#
        );
        let mut extended = json.clone();
        extended["futureField"] = serde_json::json!(true);
        assert_eq!(
            serde_json::from_value::<RuntimeSettings>(extended).unwrap(),
            RuntimeSettings::DEFAULT
        );
        let mut missing = json;
        missing.as_object_mut().unwrap().remove("idleAutocenter");
        assert!(serde_json::from_value::<RuntimeSettings>(missing).is_err());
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
        assert_eq!(request.device_id, DeviceId::new(3));
        let request: OverviewRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(request.if_changed_since, None);
    }

    #[test]
    fn automatic_selection_is_a_null_device_id() {
        let automatic = SelectWheel(SelectWheelRequest { device_id: None });
        assert_eq!(automatic.encode().unwrap(), br#"{"deviceId":null}"#);
        assert_eq!(SelectWheel::decode(b"{}").unwrap(), automatic);
        assert!(SelectWheel::decode(br#"{"deviceId":0}"#).is_err());
    }

    fn wheel() -> ConfigurationId {
        ConfigurationId(Uuid::from_u128(0x0123_4567_89AB_CDEF_0123_4567_89AB_CDEF))
    }

    fn upsert() -> UpsertProfileRequest {
        UpsertProfileRequest {
            wheel_configuration_id: wheel(),
            id: Some(Uuid::from_u128(7)),
            name: "Racer".into(),
            executable_path: r"C:\Games\racer.exe".into(),
            product_name: "Racer".into(),
            publisher: "Studio".into(),
            settings: WheelTuningSettings::DEFAULT,
        }
    }

    /// One request per control opcode, with non-default bodies.
    fn every_request() -> Vec<AnyControlRequest> {
        vec![
            GetOverview(OverviewRequest {
                if_changed_since: Some(41),
            })
            .into(),
            SelectWheel(SelectWheelRequest {
                device_id: DeviceId::new(3),
            })
            .into(),
            GetProfiles(WheelConfigurationRequest {
                wheel_configuration_id: wheel(),
            })
            .into(),
            ValidateProfile(upsert()).into(),
            UpsertProfile(upsert()).into(),
            DeleteProfile(DeleteProfileRequest {
                wheel_configuration_id: wheel(),
                profile_id: Uuid::from_u128(7),
            })
            .into(),
            SetWheelDefault(SetWheelDefaultRequest {
                wheel_configuration_id: wheel(),
                settings: WheelTuningSettings {
                    range_degrees: 540,
                    ..WheelTuningSettings::DEFAULT
                },
            })
            .into(),
            ImportProfiles(ImportRequest {
                wheel_configuration_id: wheel(),
                document: ProfileExportDocument {
                    schema_version: ProfileExportDocument::SCHEMA_VERSION,
                    model: WheelModel::G27,
                    profiles: vec![ExportedProfile {
                        name: "Racer".into(),
                        executable_path: String::new(),
                        executable_name: "racer.exe".into(),
                        product_name: String::new(),
                        publisher: String::new(),
                        settings: WheelTuningSettings::DEFAULT,
                    }],
                },
                conflict: ImportConflictPolicy::Replace,
                dry_run: true,
            })
            .into(),
            RemoveWheelConfiguration(WheelConfigurationRequest {
                wheel_configuration_id: wheel(),
            })
            .into(),
            GetRecentApplications.into(),
            StartInputMonitor.into(),
            GetInputSnapshot(InputSnapshotRequest { after_sequence: 9 }).into(),
            StopInputMonitor.into(),
            GetDiagnostics.into(),
            GetDiagnosticEvents(DiagnosticPageRequest {
                offset: 2,
                count: 50,
                min_severity: Some(Severity::Warning),
            })
            .into(),
            GetTelemetry.into(),
            GetRuntimeSettings.into(),
            SetRuntimeSettings(RuntimeSettings {
                range_degrees: 540,
                ..RuntimeSettings::DEFAULT
            })
            .into(),
            EmergencyStop.into(),
            ResetEmergencyStop(ResetEmergencyStopRequest { confirm: true }).into(),
            SetForceTest(ForceTestRequest {
                wheel_configuration_id: wheel(),
                direction: ForceTestDirection::Right,
                model: WheelModel::DrivingForceGT,
                vendor_id: 0x046D,
                product_id: 0xC29A,
                revision: 0x1326,
            })
            .into(),
            Shutdown(ShutdownRequest {
                reason: "update".into(),
            })
            .into(),
            GetBrokerInfo.into(),
        ]
    }

    #[test]
    fn every_control_request_round_trips() {
        let requests = every_request();
        let opcodes: Vec<u16> = requests.iter().map(AnyControlRequest::opcode).collect();
        assert_eq!(opcodes, AnyControlRequest::OPCODES);
        // Exactly the control-only opcodes: Hello and Goodbye belong to the transport.
        let control_only: Vec<u16> = (0..=u16::MAX)
            .filter(|op| opcode::is_control(*op) && *op != opcode::HELLO && *op != opcode::GOODBYE)
            .collect();
        assert_eq!(opcodes, control_only);
        for request in requests {
            let payload = request.encode().unwrap();
            let decoded = AnyControlRequest::decode(request.opcode(), &payload).unwrap();
            assert_eq!(decoded, request, "{:#06x}", request.opcode());
        }
    }

    #[test]
    fn request_bodies_are_the_dto_json() {
        // The typed requests put the existing records on the wire unchanged.
        let request = SelectWheel(SelectWheelRequest {
            device_id: DeviceId::new(3),
        });
        assert_eq!(request.encode().unwrap(), br#"{"deviceId":3}"#);
        assert_eq!(GetTelemetry.encode().unwrap(), b"");
        assert_eq!(SelectWheel::OPCODE, opcode::SELECT_WHEEL);
        assert_eq!(SelectWheel::BODY, RequestBody::Json);
        assert_eq!(SelectWheel::REPLY, ReplyBody::Json);
    }

    #[test]
    fn unknown_and_foreign_opcodes_are_refused() {
        for op in [
            0x0F00,
            opcode::HELLO,
            opcode::GOODBYE,
            opcode::HEARTBEAT,
            opcode::START_EFFECT,
            opcode::GET_BROKER_INFO + 1,
        ] {
            assert!(
                matches!(
                    AnyControlRequest::decode(op, &[]),
                    Err(ControlCodecError::UnknownOpcode(found)) if found == op
                ),
                "{op:#06x}"
            );
        }
        assert_eq!(
            ControlCodecError::UnknownOpcode(0x0F00).to_string(),
            "opcode 0x0f00 is not supported"
        );
    }

    #[test]
    fn body_on_a_bodyless_request_is_refused() {
        for op in [
            opcode::GET_RECENT_APPLICATIONS,
            opcode::START_INPUT_MONITOR,
            opcode::STOP_INPUT_MONITOR,
            opcode::GET_DIAGNOSTICS,
            opcode::GET_TELEMETRY,
            opcode::GET_RUNTIME_SETTINGS,
            opcode::GET_BROKER_INFO,
        ] {
            assert!(
                matches!(
                    AnyControlRequest::decode(op, b"{}"),
                    Err(ControlCodecError::UnexpectedPayload)
                ),
                "{op:#06x}"
            );
            assert!(AnyControlRequest::decode(op, &[]).is_ok());
        }
        assert_eq!(
            ControlCodecError::UnexpectedPayload.to_string(),
            "this request takes no payload"
        );
        // Emergency Stop ignores its payload, whatever it is.
        assert_eq!(
            AnyControlRequest::decode(opcode::EMERGENCY_STOP, b"not json").unwrap(),
            EmergencyStop.into()
        );
        assert_eq!(EmergencyStop::BODY, RequestBody::Ignored);
    }

    #[test]
    fn required_bodies_reject_empty_and_malformed_json() {
        for payload in [&b""[..], b"{", b"[]"] {
            assert!(matches!(
                AnyControlRequest::decode(opcode::SELECT_WHEEL, payload),
                Err(ControlCodecError::Json(_))
            ));
        }
        // Unknown fields are ignored, as for every control record.
        assert_eq!(
            SelectWheel::decode(br#"{"deviceId":3,"futureField":1}"#).unwrap(),
            SelectWheel(SelectWheelRequest {
                device_id: DeviceId::new(3)
            })
        );
    }

    #[test]
    fn optional_bodies_default_when_empty() {
        assert_eq!(
            AnyControlRequest::decode(opcode::GET_OVERVIEW, &[]).unwrap(),
            GetOverview(OverviewRequest::default()).into()
        );
        assert_eq!(
            AnyControlRequest::decode(opcode::GET_INPUT_SNAPSHOT, &[]).unwrap(),
            GetInputSnapshot(InputSnapshotRequest { after_sequence: 0 }).into()
        );
        assert_eq!(
            AnyControlRequest::decode(opcode::RESET_EMERGENCY_STOP, &[]).unwrap(),
            ResetEmergencyStop(ResetEmergencyStopRequest { confirm: false }).into()
        );
        assert_eq!(
            AnyControlRequest::decode(opcode::SHUTDOWN, &[]).unwrap(),
            Shutdown(ShutdownRequest::default()).into()
        );
        // GetOverview sends its default as an empty payload; the others always send JSON.
        assert_eq!(
            GetOverview(OverviewRequest::default()).encode().unwrap(),
            b""
        );
        assert_eq!(
            GetOverview(OverviewRequest {
                if_changed_since: Some(4)
            })
            .encode()
            .unwrap(),
            br#"{"ifChangedSince":4}"#
        );
        assert_eq!(
            GetInputSnapshot(InputSnapshotRequest::default())
                .encode()
                .unwrap(),
            br#"{"afterSequence":0}"#
        );
        assert_eq!(
            Shutdown(ShutdownRequest::default()).encode().unwrap(),
            br#"{"reason":""}"#
        );
    }

    #[test]
    fn reply_shapes() {
        // Optional replies: empty means "unchanged" / "nothing newer".
        assert_eq!(GetOverview::REPLY, ReplyBody::OptionalJson);
        assert_eq!(GetOverview::encode_response(&None).unwrap(), b"");
        assert_eq!(GetOverview::decode_response(&[]).unwrap(), None);
        assert_eq!(GetInputSnapshot::decode_response(&[]).unwrap(), None);
        // Empty replies ignore any payload.
        assert_eq!(DeleteProfile::encode_response(&()).unwrap(), b"");
        assert!(DeleteProfile::decode_response(b"anything").is_ok());
        assert!(EmergencyStop::decode_response(&[]).is_ok());
        // JSON replies round-trip and reject an empty payload.
        let lease = ForceTestLease { lease_ms: 350 };
        let bytes = SetForceTest::encode_response(&lease).unwrap();
        assert_eq!(bytes, br#"{"leaseMs":350}"#);
        assert_eq!(SetForceTest::decode_response(&bytes).unwrap(), lease);
        assert!(matches!(
            SetForceTest::decode_response(&[]),
            Err(ControlCodecError::Json(_))
        ));
        let settings = GetRuntimeSettings::encode_response(&RuntimeSettings::DEFAULT).unwrap();
        assert_eq!(
            GetRuntimeSettings::decode_response(&settings).unwrap(),
            RuntimeSettings::DEFAULT
        );
        let none: Vec<RecentApplicationInfo> = Vec::new();
        let bytes = GetRecentApplications::encode_response(&none).unwrap();
        assert_eq!(bytes, b"[]");
        assert_eq!(
            GetRecentApplications::decode_response(&bytes).unwrap(),
            none
        );
    }
}
