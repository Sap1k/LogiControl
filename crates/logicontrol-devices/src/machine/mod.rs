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
//! | `Faulted` (see [`LifecycleReason`]) | any failure | next scan / selection |
//!
//! Timers: rescan debounce, power retry, native-mode poll, native-mode settle.
//!
//! # Modules
//!
//! `events` holds the public vocabulary and `state` the private state
//! types. This module owns the bookkeeping, the work queue and the timers;
//! `scan` evaluates enumerations and the candidate registry, `switch`
//! calibrates, switches and polls for the native presentation, `attach`
//! opens and detaches it, `requests` handles selection, settings, removals
//! and shutdown, and `publish` builds the snapshot.

mod attach;
mod events;
mod publish;
mod requests;
mod scan;
mod state;
mod switch;

pub use events::{
    DeviceAction, DeviceEvent, OpId, OperationError, ReplyId, ReplyOutcome, SelectResult,
    SettingsOrigin, SwitchReport, TimerId,
};

use crate::link::{AttachId, DetachRequest, WheelConfigResolver};
use crate::options::DeviceOptions;
use crate::snapshot::DeviceSnapshot;
use logicontrol_common::{DeviceId, DiagnosticSink, Micros, Severity};
use logicontrol_hid::report::format_command;
use logicontrol_protocol::{
    DeviceLifecycleState, LifecycleReason, LogitechCommand, RuntimeSettings,
};
use state::{
    AfterDetach, Attachment, Attempt, Candidate, InFlight, OpKind, Pending, Run, Step, Timers,
    Transition, WheelRecord,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::num::NonZeroU64;
use std::sync::Arc;

/// The device lifecycle state machine. See the module documentation.
pub struct DeviceMachine {
    options: DeviceOptions,
    resolver: Arc<dyn WheelConfigResolver>,
    diagnostics: Arc<dyn DiagnosticSink>,
    /// Every physical wheel seen since start, present or not.
    registry: BTreeMap<DeviceId, WheelRecord>,
    /// The settings each wheel re-attaches with.
    settings_by_wheel: HashMap<DeviceId, RuntimeSettings>,
    attempts: HashMap<DeviceId, Attempt>,
    /// The present wheels, ordered by ID.
    candidates: Vec<Candidate>,
    next_device: NonZeroU64,
    next_op: u64,
    next_timer: u64,
    next_attach: u64,
    /// The wheel the user selected; `None` for automatic selection.
    pinned: Option<DeviceId>,
    /// The wheel in use (or, when pinned, the pinned one even while absent).
    selected: Option<DeviceId>,
    state: DeviceLifecycleState,
    reason: LifecycleReason,
    attachment: Option<Attachment>,
    transition: Option<Transition>,
    op: Option<InFlight>,
    pending: Pending,
    timers: Timers,
    run: Run,
    /// Unknown compatibility revisions already logged (upper-cased path and revision).
    logged_read_only: HashSet<(String, u16)>,
    snapshot: DeviceSnapshot,
    /// The actions of the event being handled, in order.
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

/// `command` framed to an output report of `length` bytes; `None` when it
/// does not fit.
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
            next_device: NonZeroU64::MIN,
            next_op: 1,
            next_timer: 1,
            next_attach: 1,
            pinned: None,
            selected: None,
            state: DeviceLifecycleState::Absent,
            reason: LifecycleReason::Initial,
            attachment: None,
            transition: None,
            op: None,
            pending: Pending::default(),
            timers: Timers::default(),
            run: Run::Running,
            logged_read_only: HashSet::new(),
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
        self.transition.is_none() && self.op.is_none() && self.pending.is_empty()
    }

    /// [`DeviceAction::Exit`] was emitted.
    pub fn has_exited(&self) -> bool {
        matches!(self.run, Run::Exited)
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
        if self.has_exited() && !matches!(event, DeviceEvent::Shutdown { .. }) {
            return;
        }
        match event {
            DeviceEvent::ScanNow => {
                if !self.shutting_down() {
                    self.pending.scan = true;
                    self.try_start();
                }
            }
            DeviceEvent::Rescan => {
                if !self.shutting_down() {
                    self.arm_debounce(now);
                }
            }
            DeviceEvent::Timer(timer) => self.on_timer(now, timer),
            DeviceEvent::Scanned { op, result } => {
                if self.complete(op, OpKind::Enumerate) {
                    self.on_scanned(now, result);
                }
            }
            DeviceEvent::CalibrationDone { op, result } => {
                if self.complete(op, OpKind::Calibrate) {
                    self.on_calibrated(now, result);
                }
            }
            DeviceEvent::ModeSwitchDone { op, result } => {
                if self.complete(op, OpKind::ModeSwitch) {
                    self.on_switched(now, result);
                }
            }
            DeviceEvent::AttachDone { op, result } => self.on_attach_done(op, result),
            DeviceEvent::DetachDone { op, settings } => self.on_detach_done(now, op, settings),
            DeviceEvent::OutputFault { attach } => self.on_output_fault(now, attach),
            DeviceEvent::Select { device, reply } => self.on_select(device, reply),
            DeviceEvent::SetSettings {
                settings,
                origin,
                reply,
            } => self.on_set_settings(settings, origin, reply),
            DeviceEvent::RemoveConfiguration {
                configuration,
                reply,
            } => self.on_remove_configuration(configuration, reply),
            DeviceEvent::Shutdown { reply } => self.on_shutdown(reply),
        }
    }

    // ----- bookkeeping -------------------------------------------------------

    fn shutting_down(&self) -> bool {
        !matches!(self.run, Run::Running)
    }

    fn set_state(&mut self, state: DeviceLifecycleState, reason: LifecycleReason) {
        let previous = self.state;
        self.state = state;
        self.reason = reason;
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
            let at = now + self.options.rescan_debounce;
            self.timers.debounce = Some(self.schedule(at));
        }
    }

    fn start_op(&mut self, kind: OpKind, action: impl FnOnce(OpId) -> DeviceAction) {
        let id = OpId(self.next_op);
        self.next_op += 1;
        self.op = Some(InFlight {
            id,
            kind,
            superseded: false,
        });
        self.out.push(action(id));
    }

    /// Takes the outstanding operation if `op` (of `kind`) is it. Returns `true` when the
    /// completion should be routed to the current transition.
    fn complete(&mut self, op: OpId, kind: OpKind) -> bool {
        let Some(current) = self
            .op
            .take_if(|current| current.id == op && current.kind == kind)
        else {
            return false;
        };
        if current.superseded || self.transition.is_none() {
            // The result of a superseded operation is ignored. Only the HID
            // worker is free again, so queued work may start.
            self.try_start();
            return false;
        }
        true
    }

    /// Moves the step out of the running transition so that a handler can
    /// consume it. The handler then installs the next step with
    /// [`step`](Self::step), puts this one back, or ends the transition;
    /// meanwhile the transition holds `Step::Scanning`, which nothing reads.
    fn take_step(&mut self) -> Option<Step> {
        self.transition
            .as_mut()
            .map(|transition| std::mem::replace(&mut transition.step, Step::Scanning))
    }

    fn step(&mut self, step: Step) {
        if let Some(transition) = &mut self.transition {
            transition.step = step;
        }
    }

    fn mark_not_ready(&mut self) {
        if let Some(attachment) = &mut self.attachment {
            attachment.ready = false;
        }
    }

    fn ready(&self) -> bool {
        self.attachment.as_ref().is_some_and(|a| a.ready)
    }

    fn end_transition(&mut self) {
        if let Some(transition) = self.transition.take() {
            for reply in transition.replies {
                self.reply(reply, ReplyOutcome::Select(SelectResult::Applied));
            }
        }
        self.try_start();
    }

    fn fault(&mut self, reason: LifecycleReason) {
        self.set_state(DeviceLifecycleState::Faulted, reason);
        self.end_transition();
    }

    /// Cancels the in-flight transition (selection change or shutdown).
    fn supersede(&mut self) {
        let Some(transition) = self
            .transition
            .take_if(|transition| transition.supersedable)
        else {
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
            // Nothing was sent yet, so a later selection may calibrate again.
            // (The legacy manager left the attempt `Calibrating` and so
            // ignored the wheel until it was unplugged.)
            self.attempts.remove(&target.wheel);
        }
        if let Some(op) = &mut self.op
            && !op.superseded
        {
            op.superseded = true;
            if !matches!(op.kind, OpKind::Detach { .. }) {
                let id = op.id;
                self.out.push(DeviceAction::CancelOperation { op: id });
            }
        }
    }

    // ----- work queue ---------------------------------------------------------

    /// Starts queued work when nothing runs: the shutdown detach and exit,
    /// a pending fault detach, or a scan (after a selection detach).
    fn try_start(&mut self) {
        if self.op.is_some() || self.transition.is_some() {
            return;
        }
        match &mut self.run {
            Run::Running => self.start_pending(),
            Run::ShuttingDown { replies } => match &self.attachment {
                Some(attachment) => {
                    let attach = attachment.attach;
                    self.begin(false, Vec::new());
                    self.detach(attach, LifecycleReason::Shutdown, AfterDetach::Shutdown);
                }
                None => {
                    let replies = std::mem::take(replies);
                    self.run = Run::Exited;
                    for reply in replies {
                        self.reply(reply, ReplyOutcome::ShutdownComplete);
                    }
                    self.out.push(DeviceAction::Exit);
                }
            },
            Run::Exited => {}
        }
    }

    fn start_pending(&mut self) {
        self.process_removals();
        if let Some(fault) = self.pending.fault.take()
            && self.attachment.as_ref().is_some_and(|a| a.attach == fault)
        {
            self.begin(false, Vec::new());
            self.detach(fault, LifecycleReason::OutputFault, AfterDetach::Fault);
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
                    self.detach(attach, LifecycleReason::SelectionChanged, AfterDetach::Scan);
                }
                _ => self.start_scan(),
            }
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

    fn detach(&mut self, attach: AttachId, reason: LifecycleReason, then: AfterDetach) {
        self.step(Step::Detaching(then));
        let request = DetachRequest {
            attach,
            reason,
            reset_effects: true,
            stop_timeout: self.options.output_ready_timeout.to_duration(),
        };
        self.start_op(OpKind::Detach { reason }, |op| DeviceAction::Detach {
            op,
            request,
        });
    }

    /// Detaches the current attach (if any), then continues with `then`.
    fn detach_then(&mut self, now: Micros, reason: LifecycleReason, then: AfterDetach) {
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
            if !self.shutting_down() {
                self.pending.scan = true;
                self.try_start();
            }
        } else if self.timers.power_retry == Some(timer) {
            self.timers.power_retry = None;
            let waiting = self
                .attempts
                .values()
                .any(|attempt| matches!(attempt, Attempt::WaitingForPower { .. }));
            if waiting && !self.shutting_down() {
                self.pending.scan = true;
                self.try_start();
            }
        } else if self.timers.transition == Some(timer) {
            self.timers.transition = None;
            match self.take_step() {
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
                    self.detach_then(
                        now,
                        LifecycleReason::ReplaceDevice,
                        AfterDetach::Replace(target),
                    );
                }
                Some(other) => self.step(other),
                None => {}
            }
        }
    }
}
