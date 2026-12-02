// SPDX-License-Identifier: GPL-3.0-or-later

//! From a selected candidate to its native presentation: power-on
//! calibration, the committed mode switch, and polling for the native
//! presentation the wheel re-enumerates as.

use super::state::{
    AfterDetach, Attempt, Candidate, NativeTarget, OpKind, PartialTarget, Step, SwitchTarget,
};
use super::{DeviceAction, DeviceMachine, OperationError, SwitchReport, frame};
use crate::correlation::{correlates, correlation_method, is_preferred_presentation_of};
use crate::link::hid_failure_cause;
use logicontrol_common::{Micros, Severity};
use logicontrol_hid::{HidDeviceInfo, HidError, SteeringCalibrationObservation};
use logicontrol_protocol::catalog::WheelIdentity;
use logicontrol_protocol::{ClassicWheelProtocol, DeviceLifecycleState, LifecycleReason};
use std::time::Duration;

/// The shortest wait before calibrating again after a calibration timeout.
const MINIMUM_POWER_RETRY_DELAY: Duration = Duration::from_millis(1);

impl DeviceMachine {
    /// Uses `candidate`: attaches it when it is already native, otherwise
    /// starts the power-on calibration that precedes the mode switch, unless
    /// this attempt already got that far.
    pub(super) fn proceed(&mut self, now: Micros, candidate: Candidate) {
        if candidate.identity.is_preferred_mode() {
            let same = self
                .attachment
                .as_ref()
                .is_some_and(|a| a.ready && a.path.eq_ignore_ascii_case(&candidate.device.path));
            if same {
                self.end_transition();
                return;
            }
            self.attach_native(
                now,
                candidate.wheel_target(),
                LifecycleReason::AlreadyPreferred,
                false,
            );
            return;
        }
        self.set_state(
            DeviceLifecycleState::Observed,
            LifecycleReason::CompatibilityDeviceObserved,
        );
        self.set_state(
            DeviceLifecycleState::Identified,
            LifecycleReason::RevisionIdentified,
        );
        let suppressed = match self.attempts.get(&candidate.id) {
            Some(Attempt::ModeSwitchCommitted | Attempt::Calibrating | Attempt::Attached) => true,
            Some(Attempt::WaitingForPower { retry_after }) => now < *retry_after,
            None => false,
        };
        if suppressed {
            self.end_transition();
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
            self.fault(LifecycleReason::UnexpectedPresentationLength);
            return;
        }
        self.set_state(
            DeviceLifecycleState::Calibrating,
            LifecycleReason::WaitingForCalibration,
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

    pub(super) fn on_calibrated(
        &mut self,
        now: Micros,
        result: Result<SteeringCalibrationObservation, HidError>,
    ) {
        let Some(Step::Calibrating(target)) = self.take_step() else {
            self.end_transition();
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
                    self.fault(LifecycleReason::UnexpectedPresentationLength);
                    return;
                };
                self.set_state(
                    DeviceLifecycleState::Switching,
                    LifecycleReason::SendingModeSwitch,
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
                let delay = self
                    .options
                    .power_retry_delay
                    .max(MINIMUM_POWER_RETRY_DELAY);
                let retry_after = now + Micros::from_duration(delay);
                self.attempts
                    .insert(target.wheel, Attempt::WaitingForPower { retry_after });
                self.set_state(
                    DeviceLifecycleState::WaitingForPower,
                    LifecycleReason::WaitingForPower,
                );
                let old = self.timers.power_retry.take();
                self.cancel_timer(old);
                self.timers.power_retry = Some(self.schedule(retry_after));
                self.end_transition();
            }
            Err(error) => {
                self.attempts
                    .insert(target.wheel, Attempt::ModeSwitchCommitted);
                self.fault(LifecycleReason::CalibrationFailed(hid_failure_cause(
                    &error,
                )));
            }
        }
    }

    pub(super) fn on_switched(&mut self, now: Micros, result: Result<(), OperationError>) {
        let Some(Step::Switching(target)) = self.take_step() else {
            self.end_transition();
            return;
        };
        match result {
            Ok(()) => {
                let product_id = target.identity.definition.preferred_product_id();
                self.set_state(
                    DeviceLifecycleState::AwaitingNativeMode,
                    LifecycleReason::WaitingForNativeMode(product_id),
                );
                self.step(Step::AwaitingNative {
                    target,
                    started: now,
                    polling: false,
                });
                let at = now + Micros::from_duration(self.options.native_mode_poll_interval);
                self.timers.transition = Some(self.schedule(at));
            }
            Err(error) => {
                // A failed switch faults the wheel and the attempt stays
                // committed, so the switch is never sent again for it. (The
                // legacy manager let the error escape and stopped managing
                // devices.)
                self.fault(LifecycleReason::ModeSwitchFailed(error.cause()));
            }
        }
    }

    /// One enumeration while waiting for the native presentation: exactly
    /// one correlated native presentation is attached, none waits for the
    /// next poll (until the timeout), several fault the wheel.
    pub(super) fn on_native_poll(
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
                self.attach_native(
                    now,
                    native_target,
                    LifecycleReason::NativeModeCorrelated(method),
                    true,
                );
            }
            [] => {
                if now - started >= Micros::from_duration(self.options.native_mode_timeout) {
                    self.fault(LifecycleReason::NativeModeTimeout);
                } else {
                    self.step(Step::AwaitingNative {
                        target,
                        started,
                        polling: false,
                    });
                    let at = now + Micros::from_duration(self.options.native_mode_poll_interval);
                    self.timers.transition = Some(self.schedule(at));
                }
            }
            _ => self.fault(LifecycleReason::AmbiguousNativeCorrelation),
        }
    }

    /// Checks the native presentation's report length against the catalog,
    /// then (after the settle delay when `settle`) detaches whatever is
    /// attached and opens it.
    pub(super) fn attach_native(
        &mut self,
        now: Micros,
        target: PartialTarget,
        reason: LifecycleReason,
        settle: bool,
    ) {
        self.mark_not_ready();
        self.set_state(DeviceLifecycleState::NativeModeReady, reason);
        let protocol = ClassicWheelProtocol::new(target.identity.definition);
        let length = usize::from(target.device.output_report_len);
        if length != protocol.report_len()
            || length != target.identity.presentation.report_layout.output_report_len
        {
            self.fault(LifecycleReason::UnexpectedNativeLength);
            return;
        }
        let native = NativeTarget {
            wheel: target.wheel,
            device: target.device,
            identity: target.identity,
            protocol,
        };
        if settle && !self.options.native_mode_settle_delay.is_zero() {
            self.step(Step::Settling(native));
            let at = now + Micros::from_duration(self.options.native_mode_settle_delay);
            self.timers.transition = Some(self.schedule(at));
        } else {
            self.detach_then(
                now,
                LifecycleReason::ReplaceDevice,
                AfterDetach::Replace(native),
            );
        }
    }
}
