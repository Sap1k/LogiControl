// SPDX-License-Identifier: GPL-3.0-or-later

//! Why the broker's device lifecycle is where it is: [`LifecycleReason`].
//!
//! The reasons travel from the device state machine through the device
//! snapshot to the control overview and the control panel. Their `Display`
//! texts (`selection-required`, `mode-switch-failed:NotConnected`,
//! `waiting-for-C29A`, ...) appear in logs and diagnostics and are listed in
//! `docs/architecture.md`; they do not change.
//!
//! In JSON (feature `control`) a reason without data is a camelCase string
//! (`"selectionRequired"`); a reason with data is an object with one camelCase
//! key (`{"modeSwitchFailed": "notConnected"}`, `{"waitingForNativeMode": 49818}`,
//! `{"nativeModeCorrelated": "containerId"}`).

use std::fmt;

/// Why an operation of the device lifecycle failed.
///
/// `Display` gives the stable name used inside lifecycle texts
/// (`broker-attach-failed:Timeout`).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
#[cfg_attr(feature = "control", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "control", serde(rename_all = "camelCase"))]
pub enum FailureCause {
    /// The device is gone.
    NotConnected,
    /// The device refused access.
    AccessDenied,
    /// A wait ran out of time.
    Timeout,
    /// The operation was cancelled.
    Cancelled,
    /// Hardware access is forbidden in this process (tests).
    Forbidden,
    /// A report did not have the device's report length.
    InvalidReportLength,
    /// The device returned data that could not be used.
    InvalidData,
    /// Another operating-system I/O error.
    Io,
    /// The effect runtime is gone or refused the request.
    Unavailable,
}

impl FailureCause {
    /// The stable name used inside lifecycle texts.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotConnected => "NotConnected",
            Self::AccessDenied => "AccessDenied",
            Self::Timeout => "Timeout",
            Self::Cancelled => "Cancelled",
            Self::Forbidden => "Forbidden",
            Self::InvalidReportLength => "InvalidReportLength",
            Self::InvalidData => "InvalidData",
            Self::Io => "Io",
            Self::Unavailable => "Unavailable",
        }
    }
}

impl fmt::Display for FailureCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which connection evidence tied a native presentation to the wheel that
/// was switched.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
#[cfg_attr(feature = "control", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "control", serde(rename_all = "camelCase"))]
pub enum CorrelationMethod {
    /// The same device container ID (`container-id`).
    ContainerId,
    /// An intersecting USB location path (`location-path`).
    LocationPath,
    /// The same parent devnode instance (`parent-instance`).
    ParentInstance,
}

impl CorrelationMethod {
    /// The lifecycle text of this method.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ContainerId => "container-id",
            Self::LocationPath => "location-path",
            Self::ParentInstance => "parent-instance",
        }
    }
}

impl fmt::Display for CorrelationMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why the device lifecycle entered its current state, or why a wheel was
/// detached. Each variant's documentation gives its `Display` text.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
#[cfg_attr(feature = "control", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "control", serde(rename_all = "camelCase"))]
pub enum LifecycleReason {
    /// `initial`: before the first scan.
    Initial,
    /// `observed`: a present wheel that is not the selected one.
    Observed,
    /// `saved`: a saved wheel configuration whose wheel is not connected
    /// (only in the control overview's wheel list).
    Saved,
    /// `no-supported-wheel`: automatic selection and no wheel present.
    NoSupportedWheel,
    /// `selected-device-absent`: the pinned wheel is not present; no other
    /// wheel is used instead.
    SelectedDeviceAbsent,
    /// `device-absent`: detach reason when the automatically used wheel disappeared.
    DeviceAbsent,
    /// `selection-required`: several wheels present in automatic mode.
    SelectionRequired,
    /// `ambiguous-physical-correlation`: evidence matched several wheels or
    /// saved configurations; the wheel stays read-only.
    AmbiguousPhysicalCorrelation,
    /// `selection-changed`: detach reason when another wheel is used.
    SelectionChanged,
    /// `already-preferred`: the wheel is already in its native presentation.
    AlreadyPreferred,
    /// `compatibility-device-observed`: a compatibility presentation was seen.
    CompatibilityDeviceObserved,
    /// `revision-identified-classic-wheel`: the compatibility presentation's
    /// revision identified a model.
    RevisionIdentified,
    /// `unexpected-presentation-output-report-length`: the compatibility
    /// presentation's output report length is not the catalog's.
    UnexpectedPresentationLength,
    /// `waiting-for-power-on-calibration`: calibrating.
    WaitingForCalibration,
    /// `waiting-for-wheel-power`: calibration timed out; retried after the
    /// power-retry delay.
    WaitingForPower,
    /// `power-on-calibration-failed:<cause>`.
    CalibrationFailed(FailureCause),
    /// `sending-preferred-mode-sequence`: sending the mode switch.
    SendingModeSwitch,
    /// `mode-switch-failed:<cause>`.
    ModeSwitchFailed(FailureCause),
    /// `waiting-for-<PID>` (four upper-case hex digits, for example
    /// `waiting-for-C29A`): the switch was sent; waiting for the native
    /// presentation with this USB product ID.
    WaitingForNativeMode(u16),
    /// `container-id`, `location-path` or `parent-instance`: the native
    /// presentation was found and correlated by this evidence.
    NativeModeCorrelated(CorrelationMethod),
    /// `ambiguous-native-mode-correlation`: more than one native presentation
    /// correlated with the switched wheel.
    AmbiguousNativeCorrelation,
    /// `native-mode-timeout`: the native presentation did not appear in time.
    NativeModeTimeout,
    /// `unexpected-native-output-report-length`: the native presentation's
    /// output report length is not the catalog's.
    UnexpectedNativeLength,
    /// `replace-device`: detach reason before opening the native presentation.
    ReplaceDevice,
    /// `remembered-steering-range-unsupported`: the remembered range is not
    /// supported by the wheel.
    RememberedRangeUnsupported,
    /// `broker-attach-failed:<cause>`.
    AttachFailed(FailureCause),
    /// `managed-broker-output-ready`: attached and ready.
    OutputReady,
    /// `continuous-output-fault`: the output pump failed while attached.
    OutputFault,
    /// `broker-shutdown`: detach reason at shutdown.
    Shutdown,
    /// `superseded`: detach reason when an attach that completed after its
    /// supersession is undone.
    Superseded,
}

