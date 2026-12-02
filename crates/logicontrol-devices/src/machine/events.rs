// SPDX-License-Identifier: GPL-3.0-or-later

//! The machine's vocabulary: the events it handles, the actions it returns
//! and the answers it gives to requests.

use crate::link::{AttachId, DetachRequest, LinkError, hid_failure_cause};
use logicontrol_common::{ConfigurationId, DeviceId, Micros};
use logicontrol_hid::{HidDeviceInfo, HidError, SteeringCalibrationObservation};
use logicontrol_protocol::catalog::WheelDefinition;
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::{FailureCause, RuntimeSettings};
use std::fmt;
use std::time::Duration;

/// Where a settings change comes from.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum SettingsOrigin {
    /// The user's settings for the wheel. Remembered per wheel and applied
    /// again when the wheel re-attaches.
    Wheel,
    /// A game profile applied while a game owns the wheel. Applied to the
    /// runtime but never remembered: a profile's range must not become what
    /// the wheel re-attaches with.
    Profile,
}

/// Identifies one operation. Completion events carry it; a completion whose
/// id is not the outstanding operation's is ignored.
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
pub struct OpId(pub u64);

/// Identifies one scheduled timer. A timer event whose id is not armed is ignored.
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
pub struct TimerId(pub u64);

/// Identifies a pending request; the machine answers it with [`DeviceAction::Reply`].
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
pub struct ReplyId(pub u64);

/// One framed mode-switch report.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct SwitchReport {
    /// The report, exactly `HIDP_CAPS.OutputReportByteLength` bytes.
    pub report: Vec<u8>,
    /// The wheel detaches after this report: the device-gone error family
    /// ([`HidError::NotConnected`]) is success for this step.
    pub detach_expected: bool,
}

/// Why an operation failed.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub enum OperationError {
    /// A HID call failed.
    Hid(HidError),
    /// The output link failed.
    Link(LinkError),
    /// The operation was cancelled.
    Cancelled,
}

impl OperationError {
    /// The cause carried in the lifecycle reason of the failed step.
    pub fn cause(&self) -> FailureCause {
        match self {
            Self::Hid(error) => hid_failure_cause(error),
            Self::Link(error) => error.cause(),
            Self::Cancelled => FailureCause::Cancelled,
        }
    }
}

impl fmt::Display for OperationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hid(error) => error.fmt(f),
            Self::Link(error) => error.fmt(f),
            Self::Cancelled => f.write_str("the operation was cancelled"),
        }
    }
}

/// Result of a [`DeviceEvent::Select`].
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum SelectResult {
    /// The selection is in effect and the transition it caused has ended
    /// (attached, faulted, waiting, or superseded by a later request).
    Applied,
    /// No present wheel has that ID.
    UnknownDevice,
    /// The device manager is shutting down.
    ShutDown,
}

/// The answer to a request.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub enum ReplyOutcome {
    /// Answer to [`DeviceEvent::Select`].
    Select(SelectResult),
    /// Answer to [`DeviceEvent::SetSettings`] (sent by whoever executes
    /// [`DeviceAction::ApplySettings`], or by the machine when rejected).
    Settings(Result<(), ResultCode>),
    /// Answer to [`DeviceEvent::RemoveConfiguration`].
    Removal(Result<(), ResultCode>),
    /// Answer to [`DeviceEvent::Shutdown`]: nothing is attached any more.
    ShutdownComplete,
}

/// Input to [`DeviceMachine::handle`](super::DeviceMachine::handle).
#[derive(Clone, Debug)]
pub enum DeviceEvent {
    /// Scan now, without debounce (start-up).
    ScanNow,
    /// A device-change notification: scan after the debounce.
    Rescan,
    /// A scheduled timer is due.
    Timer(TimerId),
    /// [`DeviceAction::Enumerate`] ended.
    Scanned {
        /// The operation.
        op: OpId,
        /// Every present HID interface, or the enumeration error.
        result: Result<Vec<HidDeviceInfo>, HidError>,
    },
    /// [`DeviceAction::Calibrate`] ended.
    CalibrationDone {
        /// The operation.
        op: OpId,
        /// The observation, or the error (`Timeout` means wheel power absent).
        result: Result<SteeringCalibrationObservation, HidError>,
    },
    /// [`DeviceAction::ModeSwitch`] ended. The transport is closed.
    ModeSwitchDone {
        /// The operation.
        op: OpId,
        /// Success, or the first non-tolerated failure.
        result: Result<(), OperationError>,
    },
    /// [`DeviceAction::OpenAndInitialize`] ended. On success the output link
    /// owns the transport; on failure it is closed.
    AttachDone {
        /// The operation.
        op: OpId,
        /// Success or failure.
        result: Result<(), OperationError>,
    },
    /// [`DeviceAction::Detach`] ended; the transport is closed.
    DetachDone {
        /// The operation.
        op: OpId,
        /// The settings in effect at detach (remembered for the wheel).
        settings: Option<RuntimeSettings>,
    },
    /// The output link's pump failed for this attach.
    OutputFault {
        /// The failed attach.
        attach: AttachId,
    },
    /// Pin a wheel, or return to automatic selection.
    Select {
        /// The wheel; `None` for automatic selection.
        device: Option<DeviceId>,
        /// Where to answer.
        reply: ReplyId,
    },
    /// Change the runtime settings of the selected wheel.
    SetSettings {
        /// The settings.
        settings: RuntimeSettings,
        /// Whether these are the wheel's own settings (remembered for its
        /// next attach) or a game profile's (applied, never remembered).
        origin: SettingsOrigin,
        /// Where to answer.
        reply: ReplyId,
    },
    /// Forget a disconnected wheel's saved configuration.
    RemoveConfiguration {
        /// The configuration.
        configuration: ConfigurationId,
        /// Where to answer.
        reply: ReplyId,
    },
    /// Detach and stop.
    Shutdown {
        /// Where to answer once nothing is attached.
        reply: ReplyId,
    },
}

