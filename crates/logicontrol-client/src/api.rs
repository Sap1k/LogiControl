// SPDX-License-Identifier: GPL-3.0-or-later

//! Frozen control-plane contract between the UI/CLI and the broker.
//!
//! The UI depends on [`ControlApi`] only, so it can run against the real pipe
//! client or an in-memory fake. Methods may be added here, but existing
//! signatures must not change.

use logicontrol_common::{ConfigurationId, DeviceId};
use logicontrol_protocol::control::{
    BrokerInfo, BrokerTelemetryStatus, DeleteProfileRequest, DiagnosticEventPage,
    DiagnosticPageRequest, DiagnosticSnapshot, ForceTestLease, ForceTestRequest, GameProfileInfo,
    ImportRequest, ImportSummary, InputSnapshot, Overview, RecentApplicationInfo,
    SetWheelDefaultRequest, UpsertProfileRequest, ValidationReport, WheelProfileSet,
};
use logicontrol_protocol::ipc::{ErrorKind, ResultCode};
use logicontrol_protocol::model::RuntimeSettings;
use std::fmt;

/// Why a control request failed.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum ClientError {
    /// No broker is listening on the control pipe.
    NotRunning,
    /// A pipe with the broker's name exists but is not owned by the current user.
    /// The client refuses to talk to it.
    ServerNotOwnedByUser,
    /// The broker speaks an incompatible protocol version.
    VersionMismatch {
        broker_major: u16,
        broker_minor: u16,
    },
    /// The broker did not answer within the request deadline.
    Timeout,
    /// The connection was lost. The next call may reconnect.
    Disconnected,
    /// The broker refused the request. `kind` selects the user-facing text;
    /// `field` names the offending request field when there is one;
    /// `message` is English detail for logs and support bundles.
    Broker {
        code: ResultCode,
        kind: ErrorKind,
        field: Option<String>,
        message: String,
    },
    /// The broker's reply could not be understood.
    Protocol(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning => f.write_str("the LogiControl broker is not running"),
            Self::ServerNotOwnedByUser => {
                f.write_str("the broker pipe is not owned by the current user")
            }
            Self::VersionMismatch {
                broker_major,
                broker_minor,
            } => write!(
                f,
                "the broker speaks protocol {broker_major}.{broker_minor}, which this client does not support"
            ),
            Self::Timeout => f.write_str("the broker did not answer in time"),
            Self::Disconnected => f.write_str("the connection to the broker was lost"),
            Self::Broker { code, message, .. } if message.is_empty() => {
                write!(f, "the broker refused the request ({code})")
            }
            Self::Broker { message, .. } => f.write_str(message),
            Self::Protocol(detail) => write!(f, "unexpected reply from the broker: {detail}"),
        }
    }
}

impl std::error::Error for ClientError {}

pub type ClientResult<T> = Result<T, ClientError>;

/// The control plane. One request is in flight at a time per instance.
///
/// Every call blocks for at most the control request deadline. None of these
/// calls opens a HID device: the client never writes HID.
pub trait ControlApi: Send + 'static {
    /// Returns `Ok(None)` when `if_changed_since` equals the broker's current revision.
    fn overview(&mut self, if_changed_since: Option<u64>) -> ClientResult<Option<Overview>>;

    /// `DeviceId::AUTOMATIC` selects automatic mode.
    fn select_wheel(&mut self, device: DeviceId) -> ClientResult<Overview>;

    fn profiles(&mut self, wheel: ConfigurationId) -> ClientResult<WheelProfileSet>;

    /// Checks a profile without saving it. Problems are reported in the
    /// [`ValidationReport`], not as an error.
    fn validate_profile(
        &mut self,
        request: &UpsertProfileRequest,
    ) -> ClientResult<ValidationReport>;

    fn upsert_profile(&mut self, request: &UpsertProfileRequest) -> ClientResult<GameProfileInfo>;

    fn delete_profile(&mut self, request: &DeleteProfileRequest) -> ClientResult<()>;

    fn set_wheel_default(
        &mut self,
        request: &SetWheelDefaultRequest,
    ) -> ClientResult<WheelProfileSet>;

    /// With `dry_run` the summary previews the import and nothing is written.
    fn import_profiles(&mut self, request: &ImportRequest) -> ClientResult<ImportSummary>;

    /// Only disconnected wheels can be removed.
    fn remove_wheel_configuration(&mut self, wheel: ConfigurationId) -> ClientResult<()>;

    fn recent_applications(&mut self) -> ClientResult<Vec<RecentApplicationInfo>>;

    fn start_input_monitor(&mut self) -> ClientResult<()>;

    /// Returns `Ok(None)` when no snapshot newer than `after_sequence` exists.
    fn input_snapshot(&mut self, after_sequence: u64) -> ClientResult<Option<InputSnapshot>>;

    fn stop_input_monitor(&mut self) -> ClientResult<()>;

    fn diagnostics(&mut self) -> ClientResult<DiagnosticSnapshot>;

    fn diagnostic_events(
        &mut self,
        request: &DiagnosticPageRequest,
    ) -> ClientResult<DiagnosticEventPage>;

    fn telemetry(&mut self) -> ClientResult<BrokerTelemetryStatus>;

    fn runtime_settings(&mut self) -> ClientResult<RuntimeSettings>;

    /// Applies raw live settings without persisting them (CLI use).
    fn set_runtime_settings(&mut self, settings: &RuntimeSettings) -> ClientResult<()>;

    /// Latches Emergency Stop. Safe to call at any time, any number of times.
    fn emergency_stop(&mut self) -> ClientResult<()>;

    /// Clears the Emergency Stop latch. Call only after the user confirmed.
    fn reset_emergency_stop(&mut self) -> ClientResult<()>;

    /// Starts, renews or stops the low-force direction test. The test stops by
    /// itself unless renewed within the returned lease.
    fn set_force_test(&mut self, request: &ForceTestRequest) -> ClientResult<ForceTestLease>;

    fn broker_info(&mut self) -> ClientResult<BrokerInfo>;

    /// Asks the broker to stop all output and exit.
    fn shutdown(&mut self, reason: &str) -> ClientResult<()>;
}
