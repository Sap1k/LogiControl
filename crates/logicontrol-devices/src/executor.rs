// SPDX-License-Identifier: GPL-3.0-or-later

//! Executes the machine's operation actions with the HID traits and the
//! output link. Shared by the threaded driver and the inline test driver.

use crate::link::{DetachRequest, LinkAttachment, OutputLink, OutputState};
use crate::machine::{DeviceAction, DeviceEvent, OperationError, SwitchReport};
use crate::options::DeviceOptions;
use logicontrol_common::{CancelToken, lock};
use logicontrol_hid::report::format_command;
use logicontrol_hid::{
    HidCalibrationMonitor, HidDeviceInfo, HidEnumerator, HidError, HidTransport,
    HidTransportFactory,
};
use logicontrol_protocol::catalog::WheelDefinition;
use logicontrol_protocol::{ClassicWheelProtocol, LifecycleReason, RuntimeSettings};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The HID collaborators the device lifecycle uses.
#[derive(Clone)]
pub struct HidBackend {
    /// Lists HID interfaces.
    pub enumerator: Arc<dyn HidEnumerator>,
    /// Opens output transports.
    pub transports: Arc<dyn HidTransportFactory>,
    /// Waits for the power-on calibration of a compatibility presentation.
    pub calibration: Arc<dyn HidCalibrationMonitor>,
}

type Canceller = Box<dyn Fn() + Send + Sync>;

/// Cancellation of one operation: a token for blocking waits plus the
/// canceller of the transport currently in use.
#[derive(Default)]
pub(crate) struct OpControl {
    token: CancelToken,
    canceller: Mutex<Option<Canceller>>,
}

impl OpControl {
    pub(crate) fn cancel(&self) {
        self.token.cancel();
        if let Some(cancel) = lock(&self.canceller).as_ref() {
            cancel();
        }
    }

    fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    fn register(&self, transport: &dyn HidTransport) {
        let cancel = transport.canceller();
        let mut guard = lock(&self.canceller);
        if self.token.is_cancelled() {
            cancel();
        }
        *guard = Some(cancel);
    }

    fn unregister(&self) {
        *lock(&self.canceller) = None;
    }
}

/// The final autocenter report published as the ready barrier: enable
/// (`14`) when an idle autocenter is configured and Emergency Stop is not
/// latched, disable (`F5`) otherwise.
///
/// Framing cannot fail: the command is framed with the protocol's own report
/// ID and length. Were it to fail, the barrier would be empty, which the
/// service's link refuses as not a framed command (StopAll, then the attach
/// fails), so the wheel is never reported ready without its barrier.
pub fn ready_barrier(protocol: &ClassicWheelProtocol, state: &OutputState) -> Vec<u8> {
    let command = if state.settings.idle_autocenter > 0 && !state.emergency_stop_latched {
        protocol.enable_autocenter()
    } else {
        protocol.disable_autocenter()
    };
    format_command(&command, protocol.report_id(), protocol.report_len()).unwrap_or_default()
}

pub(crate) struct Executor {
    pub(crate) backend: HidBackend,
    pub(crate) link: Arc<dyn OutputLink>,
    pub(crate) options: DeviceOptions,
}

impl Executor {
    /// Runs an operation action to completion and returns its completion event.
    /// Non-operation actions return `None`.
    pub(crate) fn execute(&self, action: DeviceAction, control: &OpControl) -> Option<DeviceEvent> {
        Some(match action {
            DeviceAction::Enumerate { op } => DeviceEvent::Scanned {
                op,
                result: if control.is_cancelled() {
                    Err(HidError::Cancelled)
                } else {
                    self.backend.enumerator.enumerate()
                },
            },
            DeviceAction::Calibrate {
                op,
                device,
                timeout,
            } => DeviceEvent::CalibrationDone {
                op,
                result: self.backend.calibration.wait_for_completion(
                    &device,
                    timeout,
                    &control.token,
                ),
            },
            DeviceAction::ModeSwitch { op, device, steps } => DeviceEvent::ModeSwitchDone {
                op,
                result: self.mode_switch(&device, &steps, control),
            },
            DeviceAction::OpenAndInitialize {
                op,
                attach,
                device,
                definition,
                settings,
                init_reports,
            } => DeviceEvent::AttachDone {
                op,
                result: self.open_and_initialize(
                    attach,
                    &device,
                    definition,
                    &settings,
                    &init_reports,
                    control,
                ),
            },
            DeviceAction::Detach { op, request } => DeviceEvent::DetachDone {
                op,
                settings: self.link.detach(&request),
            },
            _ => return None,
        })
    }