impl DeviceEvent {
    /// The operation whose end this event reports, for the completion events.
    pub fn completed_operation(&self) -> Option<OpId> {
        match self {
            Self::Scanned { op, .. }
            | Self::CalibrationDone { op, .. }
            | Self::ModeSwitchDone { op, .. }
            | Self::AttachDone { op, .. }
            | Self::DetachDone { op, .. } => Some(*op),
            _ => None,
        }
    }
}

/// Output of [`DeviceMachine::handle`](super::DeviceMachine::handle), to be
/// executed in order.
#[derive(Clone, Debug)]
pub enum DeviceAction {
    /// Operation: enumerate HID interfaces → [`DeviceEvent::Scanned`].
    Enumerate {
        /// The operation.
        op: OpId,
    },
    /// Operation: wait for the power-on calibration → [`DeviceEvent::CalibrationDone`].
    Calibrate {
        /// The operation.
        op: OpId,
        /// The compatibility presentation.
        device: HidDeviceInfo,
        /// Calibration timeout.
        timeout: Duration,
    },
    /// Operation: open `device` and send each report with
    /// `set_output_report` (`HidD_SetOutputReport`), never `WriteFile`
    /// → [`DeviceEvent::ModeSwitchDone`].
    ModeSwitch {
        /// The operation.
        op: OpId,
        /// The compatibility presentation.
        device: HidDeviceInfo,
        /// The framed plan, in send order.
        steps: Vec<SwitchReport>,
    },
    /// Operation: apply `settings` through the link, open `device`, write
    /// `init_reports` with `write_output_report` in order, then hand the
    /// transport to the link with the final autocenter barrier
    /// → [`DeviceEvent::AttachDone`].
    OpenAndInitialize {
        /// The operation.
        op: OpId,
        /// The attach this creates.
        attach: AttachId,
        /// The native presentation.
        device: HidDeviceInfo,
        /// The wheel.
        definition: &'static WheelDefinition,
        /// The remembered settings to apply first.
        settings: RuntimeSettings,
        /// StopAll, autocenter off, range report(s), autocenter parameters.
        init_reports: Vec<Vec<u8>>,
    },
    /// Operation: detach through the link → [`DeviceEvent::DetachDone`].
    Detach {
        /// The operation.
        op: OpId,
        /// What to detach and why.
        request: DetachRequest,
    },
    /// Cancel the operation (cancel token and transport canceller). Its end
    /// must still be reported.
    CancelOperation {
        /// The operation.
        op: OpId,
    },
    /// Apply settings through the link, then answer `reply` with the link's
    /// result. The runtime republishes range and autocenter to an attached
    /// wheel itself when its settings change; the device layer sends no
    /// report for a settings change.
    ApplySettings {
        /// Validated settings.
        settings: RuntimeSettings,
        /// Where to answer.
        reply: ReplyId,
    },
    /// Arm a timer (deliver [`DeviceEvent::Timer`] at `at` or later).
    Schedule {
        /// The timer.
        timer: TimerId,
        /// Due time.
        at: Micros,
    },
    /// Disarm a timer.
    CancelTimer {
        /// The timer.
        timer: TimerId,
    },
    /// The snapshot changed; read
    /// [`DeviceMachine::snapshot`](super::DeviceMachine::snapshot).
    Publish,
    /// Answer a request.
    Reply {
        /// The request.
        reply: ReplyId,
        /// The answer.
        outcome: ReplyOutcome,
    },
    /// Shutdown finished; stop delivering events.
    Exit,
}

impl DeviceAction {
    /// The operation id, for the operation actions.
    pub fn operation(&self) -> Option<OpId> {
        match self {
            Self::Enumerate { op }
            | Self::Calibrate { op, .. }
            | Self::ModeSwitch { op, .. }
            | Self::OpenAndInitialize { op, .. }
            | Self::Detach { op, .. } => Some(*op),
            _ => None,
        }
    }
}
