// SPDX-License-Identifier: GPL-3.0-or-later

//! Opening the native presentation, detaching it again, and what a
//! transition does once its detach has ended.

use super::state::{AfterDetach, Attachment, Attempt, InFlight, NativeTarget, OpKind, Step};
use super::{DeviceAction, DeviceMachine, OpId, OperationError, frame};
use crate::link::AttachId;
use logicontrol_common::{DeviceId, Micros};
use logicontrol_protocol::catalog::WheelDefinition;
use logicontrol_protocol::{DeviceLifecycleState, LifecycleReason, RuntimeSettings};

impl DeviceMachine {
    pub(super) fn after_detach(&mut self, now: Micros, then: AfterDetach) {
        match then {
            AfterDetach::Scan => self.start_scan(),
            AfterDetach::NoSelection { automatic, count } => {
                if count == 0 || !automatic {
                    if count == 0 {
                        self.attempts.clear();
                    }
                    let reason = if automatic {
                        LifecycleReason::NoSupportedWheel
                    } else {
                        LifecycleReason::SelectedDeviceAbsent
                    };
                    self.set_state(DeviceLifecycleState::Absent, reason);
                } else {
                    self.set_state(
                        DeviceLifecycleState::Observed,
                        LifecycleReason::SelectionRequired,
                    );
                }
                self.end_transition();
            }
            AfterDetach::Ambiguous => {
                self.set_state(
                    DeviceLifecycleState::Observed,
                    LifecycleReason::AmbiguousPhysicalCorrelation,
                );
                self.end_transition();
            }
            AfterDetach::ContinueWith(candidate) => self.proceed(now, candidate),
            AfterDetach::Replace(target) => self.open_native(target),
            AfterDetach::Shutdown => self.end_transition(),
            AfterDetach::Fault => {
                self.set_state(DeviceLifecycleState::Faulted, LifecycleReason::OutputFault);
                self.arm_debounce(now);
                self.end_transition();
            }
        }
    }

    /// The settings `wheel` attaches with: the last ones it had in this
    /// process, otherwise its saved defaults.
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

    /// Opens the native presentation: StopAll, autocenter off, the range
    /// report(s) and the autocenter parameters, then the hand-over to the
    /// output link (see [`DeviceAction::OpenAndInitialize`]).
    fn open_native(&mut self, target: NativeTarget) {
        let definition = target.identity.definition;
        let settings = self.remembered_settings(target.wheel, definition);
        let protocol = target.protocol;
        let Ok(range) = protocol.range(settings.range_degrees) else {
            self.fault(LifecycleReason::RememberedRangeUnsupported);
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
            self.fault(LifecycleReason::UnexpectedNativeLength);
            return;
        };
        let attach = AttachId(self.next_attach);
        self.next_attach += 1;
        let device = target.device.clone();
        let kind = OpKind::Attach {
            attach,
            wheel: target.wheel,
            path: target.device.path.clone(),
        };
        self.step(Step::Attaching(target));
        self.start_op(kind, |op| DeviceAction::OpenAndInitialize {
            op,
            attach,
            device,
            definition,
            settings,
            init_reports,
        });
    }

    pub(super) fn on_attach_done(&mut self, op: OpId, result: Result<(), OperationError>) {
        let Some(InFlight {
            kind:
                OpKind::Attach {
                    attach,
                    wheel,
                    path,
                },
            superseded,
            ..
        }) = self
            .op
            .take_if(|current| current.id == op && matches!(current.kind, OpKind::Attach { .. }))
        else {
            return;
        };
        if superseded || self.transition.is_none() {
            if result.is_ok() {
                // The link owns a transport nobody wants any more; record it
                // (not ready) so that the next transition detaches it.
                self.attachment = Some(Attachment {
                    device: wheel,
                    path,
                    attach,
                    ready: false,
                });
                if self.transition.is_none() && !self.shutting_down() {
                    self.pending.scan = true;
                }
            }
            self.try_start();
            return;
        }
        let Some(Step::Attaching(target)) = self.take_step() else {
            self.end_transition();
            return;
        };
        match result {
            Ok(()) => {
                if let Some(existing) = self.candidates.iter_mut().find(|c| c.id == target.wheel) {
                    existing.device = target.device.clone();
                    existing.identity = target.identity;
                    existing.ambiguous = false;
                }
                self.attachment = Some(Attachment {
                    device: target.wheel,
                    path,
                    attach,
                    ready: true,
                });
                self.set_state(DeviceLifecycleState::Attached, LifecycleReason::OutputReady);
                self.attempts.insert(target.wheel, Attempt::Attached);
                self.end_transition();
            }
            Err(error) => {
                self.fault(LifecycleReason::AttachFailed(error.cause()));
            }
        }
    }

    pub(super) fn on_detach_done(
        &mut self,
        now: Micros,
        op: OpId,
        settings: Option<RuntimeSettings>,
    ) {
        let Some(InFlight {
            kind: OpKind::Detach { reason },
            superseded,
            ..
        }) = self
            .op
            .take_if(|current| current.id == op && matches!(current.kind, OpKind::Detach { .. }))
        else {
            return;
        };
        if let Some(attachment) = self.attachment.take()
            && let Some(settings) = settings
        {
            self.settings_by_wheel.insert(attachment.device, settings);
        }
        self.set_state(self.state, reason);
        if superseded || self.transition.is_none() {
            self.try_start();
            return;
        }
        match self.take_step() {
            Some(Step::Detaching(then)) => self.after_detach(now, then),
            _ => self.end_transition(),
        }
    }

    pub(super) fn on_output_fault(&mut self, now: Micros, attach: AttachId) {
        match &mut self.attachment {
            Some(attachment) if attachment.attach == attach => {
                attachment.ready = false;
                self.pending.fault = Some(attach);
                self.try_start();
            }
            _ => {
                // A late fault of a transport that was already replaced:
                // rescan after the debounce, as the legacy manager did.
                if !self.shutting_down() {
                    self.arm_debounce(now);
                }
            }
        }
    }
}