impl fmt::Display for LifecycleReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::CalibrationFailed(cause) => {
                return write!(f, "power-on-calibration-failed:{cause}");
            }
            Self::ModeSwitchFailed(cause) => return write!(f, "mode-switch-failed:{cause}"),
            Self::AttachFailed(cause) => return write!(f, "broker-attach-failed:{cause}"),
            Self::WaitingForNativeMode(product_id) => {
                return write!(f, "waiting-for-{product_id:04X}");
            }
            Self::NativeModeCorrelated(method) => method.as_str(),
            Self::Initial => "initial",
            Self::Observed => "observed",
            Self::Saved => "saved",
            Self::NoSupportedWheel => "no-supported-wheel",
            Self::SelectedDeviceAbsent => "selected-device-absent",
            Self::DeviceAbsent => "device-absent",
            Self::SelectionRequired => "selection-required",
            Self::AmbiguousPhysicalCorrelation => "ambiguous-physical-correlation",
            Self::SelectionChanged => "selection-changed",
            Self::AlreadyPreferred => "already-preferred",
            Self::CompatibilityDeviceObserved => "compatibility-device-observed",
            Self::RevisionIdentified => "revision-identified-classic-wheel",
            Self::UnexpectedPresentationLength => "unexpected-presentation-output-report-length",
            Self::WaitingForCalibration => "waiting-for-power-on-calibration",
            Self::WaitingForPower => "waiting-for-wheel-power",
            Self::SendingModeSwitch => "sending-preferred-mode-sequence",
            Self::AmbiguousNativeCorrelation => "ambiguous-native-mode-correlation",
            Self::NativeModeTimeout => "native-mode-timeout",
            Self::UnexpectedNativeLength => "unexpected-native-output-report-length",
            Self::ReplaceDevice => "replace-device",
            Self::RememberedRangeUnsupported => "remembered-steering-range-unsupported",
            Self::OutputReady => "managed-broker-output-ready",
            Self::OutputFault => "continuous-output-fault",
            Self::Shutdown => "broker-shutdown",
            Self::Superseded => "superseded",
        };
        f.write_str(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_with_data_keep_their_format() {
        assert_eq!(
            LifecycleReason::ModeSwitchFailed(FailureCause::NotConnected).to_string(),
            "mode-switch-failed:NotConnected"
        );
        assert_eq!(
            LifecycleReason::CalibrationFailed(FailureCause::Io).to_string(),
            "power-on-calibration-failed:Io"
        );
        assert_eq!(
            LifecycleReason::AttachFailed(FailureCause::Unavailable).to_string(),
            "broker-attach-failed:Unavailable"
        );
        assert_eq!(
            LifecycleReason::WaitingForNativeMode(0xC29A).to_string(),
            "waiting-for-C29A"
        );
        assert_eq!(
            LifecycleReason::NativeModeCorrelated(CorrelationMethod::LocationPath).to_string(),
            "location-path"
        );
        assert_eq!(
            LifecycleReason::SelectionRequired.to_string(),
            "selection-required"
        );
    }

    #[cfg(feature = "control")]
    #[test]
    fn wire_form_is_camel_case() {
        let json = |reason: LifecycleReason| serde_json::to_string(&reason).unwrap();
        assert_eq!(
            json(LifecycleReason::SelectionRequired),
            r#""selectionRequired""#
        );
        assert_eq!(
            json(LifecycleReason::ModeSwitchFailed(
                FailureCause::NotConnected
            )),
            r#"{"modeSwitchFailed":"notConnected"}"#
        );
        assert_eq!(
            json(LifecycleReason::WaitingForNativeMode(0xC29A)),
            r#"{"waitingForNativeMode":49818}"#
        );
        assert_eq!(
            json(LifecycleReason::NativeModeCorrelated(
                CorrelationMethod::ContainerId
            )),
            r#"{"nativeModeCorrelated":"containerId"}"#
        );
        for reason in [
            LifecycleReason::Saved,
            LifecycleReason::AttachFailed(FailureCause::InvalidReportLength),
            LifecycleReason::WaitingForNativeMode(0xC29B),
        ] {
            assert_eq!(
                serde_json::from_str::<LifecycleReason>(&json(reason)).unwrap(),
                reason
            );
        }
    }
}
