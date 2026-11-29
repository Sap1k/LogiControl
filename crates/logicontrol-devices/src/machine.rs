// SPDX-License-Identifier: GPL-3.0-or-later

//! [`DeviceMachine`]: the device lifecycle as a sans-IO state machine.
//!
//! The machine never reads a clock, never blocks and never touches a HID
//! device. Its caller passes `now` and an event; it returns actions. Blocking
//! work (enumeration, calibration, mode switch, attach, detach) is requested
//! as an *operation* action carrying an [`OpId`]; the caller reports its end
//! with an event carrying the same id. At most one operation is outstanding
//! at any time, so two HID transitions can never overlap: a superseded
//! operation is cancelled and the next one starts only after the superseded
//! one reported its end (its transport is closed by then).
//!
//! The only collaborators the machine calls directly are the
//! [`WheelConfigResolver`] (an in-memory store lookup) and the
//! [`DiagnosticSink`].
//!
//! # States, events, actions
//!
//! | Lifecycle state (reason) | Entered on | Leaves on |
//! |---|---|---|
//! | `Absent` (`initial`, `no-supported-wheel`, `selected-device-absent`) | scan without a usable wheel | scan with one |
//! | `Observed` (`selection-required`, `ambiguous-physical-correlation`, `compatibility-device-observed`) | several wheels in automatic mode, conflicting evidence, a compatibility wheel | selection / next scan |
//! | `Identified` (`revision-identified-classic-wheel`) | compatibility wheel whose revision matched | calibration starts (unless the attempt is suppressed) |
//! | `Calibrating` (`waiting-for-power-on-calibration`) | `Calibrate` operation | `CalibrationDone` |
//! | `WaitingForPower` (`waiting-for-wheel-power`) | calibration timed out | power-retry timer → scan |
//! | `Switching` (`sending-preferred-mode-sequence`) | `ModeSwitch` operation (the attempt is committed first) | `ModeSwitchDone` |
//! | `AwaitingNativeMode` (`waiting-for-C29A`, ...) | switch sent | poll timer → `Enumerate` → native presentation correlated, or timeout |
//! | `NativeModeReady` (`already-preferred`, `container-id`, `location-path`, `parent-instance`) | native presentation chosen | settle timer → detach → `OpenAndInitialize` |
//! | `Attached` (`managed-broker-output-ready`) | `AttachDone` ok | removal, selection change, fault, shutdown |
//! | `Faulted` (see [`reasons`]) | any failure | next scan / selection |
//!
//! Timers: rescan debounce, power retry, native-mode poll, native-mode settle.

use crate::correlation::{
    PhysicalWheelRecord, Presentation, correlates, correlation_method, eq_ignore_case,
    group_presentations, is_preferred_presentation_of, persistent_aliases, select_representative,
};
use crate::link::{
    AttachId, DetachRequest, LinkError, WheelConfigResolver, WheelIdentityRequest, hid_error_name,
};
use crate::options::DeviceOptions;
use crate::snapshot::{DeviceSnapshot, WheelCandidate};
use logicontrol_common::{ConfigurationId, DeviceId, DiagnosticSink, Micros, Severity};
use logicontrol_hid::report::format_command;
use logicontrol_hid::{HidDeviceInfo, HidError, SteeringCalibrationObservation};
use logicontrol_protocol::catalog::{
    COMPATIBILITY_PRODUCT_ID, LOGITECH_VENDOR_ID, MAXIMUM_CANDIDATES, WheelDefinition,
    WheelIdentity,
};
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::validate::validate_runtime_settings;
use logicontrol_protocol::{
    ClassicWheelProtocol, DeviceLifecycleState, LogitechCommand, RuntimeSettings, try_identify,
};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::Arc;

/// Lifecycle reason strings (legacy texts; the UI and tests depend on them).
pub mod reasons {
    /// Before the first scan.
    pub const INITIAL: &str = "initial";
    /// Automatic selection and no wheel present.
    pub const NO_SUPPORTED_WHEEL: &str = "no-supported-wheel";
    /// The pinned wheel is not present; no other wheel is used instead.
    pub const SELECTED_DEVICE_ABSENT: &str = "selected-device-absent";
    /// Detach reason when the automatically used wheel disappeared.
    pub const DEVICE_ABSENT: &str = "device-absent";
    /// Several wheels present in automatic mode.
    pub const SELECTION_REQUIRED: &str = "selection-required";
    /// Evidence matched several wheels or saved configurations.
    pub const AMBIGUOUS_PHYSICAL_CORRELATION: &str = "ambiguous-physical-correlation";
    /// Detach reason when another wheel is used.
    pub const SELECTION_CHANGED: &str = "selection-changed";
    /// The wheel is already in its native presentation.
    pub const ALREADY_PREFERRED: &str = "already-preferred";
    /// A compatibility presentation was seen.
    pub const COMPATIBILITY_DEVICE_OBSERVED: &str = "compatibility-device-observed";
    /// The compatibility presentation's revision identified a model.
    pub const REVISION_IDENTIFIED: &str = "revision-identified-classic-wheel";
    /// The compatibility presentation's output report length is not the catalog's.
    pub const UNEXPECTED_PRESENTATION_LENGTH: &str = "unexpected-presentation-output-report-length";
    /// Calibrating.
    pub const WAITING_FOR_CALIBRATION: &str = "waiting-for-power-on-calibration";
    /// Calibration timed out; retried after the power-retry delay.
    pub const WAITING_FOR_POWER: &str = "waiting-for-wheel-power";
    /// Prefix of a calibration failure reason (`power-on-calibration-failed:<error>`).
    pub const CALIBRATION_FAILED_PREFIX: &str = "power-on-calibration-failed:";
    /// Sending the mode switch.
    pub const SENDING_MODE_SWITCH: &str = "sending-preferred-mode-sequence";
    /// Prefix of a mode-switch failure reason (`mode-switch-failed:<error>`). New in the rewrite.
    pub const MODE_SWITCH_FAILED_PREFIX: &str = "mode-switch-failed:";
    /// More than one native presentation correlated with the switched wheel.
    pub const AMBIGUOUS_NATIVE: &str = "ambiguous-native-mode-correlation";
    /// The native presentation did not appear in time.
    pub const NATIVE_MODE_TIMEOUT: &str = "native-mode-timeout";
    /// The native presentation's output report length is not the catalog's.
    pub const UNEXPECTED_NATIVE_LENGTH: &str = "unexpected-native-output-report-length";
    /// Detach reason before opening the native presentation.
    pub const REPLACE_DEVICE: &str = "replace-device";
    /// The remembered range is not supported by the wheel.
    pub const REMEMBERED_RANGE_UNSUPPORTED: &str = "remembered-steering-range-unsupported";
    /// Prefix of an attach failure reason (`broker-attach-failed:<error>`).
    pub const ATTACH_FAILED_PREFIX: &str = "broker-attach-failed:";
    /// Attached and ready.
    pub const OUTPUT_READY: &str = "managed-broker-output-ready";
    /// The output pump failed while attached.
    pub const OUTPUT_FAULT: &str = "continuous-output-fault";
    /// Detach reason at shutdown.
    pub const SHUTDOWN: &str = "broker-shutdown";
    /// Detach reason when an attach that completed after its supersession is undone.
    pub const SUPERSEDED: &str = "superseded";
}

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
    /// Short name used in lifecycle reasons.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Hid(error) => hid_error_name(error),
            Self::Link(error) => error.name(),
            Self::Cancelled => "Cancelled",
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

