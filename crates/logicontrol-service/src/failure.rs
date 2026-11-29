// SPDX-License-Identifier: GPL-3.0-or-later

//! The one place where internal results become IPC result codes, error kinds,
//! field names and messages.
//!
//! | Source | Result code | Error kind |
//! |---|---|---|
//! | `StoreError` | its code | its kind and field |
//! | runtime `Timeout` / `TimeoutWhileRunning` | `Timeout` | `Unspecified` |
//! | runtime `Faulted` | `InternalError` | `Internal` |
//! | runtime `Stopped` (shutting down) | `InternalError` | `Internal` |
//! | coordinator `EmergencyStopLatched` | `EmergencyStopLatched` | `EmergencyStopLatched` |
//! | coordinator `DeviceNotReady` | `DeviceNotReady` | `WheelNotReady` |
//! | coordinator, any other | that code | `Unspecified` |
//! | force test `Conflict` | `Conflict` | `ProviderActive` |
//! | force test `OtherApplicationHasPriority` | `Conflict` | `Unspecified` |

use logicontrol_protocol::ipc::error_body::ErrorBody;
use logicontrol_protocol::ipc::{ErrorKind, ResultCode};
use logicontrol_runtime::RuntimeError;
use logicontrol_store::StoreError;
use std::fmt;

/// A refused request: everything an error reply carries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Failure {
    pub code: ResultCode,
    pub kind: ErrorKind,
    /// camelCase request field; empty when no single field is at fault.
    pub field: String,
    /// English detail.
    pub message: String,
}

impl Failure {
    pub fn new(code: ResultCode, kind: ErrorKind, field: &str, message: impl Into<String>) -> Self {
        Self {
            code,
            kind,
            field: field.to_owned(),
            message: message.into(),
        }
    }

    /// `InvalidArgument` for an out-of-range value in a field.
    pub fn invalid(field: &str, message: impl Into<String>) -> Self {
        Self::new(
            ResultCode::InvalidArgument,
            ErrorKind::Unspecified,
            field,
            message,
        )
    }

    /// A JSON payload that does not decode (rule 6 on the control pipe).
    pub fn malformed(message: impl Into<String>) -> Self {
        Self::new(
            ResultCode::InvalidArgument,
            ErrorKind::MalformedRequest,
            "",
            message,
        )
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ResultCode::InternalError, ErrorKind::Internal, "", message)
    }

    pub fn body(&self) -> ErrorBody {
        ErrorBody::new(self.kind, self.field.clone(), self.message.clone())
    }

    /// A failure reported by the runtime handle.
    pub fn runtime(error: &RuntimeError) -> Self {
        match error {
            RuntimeError::Timeout | RuntimeError::TimeoutWhileRunning => Self::new(
                ResultCode::Timeout,
                ErrorKind::Unspecified,
                "",
                format!("{error}"),
            ),
            RuntimeError::Faulted { reason } => Self::internal(format!(
                "the effect runtime failed and output is stopped: {reason}"
            )),
            RuntimeError::Stopped => Self::internal("the broker is shutting down"),
            other => Self::internal(other.to_string()),
        }
    }

    /// A result code returned by the session coordinator for a provider request.
    pub fn coordinator(code: ResultCode) -> Self {
        let (kind, message) = match code {
            ResultCode::EmergencyStopLatched => {
                (ErrorKind::EmergencyStopLatched, "Emergency Stop is latched")
            }
            ResultCode::DeviceNotReady => (ErrorKind::WheelNotReady, "the wheel is not ready"),
            ResultCode::OtherApplicationHasPriority => {
                (ErrorKind::Unspecified, "another application owns the wheel")
            }
            ResultCode::SessionLost => (ErrorKind::Unspecified, "the session no longer exists"),
            ResultCode::NotFound => (ErrorKind::Unspecified, "no effect has that handle"),
            ResultCode::DeviceFull => (ErrorKind::Unspecified, "the limit has been reached"),
            ResultCode::InvalidArgument => (ErrorKind::Unspecified, "the request is invalid"),
            ResultCode::InternalError => (ErrorKind::Internal, "internal error"),
            _ => (ErrorKind::Unspecified, "the request failed"),
        };
        Self::new(code, kind, "", message)
    }

    /// A result code returned by `Coordinator::set_force_test`.
    pub fn force_test(code: ResultCode) -> Self {
        match code {
            ResultCode::Conflict => Self::new(
                ResultCode::Conflict,
                ErrorKind::ProviderActive,
                "",
                "the force test is unavailable while a game is connected",
            ),
            ResultCode::EmergencyStopLatched => Self::new(
                ResultCode::EmergencyStopLatched,
                ErrorKind::EmergencyStopLatched,
                "",
                "Emergency Stop is latched",
            ),
            ResultCode::DeviceNotReady => Self::new(
                ResultCode::DeviceNotReady,
                ErrorKind::WheelNotReady,
                "",
                "the selected wheel is not ready",
            ),
            ResultCode::OtherApplicationHasPriority => Self::new(
                ResultCode::Conflict,
                ErrorKind::Unspecified,
                "",
                "another control connection is running the force test",
            ),
            other => Self::coordinator(other),
        }
    }
}

impl From<StoreError> for Failure {
    fn from(error: StoreError) -> Self {
        Self {
            code: error.code,
            kind: error.kind,
            field: error.field.unwrap_or("").to_owned(),
            message: error.message,
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({:?}): {}", self.code, self.kind, self.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_errors_map_straight_through() {
        let failure = Failure::from(StoreError::new(
            ResultCode::InvalidArgument,
            ErrorKind::DuplicateExecutable,
            Some("executablePath"),
            "dup",
        ));
        assert_eq!(failure.code, ResultCode::InvalidArgument);
        assert_eq!(failure.kind, ErrorKind::DuplicateExecutable);
        assert_eq!(failure.field, "executablePath");
        assert_eq!(failure.body().kind, ErrorKind::DuplicateExecutable);
    }

    #[test]
    fn runtime_and_force_test_codes_map_to_specific_kinds() {
        assert_eq!(
            Failure::runtime(&RuntimeError::TimeoutWhileRunning).code,
            ResultCode::Timeout
        );
        assert_eq!(
            Failure::runtime(&RuntimeError::Faulted { reason: "x".into() }).kind,
            ErrorKind::Internal
        );
        assert_eq!(
            Failure::force_test(ResultCode::Conflict).kind,
            ErrorKind::ProviderActive
        );
        assert_eq!(
            Failure::force_test(ResultCode::DeviceNotReady).kind,
            ErrorKind::WheelNotReady
        );
        assert_eq!(
            Failure::coordinator(ResultCode::EmergencyStopLatched).kind,
            ErrorKind::EmergencyStopLatched
        );
    }
}