    fn timeout(&self) -> Duration {
        self.options.output_ready_timeout
    }

    fn mode_switch(
        &self,
        device: &HidDeviceInfo,
        steps: &[SwitchReport],
        control: &OpControl,
    ) -> Result<(), OperationError> {
        if control.is_cancelled() {
            return Err(OperationError::Cancelled);
        }
        let mut transport = self
            .backend
            .transports
            .open_for_output(device)
            .map_err(OperationError::Hid)?;
        control.register(transport.as_ref());
        let mut result = Ok(());
        for step in steps {
            if control.is_cancelled() {
                result = Err(OperationError::Cancelled);
                break;
            }
            // HidD_SetOutputReport only: the transfer type used for mode
            // switching must never become WriteFile.
            match transport.set_output_report(&step.report) {
                Ok(()) => {}
                Err(HidError::NotConnected) if step.detach_expected => {}
                Err(error) => {
                    result = Err(OperationError::Hid(error));
                    break;
                }
            }
        }
        control.unregister();
        drop(transport);
        result
    }

    fn open_and_initialize(
        &self,
        attach: crate::link::AttachId,
        device: &HidDeviceInfo,
        definition: &'static WheelDefinition,
        settings: &RuntimeSettings,
        init_reports: &[Vec<u8>],
        control: &OpControl,
    ) -> Result<(), OperationError> {
        let protocol = ClassicWheelProtocol::new(definition);
        if control.is_cancelled() {
            return Err(OperationError::Cancelled);
        }
        self.link
            .apply_settings(settings)
            .map_err(OperationError::Link)?;
        if control.is_cancelled() {
            return Err(OperationError::Cancelled);
        }
        let mut transport = self
            .backend
            .transports
            .open_for_output(device)
            .map_err(OperationError::Hid)?;
        control.register(transport.as_ref());
        let initialized = self.initialize(transport.as_mut(), init_reports, control);
        control.unregister();
        let state = initialized.and_then(|()| {
            if control.is_cancelled() {
                Err(OperationError::Cancelled)
            } else {
                self.link.output_state().map_err(OperationError::Link)
            }
        });
        let state = match state {
            Ok(state) => state,
            Err(error) => {
                self.abandon(transport, &protocol);
                return Err(error);
            }
        };
        let attachment = LinkAttachment {
            attach,
            transport,
            definition,
            protocol,
            ready_barrier: ready_barrier(&protocol, &state),
            ready_timeout: self.timeout(),
        };
        self.link
            .attach(attachment, &control.token)
            .map_err(OperationError::Link)?;
        if control.is_cancelled() {
            // Superseded at the ready barrier: undo without resetting effects
            // (nothing was visible yet), StopAll written by the link.
            self.link.detach(&DetachRequest {
                attach,
                reason: LifecycleReason::Superseded,
                reset_effects: false,
                stop_timeout: self.timeout(),
            });
            return Err(OperationError::Cancelled);
        }
        Ok(())
    }

    fn initialize(
        &self,
        transport: &mut dyn HidTransport,
        reports: &[Vec<u8>],
        control: &OpControl,
    ) -> Result<(), OperationError> {
        for report in reports {
            if control.is_cancelled() {
                return Err(OperationError::Cancelled);
            }
            transport
                .write_output_report(report, self.timeout())
                .map_err(|error| match error {
                    HidError::Cancelled if control.is_cancelled() => OperationError::Cancelled,
                    other => OperationError::Hid(other),
                })?;
        }
        Ok(())
    }

    /// StopAll (best effort, bounded) and close a transport that was never handed over.
    fn abandon(&self, mut transport: Box<dyn HidTransport>, protocol: &ClassicWheelProtocol) {
        if let Ok(stop) = format_command(
            &protocol.stop_all(),
            protocol.report_id(),
            protocol.report_len(),
        ) {
            let _ = transport.write_output_report(&stop, self.timeout());
        }
        drop(transport);
    }
}