/// Input to [`DeviceMachine::handle`].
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
    /// Pin a wheel ([`DeviceId::AUTOMATIC`] for automatic selection).
    Select {
        /// The wheel.
        device: DeviceId,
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

/// Output of [`DeviceMachine::handle`], to be executed in order.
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
        timeout: Micros,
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
    /// The snapshot changed; read [`DeviceMachine::snapshot`].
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

#[derive(Clone, Debug)]
struct Candidate {
    id: DeviceId,
    device: HidDeviceInfo,
    identity: WheelIdentity,
    ambiguous: bool,
}

#[derive(Clone, Debug)]
struct WheelRecord {
    configuration: ConfigurationId,
    evidence: PhysicalWheelRecord,
}

#[derive(Clone, Debug)]
struct Attachment {
    device: DeviceId,
    path: String,
    attach: AttachId,
    ready: bool,
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum Attempt {
    Calibrating,
    WaitingForPower { retry_after: Micros },
    ModeSwitchCommitted,
    Attached,
}

#[derive(Clone, Debug)]
struct SwitchTarget {
    wheel: DeviceId,
    source: HidDeviceInfo,
    identity: WheelIdentity,
}

#[derive(Clone, Debug)]
struct NativeTarget {
    wheel: DeviceId,
    device: HidDeviceInfo,
    identity: WheelIdentity,
    protocol: ClassicWheelProtocol,
}

#[derive(Clone, Debug)]
enum AfterDetach {
    Scan,
    NoSelection { automatic: bool, count: usize },
    Ambiguous,
    ContinueWith(Candidate),
    Replace(NativeTarget),
    Shutdown,
    Fault,
}

#[derive(Clone, Debug)]
enum Step {
    Scanning,
    Detaching(AfterDetach),
    Calibrating(SwitchTarget),
    Switching(SwitchTarget),
    AwaitingNative {
        target: SwitchTarget,
        started: Micros,
        polling: bool,
    },
    Settling(NativeTarget),
    Attaching(NativeTarget),
}

#[derive(Debug)]
struct Transition {
    supersedable: bool,
    replies: Vec<ReplyId>,
    step: Step,
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum OpKind {
    Enumerate,
    Calibrate,
    ModeSwitch,
    Attach(AttachId),
    Detach,
}

#[derive(Debug)]
struct InFlight {
    id: OpId,
    kind: OpKind,
    detach_reason: Option<String>,
    attach_target: Option<(DeviceId, String)>,
    superseded: bool,
}

#[derive(Default, Debug)]
struct Pending {
    scan: bool,
    selection_detach: bool,
    replies: Vec<ReplyId>,
    fault: Option<AttachId>,
    removals: Vec<(ConfigurationId, ReplyId)>,
}

#[derive(Default, Debug)]
struct Timers {
    debounce: Option<TimerId>,
    power_retry: Option<TimerId>,
    transition: Option<TimerId>,
}

/// The device lifecycle state machine. See the module documentation.
pub struct DeviceMachine {
    options: DeviceOptions,
    resolver: Arc<dyn WheelConfigResolver>,
    diagnostics: Arc<dyn DiagnosticSink>,
    registry: BTreeMap<DeviceId, WheelRecord>,
    settings_by_wheel: HashMap<DeviceId, RuntimeSettings>,
    attempts: HashMap<DeviceId, Attempt>,
    candidates: Vec<Candidate>,
    next_device: u64,
    next_op: u64,
    next_timer: u64,
    next_attach: u64,
    pinned: DeviceId,
    selected: DeviceId,
    state: DeviceLifecycleState,
    reason: String,
    attachment: Option<Attachment>,
    transition: Option<Transition>,
    op: Option<InFlight>,
    pending: Pending,
    timers: Timers,
    shutting_down: bool,
    shutdown_replies: Vec<ReplyId>,
    exited: bool,
    logged_read_only: Vec<(String, u16)>,
    snapshot: DeviceSnapshot,
    out: Vec<DeviceAction>,
}

impl fmt::Debug for DeviceMachine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceMachine")
            .field("state", &self.state)
            .field("reason", &self.reason)
            .field("pinned", &self.pinned)
            .field("selected", &self.selected)
            .field("op", &self.op)
            .field("transition", &self.transition)
            .finish_non_exhaustive()
    }
}

fn frame(command: &LogitechCommand, report_id: u8, length: usize) -> Option<Vec<u8>> {
    format_command(command, report_id, length).ok()
}

impl DeviceMachine {
    /// A machine in state `Absent` / `initial` with automatic selection.
    pub fn new(
        options: DeviceOptions,
        resolver: Arc<dyn WheelConfigResolver>,
        diagnostics: Arc<dyn DiagnosticSink>,
    ) -> Self {
        Self {
            options: options.sanitized(),
            resolver,
            diagnostics,
            registry: BTreeMap::new(),
            settings_by_wheel: HashMap::new(),
            attempts: HashMap::new(),
            candidates: Vec::new(),
            next_device: 1,
            next_op: 1,
            next_timer: 1,
            next_attach: 1,
            pinned: DeviceId::AUTOMATIC,
            selected: DeviceId::AUTOMATIC,
            state: DeviceLifecycleState::Absent,
            reason: reasons::INITIAL.to_owned(),
            attachment: None,
            transition: None,
            op: None,
            pending: Pending::default(),
            timers: Timers::default(),
            shutting_down: false,
            shutdown_replies: Vec::new(),
            exited: false,
            logged_read_only: Vec::new(),
            snapshot: DeviceSnapshot::initial(),
            out: Vec::new(),
        }
    }

    /// The options in use (sanitized).
    pub fn options(&self) -> &DeviceOptions {
        &self.options
    }

    /// The last published snapshot.
    pub fn snapshot(&self) -> &DeviceSnapshot {
        &self.snapshot
    }

    /// A transition (scan, switch, attach, detach) is in progress.
    pub fn transition_active(&self) -> bool {
        self.transition.is_some()
    }

    /// The outstanding operation, if any.
    pub fn outstanding_operation(&self) -> Option<OpId> {
        self.op.as_ref().map(|op| op.id)
    }

    /// Nothing is in progress or queued.
    pub fn is_idle(&self) -> bool {
        self.transition.is_none()
            && self.op.is_none()
            && !self.pending.scan
            && !self.pending.selection_detach
            && self.pending.replies.is_empty()
            && self.pending.fault.is_none()
            && self.pending.removals.is_empty()
    }

    /// [`DeviceAction::Exit`] was emitted.
    pub fn has_exited(&self) -> bool {
        self.exited
    }

    /// The link holds a transport for the current attach (ready or not).
    pub fn has_attachment(&self) -> bool {
        self.attachment.is_some()
    }

    /// Handles one event at `now` and returns the actions to execute, in order.
    pub fn handle(&mut self, now: Micros, event: DeviceEvent) -> Vec<DeviceAction> {
        self.dispatch(now, event);
        self.publish_if_changed();
        std::mem::take(&mut self.out)
    }

    fn dispatch(&mut self, now: Micros, event: DeviceEvent) {
        if self.exited {
            if let DeviceEvent::Shutdown { reply } = event {
                self.reply(reply, ReplyOutcome::ShutdownComplete);
            }
            return;
        }
        match event {
            DeviceEvent::ScanNow => {
                if !self.shutting_down {
                    self.pending.scan = true;
                    self.try_start(now);
                }
            }
            DeviceEvent::Rescan => {
                if !self.shutting_down {
                    self.arm_debounce(now);
                }
            }
            DeviceEvent::Timer(timer) => self.on_timer(now, timer),
            DeviceEvent::Scanned { op, result } => {
                if self.complete(now, op, OpKind::Enumerate) {
                    self.on_scanned(now, result);
                }
            }
            DeviceEvent::CalibrationDone { op, result } => {
                if self.complete(now, op, OpKind::Calibrate) {
                    self.on_calibrated(now, result);
                }
            }
            DeviceEvent::ModeSwitchDone { op, result } => {
                if self.complete(now, op, OpKind::ModeSwitch) {
                    self.on_switched(now, result);
                }
            }
            DeviceEvent::AttachDone { op, result } => self.on_attach_done(now, op, result),
            DeviceEvent::DetachDone { op, settings } => self.on_detach_done(now, op, settings),
            DeviceEvent::OutputFault { attach } => self.on_output_fault(now, attach),
            DeviceEvent::Select { device, reply } => self.on_select(now, device, reply),
            DeviceEvent::SetSettings {
                settings,
                origin,
                reply,
            } => self.on_set_settings(settings, origin, reply),
            DeviceEvent::RemoveConfiguration {
                configuration,
                reply,
            } => self.on_remove_configuration(configuration, reply),
            DeviceEvent::Shutdown { reply } => self.on_shutdown(now, reply),
        }
    }

    // ----- bookkeeping -------------------------------------------------------

    fn set_state(&mut self, state: DeviceLifecycleState, reason: &str) {
        let previous = self.state;
        self.state = state;
        reason.clone_into(&mut self.reason);
        if previous != state {
            let severity = if state == DeviceLifecycleState::Faulted {
                Severity::Error
            } else {
                Severity::Info
            };
            self.diagnostics.record(
                severity,
                "wheel-lifecycle",
                format!("{previous:?} -> {state:?}: {reason}"),
            );
        }
    }

    fn reply(&mut self, reply: ReplyId, outcome: ReplyOutcome) {
        self.out.push(DeviceAction::Reply { reply, outcome });
    }

    fn schedule(&mut self, at: Micros) -> TimerId {
        let timer = TimerId(self.next_timer);
        self.next_timer += 1;
        self.out.push(DeviceAction::Schedule { timer, at });
        timer
    }

    fn cancel_timer(&mut self, timer: Option<TimerId>) {
        if let Some(timer) = timer {
            self.out.push(DeviceAction::CancelTimer { timer });
        }
    }

    fn arm_debounce(&mut self, now: Micros) {
        if self.timers.debounce.is_none() {
            let at = now.saturating_add(self.options.rescan_debounce);
            self.timers.debounce = Some(self.schedule(at));
        }
    }

    fn start_op(&mut self, kind: OpKind, action: impl FnOnce(OpId) -> DeviceAction) -> OpId {
        let id = OpId(self.next_op);
        self.next_op += 1;
        self.op = Some(InFlight {
            id,
            kind,
            detach_reason: None,
            attach_target: None,
            superseded: false,
        });
        self.out.push(action(id));
        id
    }

    /// Takes the outstanding operation if `op` (of `kind`) is it. Returns `true` when the
    /// completion should be routed to the current transition.
    fn complete(&mut self, now: Micros, op: OpId, kind: OpKind) -> bool {
        match &self.op {
            Some(current) if current.id == op && current.kind == kind => {}
            _ => return false,
        }
        let Some(current) = self.op.take() else {
            return false;
        };
        if current.superseded || self.transition.is_none() {
            // The result of a superseded operation is ignored. Only the HID
            // worker is free again, so queued work may start.
            self.try_start(now);
            return false;
        }
        true
    }

    fn mark_not_ready(&mut self) {
        if let Some(attachment) = &mut self.attachment {
            attachment.ready = false;
        }
    }

    fn ready(&self) -> bool {
        self.attachment.as_ref().is_some_and(|a| a.ready)
    }

    fn end_transition(&mut self, now: Micros) {
        if let Some(transition) = self.transition.take() {
            for reply in transition.replies {
                self.reply(reply, ReplyOutcome::Select(SelectResult::Applied));
            }
        }
        self.try_start(now);
    }

    fn fault(&mut self, now: Micros, reason: &str) {
        self.set_state(DeviceLifecycleState::Faulted, reason);
        self.end_transition(now);
    }

    fn step(&mut self, step: Step) {
        if let Some(transition) = &mut self.transition {
            transition.step = step;
        }
    }

    /// Cancels the in-flight transition (selection change or shutdown).
    fn supersede(&mut self) {
        let Some(transition) = self.transition.as_ref() else {
            return;
        };
        if !transition.supersedable {
            return;
        }
        let Some(transition) = self.transition.take() else {
            return;
        };
        for reply in transition.replies {
            self.reply(reply, ReplyOutcome::Select(SelectResult::Applied));
        }
        let timer = self.timers.transition.take();
        self.cancel_timer(timer);
        if let Step::Calibrating(target) = &transition.step
            && self.attempts.get(&target.wheel) == Some(&Attempt::Calibrating)
        {
            // Fix: nothing was sent yet, so a later selection may calibrate
            // again. The legacy manager left the attempt "Calibrating" and
            // suppressed the wheel until it was unplugged.
            self.attempts.remove(&target.wheel);
        }
        if let Some(op) = &mut self.op
            && !op.superseded
        {
            op.superseded = true;
            if op.kind != OpKind::Detach {
                let id = op.id;
                self.out.push(DeviceAction::CancelOperation { op: id });
            }
        }
    }

    // ----- work queue ---------------------------------------------------------

    fn try_start(&mut self, now: Micros) {
        if self.op.is_some() || self.transition.is_some() || self.exited {
            return;
        }
        if !self.shutting_down {
            self.process_removals();
        }
        if self.shutting_down {
            if let Some(attachment) = &self.attachment {
                let attach = attachment.attach;
                self.begin(false, Vec::new());
                self.detach(attach, reasons::SHUTDOWN, AfterDetach::Shutdown);
            } else {
                for reply in std::mem::take(&mut self.shutdown_replies) {
                    self.reply(reply, ReplyOutcome::ShutdownComplete);
                }
                self.exited = true;
                self.out.push(DeviceAction::Exit);
            }
            return;
        }
        if let Some(fault) = self.pending.fault.take()
            && let Some(attachment) = &self.attachment
            && attachment.attach == fault
        {
            self.begin(false, Vec::new());
            self.detach(fault, reasons::OUTPUT_FAULT, AfterDetach::Fault);
            return;
        }
        if self.pending.scan || self.pending.selection_detach || !self.pending.replies.is_empty() {
            let replies = std::mem::take(&mut self.pending.replies);
            let detach = std::mem::take(&mut self.pending.selection_detach);
            self.pending.scan = false;
            self.begin(true, replies);
            match &self.attachment {
                Some(attachment) if detach => {
                    let attach = attachment.attach;
                    self.detach(attach, reasons::SELECTION_CHANGED, AfterDetach::Scan);
                }
                _ => self.start_scan(),
            }
            let _ = now;
        }
    }

    fn begin(&mut self, supersedable: bool, replies: Vec<ReplyId>) {
        self.transition = Some(Transition {
            supersedable,
            replies,
            step: Step::Scanning,
        });
    }

    fn start_scan(&mut self) {
        self.step(Step::Scanning);
        self.start_op(OpKind::Enumerate, |op| DeviceAction::Enumerate { op });
    }

    fn detach(&mut self, attach: AttachId, reason: &str, then: AfterDetach) {
        self.step(Step::Detaching(then));
        let request = DetachRequest {
            attach,
            reason: reason.to_owned(),
            reset_effects: true,
            stop_timeout: self.options.output_ready_timeout.to_duration(),
        };
        self.start_op(OpKind::Detach, |op| DeviceAction::Detach { op, request });
        if let Some(op) = &mut self.op {
            op.detach_reason = Some(reason.to_owned());
        }
    }

    /// Detaches the current attach (if any), then continues with `then`.
    fn detach_then(&mut self, now: Micros, reason: &str, then: AfterDetach) {
        match &self.attachment {
            Some(attachment) => {
                let attach = attachment.attach;
                self.detach(attach, reason, then);
            }
            None => self.after_detach(now, then),
        }
    }

    // ----- timers ---------------------------------------------------------------

    fn on_timer(&mut self, now: Micros, timer: TimerId) {
        if self.timers.debounce == Some(timer) {
            self.timers.debounce = None;
            if !self.shutting_down {
                self.pending.scan = true;
                self.try_start(now);
            }
        } else if self.timers.power_retry == Some(timer) {
            self.timers.power_retry = None;
            let waiting = self
                .attempts
                .values()
                .any(|attempt| matches!(attempt, Attempt::WaitingForPower { .. }));
            if waiting && !self.shutting_down {
                self.pending.scan = true;
                self.try_start(now);
            }
        } else if self.timers.transition == Some(timer) {
            self.timers.transition = None;
            let step = self.transition.as_ref().map(|t| t.step.clone());
            match step {
                Some(Step::AwaitingNative {
                    target,
                    started,
                    polling: false,
                }) => {
                    self.step(Step::AwaitingNative {
                        target,
                        started,
                        polling: true,
                    });
                    self.start_op(OpKind::Enumerate, |op| DeviceAction::Enumerate { op });
                }
                Some(Step::Settling(target)) => {
                    self.detach_then(now, reasons::REPLACE_DEVICE, AfterDetach::Replace(target));
                }
                _ => {}
            }
        }
    }

    // ----- scan -------------------------------------------------------------------

    fn on_scanned(&mut self, now: Micros, result: Result<Vec<HidDeviceInfo>, HidError>) {
        let step = self.transition.as_ref().map(|t| t.step.clone());
        match step {
            Some(Step::Scanning) => match result {
                Ok(devices) => self.evaluate_scan(now, devices),
                Err(error) => {
                    // Fix: the legacy manager let the exception escape and
                    // stopped device management altogether.
                    self.diagnostics.record(
                        Severity::Warning,
                        "wheel-lifecycle",
                        format!("HID enumeration failed: {error}"),
                    );
                    self.end_transition(now);
                }
            },
            Some(Step::AwaitingNative {
                target, started, ..
            }) => self.on_native_poll(now, target, started, result),
            _ => self.end_transition(now),
        }
    }

    fn log_read_only(&mut self, devices: &[HidDeviceInfo]) {
        self.logged_read_only.retain(|(path, version)| {
            devices
                .iter()
                .any(|d| d.version == *version && eq_ignore_case(&d.path, path))
        });
        for device in devices {
            if device.product_id != COMPATIBILITY_PRODUCT_ID
                || try_identify(device.vendor_id, device.product_id, device.version).is_some()
            {
                continue;
            }
            let seen = self.logged_read_only.iter().any(|(path, version)| {
                *version == device.version && eq_ignore_case(path, &device.path)
            });
            if !seen {
                self.logged_read_only
                    .push((device.path.clone(), device.version));
                self.diagnostics.record(
                    Severity::Warning,
                    "wheel-identity",
                    format!(
                        "Read-only presentation {:04X} revision {:04X}: unknown-c294-revision",
                        device.product_id, device.version
                    ),
                );
            }
        }
    }

    fn evaluate_scan(&mut self, now: Micros, devices: Vec<HidDeviceInfo>) {
        let logitech: Vec<HidDeviceInfo> = devices
            .into_iter()
            .filter(|d| d.vendor_id == LOGITECH_VENDOR_ID && d.is_joystick())
            .collect();
        self.log_read_only(&logitech);
        self.candidates = self.create_candidates(logitech);
        let present: Vec<DeviceId> = self.candidates.iter().map(|c| c.id).collect();
        self.attempts.retain(|id, _| present.contains(id));
        let automatic = self.pinned.is_automatic();
        let count = self.candidates.len();
        let selected = if automatic {
            (count == 1).then(|| self.candidates[0].clone())
        } else {
            self.candidates
                .iter()
                .find(|c| c.id == self.pinned)
                .cloned()
        };
        match selected {
            None => {
                self.selected = self.pinned;
                let reason = if count > 1 && automatic {
                    reasons::SELECTION_REQUIRED
                } else if !automatic {
                    reasons::SELECTED_DEVICE_ABSENT
                } else {
                    reasons::DEVICE_ABSENT
                };
                self.detach_then(now, reason, AfterDetach::NoSelection { automatic, count });
            }
            Some(candidate) if candidate.ambiguous => {
                self.detach_then(
                    now,
                    reasons::AMBIGUOUS_PHYSICAL_CORRELATION,
                    AfterDetach::Ambiguous,
                );
            }
            Some(candidate) => {
                self.selected = candidate.id;
                let other = self
                    .attachment
                    .as_ref()
                    .is_some_and(|a| a.device != candidate.id);
                if other {
                    self.detach_then(
                        now,
                        reasons::SELECTION_CHANGED,
                        AfterDetach::ContinueWith(candidate),
                    );
                } else {
                    self.proceed(now, candidate);
                }
            }
        }
    }

    fn create_candidates(&mut self, devices: Vec<HidDeviceInfo>) -> Vec<Candidate> {
        let mut seen: Vec<&str> = Vec::new();
        let mut presentations = Vec::new();
        for device in &devices {
            if seen.iter().any(|path| eq_ignore_case(path, &device.path)) {
                continue;
            }
            seen.push(&device.path);
            if let Some(identity) =
                try_identify(device.vendor_id, device.product_id, device.version)
            {
                presentations.push(Presentation {
                    device: device.clone(),
                    identity,
                });
            }
        }
        let attached_path = self.attachment.as_ref().map(|a| a.path.clone());
        let mut discovered: Vec<Candidate> = Vec::new();
        for group in group_presentations(presentations) {
            let Some(first) = group.first() else {
                continue;
            };
            let matches: Vec<DeviceId> = self
                .registry
                .iter()
                .filter(|(_, record)| group.iter().any(|p| record.evidence.matches(p)))
                .map(|(id, _)| *id)
                .collect();
            let registry_ambiguous = matches.len() > 1;
            let mut ambiguous = registry_ambiguous
                || matches.iter().any(|id| {
                    self.registry
                        .get(id)
                        .is_some_and(|r| r.evidence.has_configuration_conflict)
                });
            let id = match matches.first() {
                Some(id) => *id,
                None => {
                    let id = DeviceId(self.next_device);
                    self.next_device += 1;
                    let definition = first.identity.definition;
                    let resolution = self.resolver.resolve(&WheelIdentityRequest {
                        model: definition.model,
                        revision: first.device.version,
                        display_name: definition.display_name,
                        aliases: persistent_aliases(&group),
                    });
                    self.registry.insert(
                        id,
                        WheelRecord {
                            configuration: resolution.configuration,
                            evidence: PhysicalWheelRecord::new(
                                definition.model,
                                first.device.version,
                                resolution.conflict,
                            ),
                        },
                    );
                    ambiguous |= resolution.conflict;
                    id
                }
            };
            if !registry_ambiguous
                && (matches.is_empty() || !ambiguous)
                && let Some(record) = self.registry.get_mut(&id)
            {
                for presentation in &group {
                    record.evidence.absorb(&presentation.device);
                }
            }
            let (representative, endpoint_ambiguous) =
                select_representative(&group, attached_path.as_deref());
            if let Some(existing) = discovered.iter_mut().find(|c| c.id == id) {
                // Fix: two groups that match the same record are one wheel
                // with contradicting evidence. The legacy manager listed the
                // same device ID twice; here it is listed once, read-only.
                existing.ambiguous = true;
                continue;
            }
            discovered.push(Candidate {
                id,
                device: representative.device.clone(),
                identity: representative.identity,
                ambiguous: ambiguous || endpoint_ambiguous,
            });
        }
        discovered.sort_by_key(|c| c.id);
        discovered.truncate(MAXIMUM_CANDIDATES);
        discovered
    }

    fn after_detach(&mut self, now: Micros, then: AfterDetach) {
        match then {
            AfterDetach::Scan => self.start_scan(),
            AfterDetach::NoSelection { automatic, count } => {
                if count == 0 || !automatic {
                    if count == 0 {
                        self.attempts.clear();
                    }
                    let reason = if automatic {
                        reasons::NO_SUPPORTED_WHEEL
                    } else {
                        reasons::SELECTED_DEVICE_ABSENT
                    };
                    self.set_state(DeviceLifecycleState::Absent, reason);
                } else {
                    self.set_state(DeviceLifecycleState::Observed, reasons::SELECTION_REQUIRED);
                }
                self.end_transition(now);
            }
            AfterDetach::Ambiguous => {
                self.set_state(
                    DeviceLifecycleState::Observed,
                    reasons::AMBIGUOUS_PHYSICAL_CORRELATION,
                );
                self.end_transition(now);
            }
            AfterDetach::ContinueWith(candidate) => self.proceed(now, candidate),
            AfterDetach::Replace(target) => self.open_native(now, target),
            AfterDetach::Shutdown => self.end_transition(now),
            AfterDetach::Fault => {
                self.set_state(DeviceLifecycleState::Faulted, reasons::OUTPUT_FAULT);
                self.arm_debounce(now);
                self.end_transition(now);
            }
        }
    }

    fn proceed(&mut self, now: Micros, candidate: Candidate) {
        if candidate.identity.is_preferred_mode() {
            let same = self
                .attachment
                .as_ref()
                .is_some_and(|a| a.ready && eq_ignore_case(&a.path, &candidate.device.path));
            if same {
                self.end_transition(now);
                return;
            }
            self.attach_native(
                now,
                candidate.wheel_target(),
                reasons::ALREADY_PREFERRED,
                false,
            );
            return;
        }
        self.set_state(
            DeviceLifecycleState::Observed,
            reasons::COMPATIBILITY_DEVICE_OBSERVED,
        );
        self.set_state(
            DeviceLifecycleState::Identified,
            reasons::REVISION_IDENTIFIED,
        );
        let suppressed = match self.attempts.get(&candidate.id) {
            Some(Attempt::ModeSwitchCommitted | Attempt::Calibrating | Attempt::Attached) => true,
            Some(Attempt::WaitingForPower { retry_after }) => now < *retry_after,
            None => false,
        };
        if suppressed {
            self.end_transition(now);
            return;
        }
        self.attempts.insert(candidate.id, Attempt::Calibrating);
        let target = SwitchTarget {
            wheel: candidate.id,
            source: candidate.device,
            identity: candidate.identity,
        };
        if usize::from(target.source.output_report_len)
            != target.identity.presentation.report_layout.output_report_len
        {
            self.fault(now, reasons::UNEXPECTED_PRESENTATION_LENGTH);
            return;
        }
        self.set_state(
            DeviceLifecycleState::Calibrating,
            reasons::WAITING_FOR_CALIBRATION,
        );
        let device = target.source.clone();
        let timeout = self.options.calibration_timeout;
        self.step(Step::Calibrating(target));
        self.start_op(OpKind::Calibrate, |op| DeviceAction::Calibrate {
            op,
            device,
            timeout,
        });
    }

    fn on_calibrated(
        &mut self,
        now: Micros,
        result: Result<SteeringCalibrationObservation, HidError>,
    ) {
        let Some(Step::Calibrating(target)) = self.transition.as_ref().map(|t| t.step.clone())
        else {
            self.end_transition(now);
            return;
        };
        match result {
            Ok(_) => {
                let length = usize::from(target.source.output_report_len);
                let steps: Option<Vec<SwitchReport>> = target
                    .identity
                    .definition
                    .preferred_mode_switch
                    .steps
                    .iter()
                    .map(|step| {
                        frame(&step.command, step.report_id, length).map(|report| SwitchReport {
                            report,
                            detach_expected: step.detach_expected,
                        })
                    })
                    .collect();
                let Some(steps) = steps else {
                    self.fault(now, reasons::UNEXPECTED_PRESENTATION_LENGTH);
                    return;
                };
                self.set_state(
                    DeviceLifecycleState::Switching,
                    reasons::SENDING_MODE_SWITCH,
                );
                // Committed before anything is sent: never a second switch for this attempt.
                self.attempts
                    .insert(target.wheel, Attempt::ModeSwitchCommitted);
                let device = target.source.clone();
                self.step(Step::Switching(target));
                self.start_op(OpKind::ModeSwitch, |op| DeviceAction::ModeSwitch {
                    op,
                    device,
                    steps,
                });
            }
            Err(HidError::Timeout) => {
                let delay = Micros(self.options.power_retry_delay.0.max(1_000));
                let retry_after = now.saturating_add(delay);
                self.attempts
                    .insert(target.wheel, Attempt::WaitingForPower { retry_after });
                self.set_state(
                    DeviceLifecycleState::WaitingForPower,
                    reasons::WAITING_FOR_POWER,
                );
                let old = self.timers.power_retry.take();
                self.cancel_timer(old);
                self.timers.power_retry = Some(self.schedule(retry_after));
                self.end_transition(now);
            }
            Err(error) => {
                self.attempts
                    .insert(target.wheel, Attempt::ModeSwitchCommitted);
                let reason = format!(
                    "{}{}",
                    reasons::CALIBRATION_FAILED_PREFIX,
                    hid_error_name(&error)
                );
                self.fault(now, &reason);
            }
        }
    }

    fn on_switched(&mut self, now: Micros, result: Result<(), OperationError>) {
        let Some(Step::Switching(target)) = self.transition.as_ref().map(|t| t.step.clone()) else {
            self.end_transition(now);
            return;
        };
        match result {
            Ok(()) => {
                let reason = format!(
                    "waiting-for-{:04X}",
                    target.identity.definition.preferred_product_id()
                );
                self.set_state(DeviceLifecycleState::AwaitingNativeMode, &reason);
                self.step(Step::AwaitingNative {
                    target,
                    started: now,
                    polling: false,
                });
                let at = now.saturating_add(self.options.native_mode_poll_interval);
                self.timers.transition = Some(self.schedule(at));
            }
            Err(error) => {
                // Fix: the legacy manager let a non-tolerated error escape and
                // stopped device management. The attempt stays committed.
                let reason = format!("{}{}", reasons::MODE_SWITCH_FAILED_PREFIX, error.name());
                self.fault(now, &reason);
            }
        }
    }

    fn on_native_poll(
        &mut self,
        now: Micros,
        target: SwitchTarget,
        started: Micros,
        result: Result<Vec<HidDeviceInfo>, HidError>,
    ) {
        let definition = target.identity.definition;
        let devices = match result {
            Ok(devices) => devices,
            Err(error) => {
                self.diagnostics.record(
                    Severity::Warning,
                    "wheel-lifecycle",
                    format!("HID enumeration failed while waiting for native mode: {error}"),
                );
                Vec::new()
            }
        };
        let matches: Vec<HidDeviceInfo> = devices
            .into_iter()
            .filter(|d| {
                is_preferred_presentation_of(d, definition) && correlates(&target.source, d)
            })
            .collect();
        match matches.as_slice() {
            [native] => {
                if let Some(record) = self.registry.get_mut(&target.wheel) {
                    record.evidence.absorb(native);
                }
                let identity = WheelIdentity {
                    definition,
                    presentation: definition.preferred_presentation(),
                    vendor_id: native.vendor_id,
                    version_number: native.version,
                };
                let method = correlation_method(&target.source, native);
                let native_target = PartialTarget {
                    wheel: target.wheel,
                    device: native.clone(),
                    identity,
                };
                self.attach_native(now, native_target, method, true);
            }
            [] => {
                if now.saturating_since(started) >= self.options.native_mode_timeout {
                    self.fault(now, reasons::NATIVE_MODE_TIMEOUT);
                } else {
                    self.step(Step::AwaitingNative {
                        target,
                        started,
                        polling: false,
                    });
                    let at = now.saturating_add(self.options.native_mode_poll_interval);
                    self.timers.transition = Some(self.schedule(at));
                }
            }
            _ => self.fault(now, reasons::AMBIGUOUS_NATIVE),
        }
    }

    fn attach_native(&mut self, now: Micros, target: PartialTarget, reason: &str, settle: bool) {
        self.mark_not_ready();
        self.set_state(DeviceLifecycleState::NativeModeReady, reason);
        let Ok(protocol) = ClassicWheelProtocol::new(target.identity.definition) else {
            self.fault(now, reasons::UNEXPECTED_NATIVE_LENGTH);
            return;
        };
        let length = usize::from(target.device.output_report_len);
        if length != protocol.report_len()
            || length != target.identity.presentation.report_layout.output_report_len
        {
            self.fault(now, reasons::UNEXPECTED_NATIVE_LENGTH);
            return;
        }
        let native = NativeTarget {
            wheel: target.wheel,
            device: target.device,
            identity: target.identity,
            protocol,
        };
        if settle && self.options.native_mode_settle_delay > Micros::ZERO {
            self.step(Step::Settling(native));
            let at = now.saturating_add(self.options.native_mode_settle_delay);
            self.timers.transition = Some(self.schedule(at));
        } else {
            self.detach_then(now, reasons::REPLACE_DEVICE, AfterDetach::Replace(native));
        }
    }

    fn remembered_settings(
        &mut self,
        wheel: DeviceId,
        definition: &WheelDefinition,
    ) -> RuntimeSettings {
        if let Some(settings) = self.settings_by_wheel.get(&wheel) {
            return *settings;
        }
        let settings = match self.registry.get(&wheel) {
            Some(record) => self.resolver.default_settings(
                record.configuration,
                definition.model,
                definition.display_name,
            ),
            None => RuntimeSettings::DEFAULT,
        };
        self.settings_by_wheel.insert(wheel, settings);
        settings
    }

    fn open_native(&mut self, now: Micros, target: NativeTarget) {
        let definition = target.identity.definition;
        let settings = self.remembered_settings(target.wheel, definition);
        let protocol = target.protocol;
        let Ok(range) = protocol.range(settings.range_degrees) else {
            self.fault(now, reasons::REMEMBERED_RANGE_UNSUPPORTED);
            return;
        };
        let report_id = protocol.report_id();
        let length = protocol.report_len();
        let mut commands = vec![protocol.stop_all(), protocol.disable_autocenter()];
        commands.extend(range.as_slice().iter().copied());
        commands.push(protocol.autocenter_parameters(settings.idle_autocenter));
        let init_reports: Option<Vec<Vec<u8>>> = commands
            .iter()
            .map(|command| frame(command, report_id, length))
            .collect();
        let Some(init_reports) = init_reports else {
            self.fault(now, reasons::UNEXPECTED_NATIVE_LENGTH);
            return;
        };
        let attach = AttachId(self.next_attach);
        self.next_attach += 1;
        let device = target.device.clone();
        let path = target.device.path.clone();
        let wheel = target.wheel;
        self.step(Step::Attaching(target));
        self.start_op(OpKind::Attach(attach), |op| {
            DeviceAction::OpenAndInitialize {
                op,
                attach,
                device,
                definition,
                settings,
                init_reports,
            }
        });
        if let Some(op) = &mut self.op {
            op.attach_target = Some((wheel, path));
        }
    }

    fn on_attach_done(&mut self, now: Micros, op: OpId, result: Result<(), OperationError>) {
        let Some(current) = self.op.as_ref() else {
            return;
        };
        if current.id != op || !matches!(current.kind, OpKind::Attach(_)) {
            return;
        }
        let Some(current) = self.op.take() else {
            return;
        };
        let OpKind::Attach(attach) = current.kind else {
            return;
        };
        let routed = !current.superseded && self.transition.is_some();
        if !routed {
            if result.is_ok()
                && let Some((wheel, path)) = current.attach_target
            {
                // The link owns a transport nobody wants any more; record it
                // (not ready) so that the next transition detaches it.
                self.attachment = Some(Attachment {
                    device: wheel,
                    path,
                    attach,
                    ready: false,
                });
                if self.transition.is_none() && !self.shutting_down {
                    self.pending.scan = true;
                }
            }
            self.try_start(now);
            return;
        }
        let Some(Step::Attaching(target)) = self.transition.as_ref().map(|t| t.step.clone()) else {
            self.end_transition(now);
            return;
        };
        match result {
            Ok(()) => {
                let candidate = Candidate {
                    id: target.wheel,
                    device: target.device.clone(),
                    identity: target.identity,
                    ambiguous: false,
                };
                if let Some(existing) = self.candidates.iter_mut().find(|c| c.id == target.wheel) {
                    *existing = candidate;
                }
                self.attachment = Some(Attachment {
                    device: target.wheel,
                    path: target.device.path.clone(),
                    attach,
                    ready: true,
                });
                self.set_state(DeviceLifecycleState::Attached, reasons::OUTPUT_READY);
                self.attempts.insert(target.wheel, Attempt::Attached);
                self.end_transition(now);
            }
            Err(error) => {
                let reason = format!("{}{}", reasons::ATTACH_FAILED_PREFIX, error.name());
                self.fault(now, &reason);
            }
        }
    }

    fn on_detach_done(&mut self, now: Micros, op: OpId, settings: Option<RuntimeSettings>) {
        let Some(current) = self.op.as_ref() else {
            return;
        };
        if current.id != op || current.kind != OpKind::Detach {
            return;
        }
        let Some(current) = self.op.take() else {
            return;
        };
        if let Some(attachment) = self.attachment.take()
            && let Some(settings) = settings
        {
            self.settings_by_wheel.insert(attachment.device, settings);
        }
        if let Some(reason) = &current.detach_reason {
            let state = self.state;
            self.set_state(state, reason);
        }
        if current.superseded || self.transition.is_none() {
            self.try_start(now);
            return;
        }
        match self.transition.as_ref().map(|t| t.step.clone()) {
            Some(Step::Detaching(then)) => self.after_detach(now, then),
            _ => self.end_transition(now),
        }
    }

    fn on_output_fault(&mut self, now: Micros, attach: AttachId) {
        match &mut self.attachment {
            Some(attachment) if attachment.attach == attach => {
                attachment.ready = false;
                self.pending.fault = Some(attach);
                self.try_start(now);
            }
            _ => {
                // A late fault of a replaced transport. The legacy manager
                // still rescanned after the debounce.
                if !self.shutting_down {
                    self.arm_debounce(now);
                }
            }
        }
    }

    fn on_select(&mut self, now: Micros, device: DeviceId, reply: ReplyId) {
        if self.shutting_down {
            self.reply(reply, ReplyOutcome::Select(SelectResult::ShutDown));
            return;
        }
        if !device.is_automatic() && !self.candidates.iter().any(|c| c.id == device) {
            self.reply(reply, ReplyOutcome::Select(SelectResult::UnknownDevice));
            return;
        }
        let changes = self.pinned != device || !device.is_automatic() && self.selected != device;
        self.pinned = device;
        if changes {
            self.mark_not_ready();
            self.supersede();
            self.pending.selection_detach = true;
        }
        self.pending.replies.push(reply);
        self.try_start(now);
    }

    fn on_set_settings(
        &mut self,
        settings: RuntimeSettings,
        origin: SettingsOrigin,
        reply: ReplyId,
    ) {
        if self.shutting_down {
            self.reply(
                reply,
                ReplyOutcome::Settings(Err(ResultCode::DeviceNotReady)),
            );
            return;
        }
        if validate_runtime_settings(&settings).is_err() {
            self.reply(
                reply,
                ReplyOutcome::Settings(Err(ResultCode::InvalidArgument)),
            );
            return;
        }
        let selected = self.candidates.iter().find(|c| c.id == self.selected);
        if let Some(candidate) = selected {
            let definition = candidate.identity.definition;
            if !definition.steering_range.supports(settings.range_degrees) {
                self.reply(
                    reply,
                    ReplyOutcome::Settings(Err(ResultCode::InvalidArgument)),
                );
                return;
            }
            if origin == SettingsOrigin::Wheel {
                self.settings_by_wheel.insert(candidate.id, settings);
            }
        }
        self.out
            .push(DeviceAction::ApplySettings { settings, reply });
    }

    fn on_remove_configuration(&mut self, configuration: ConfigurationId, reply: ReplyId) {
        if self.shutting_down {
            self.reply(
                reply,
                ReplyOutcome::Removal(Err(ResultCode::InvalidArgument)),
            );
            return;
        }
        // Queued behind a running transition (for example the detach of the
        // wheel that just left) and decided once it has ended, so the answer
        // does not depend on when the caller asked.
        self.pending.removals.push((configuration, reply));
        if self.op.is_none() && self.transition.is_none() {
            self.process_removals();
        }
    }

    fn process_removals(&mut self) {
        for (configuration, reply) in std::mem::take(&mut self.pending.removals) {
            self.remove_configuration(configuration, reply);
        }
    }

    fn remove_configuration(&mut self, configuration: ConfigurationId, reply: ReplyId) {
        let refuse = ReplyOutcome::Removal(Err(ResultCode::InvalidArgument));
        let ids: Vec<DeviceId> = self
            .registry
            .iter()
            .filter(|(_, record)| record.configuration == configuration)
            .map(|(id, _)| *id)
            .collect();
        let in_use = self.candidates.iter().any(|c| ids.contains(&c.id))
            || self
                .attachment
                .as_ref()
                .is_some_and(|a| ids.contains(&a.device));
        if in_use || !self.resolver.remove_configuration(configuration) {
            self.reply(reply, refuse);
            return;
        }
        for id in ids {
            self.registry.remove(&id);
            self.settings_by_wheel.remove(&id);
            self.attempts.remove(&id);
            if self.pinned == id {
                self.pinned = DeviceId::AUTOMATIC;
            }
            if self.selected == id {
                self.selected = DeviceId::AUTOMATIC;
            }
        }
        self.reply(reply, ReplyOutcome::Removal(Ok(())));
    }

    fn on_shutdown(&mut self, now: Micros, reply: ReplyId) {
        self.shutdown_replies.push(reply);
        if self.shutting_down {
            return;
        }
        self.shutting_down = true;
        self.mark_not_ready();
        self.supersede();
        let timers = [
            self.timers.debounce.take(),
            self.timers.power_retry.take(),
            self.timers.transition.take(),
        ];
        for timer in timers {
            self.cancel_timer(timer);
        }
        for pending in std::mem::take(&mut self.pending.replies) {
            self.reply(pending, ReplyOutcome::Select(SelectResult::ShutDown));
        }
        for (_, reply) in std::mem::take(&mut self.pending.removals) {
            self.reply(
                reply,
                ReplyOutcome::Removal(Err(ResultCode::InvalidArgument)),
            );
        }
        self.pending = Pending::default();
        self.try_start(now);
    }

    // ----- snapshot -----------------------------------------------------------------

    fn build_snapshot(&self) -> DeviceSnapshot {
        let ready = self.ready();
        let candidates = self
            .candidates
            .iter()
            .map(|c| {
                let selected = c.id == self.selected;
                let definition = c.identity.definition;
                WheelCandidate {
                    device_id: c.id,
                    configuration_id: self
                        .registry
                        .get(&c.id)
                        .map_or(ConfigurationId(uuid::Uuid::nil()), |r| r.configuration),
                    definition,
                    model: definition.model,
                    display_name: definition.display_name,
                    vendor_id: c.device.vendor_id,
                    version_number: c.device.version,
                    presented_product_id: c.device.product_id,
                    device_path: c.device.path.clone(),
                    lifecycle_state: if selected {
                        self.state
                    } else {
                        DeviceLifecycleState::Observed
                    },
                    lifecycle_reason: if selected {
                        self.reason.clone()
                    } else {
                        "observed".to_owned()
                    },
                    is_selected: selected,
                    is_ready: selected && ready,
                    has_identity_conflict: c.ambiguous,
                    minimum_range_degrees: definition.minimum_range_degrees(),
                    maximum_range_degrees: definition.maximum_range_degrees(),
                    discrete_ranges: definition.steering_range.discrete_degrees,
                    driver: c.device.driver.clone(),
                    input_report_len: c.device.input_report_len,
                    output_report_len: c.device.output_report_len,
                    feature_report_len: c.device.feature_report_len,
                }
            })
            .collect();
        DeviceSnapshot {
            revision: self.snapshot.revision,
            lifecycle_state: self.state,
            lifecycle_reason: self.reason.clone(),
            automatic_selection: self.pinned.is_automatic(),
            selected_device: self.selected,
            ready,
            attached_device_path: self.attachment.as_ref().map(|a| a.path.clone()),
            candidates,
        }
    }

    fn publish_if_changed(&mut self) {
        let mut next = self.build_snapshot();
        if !next.same_content(&self.snapshot) {
            next.revision = self.snapshot.revision + 1;
            self.snapshot = next;
            // The snapshot must be visible before any requester is answered:
            // a caller woken by its reply reads the snapshot next.
            let first_reply = self
                .out
                .iter()
                .position(|action| {
                    matches!(
                        action,
                        DeviceAction::Reply { .. } | DeviceAction::ApplySettings { .. }
                    )
                })
                .unwrap_or(self.out.len());
            self.out.insert(first_reply, DeviceAction::Publish);
        }
    }
}

/// A native presentation before its protocol was checked.
struct PartialTarget {
    wheel: DeviceId,
    device: HidDeviceInfo,
    identity: WheelIdentity,
}

impl Candidate {
    fn wheel_target(&self) -> PartialTarget {
        PartialTarget {
            wheel: self.id,
            device: self.device.clone(),
            identity: self.identity,
        }
    }
}
