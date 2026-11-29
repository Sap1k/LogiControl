// SPDX-License-Identifier: GPL-3.0-or-later

//! The device layer's consumer traits: [`RuntimeLink`] (`OutputLink`) hands
//! initialised transports to the 500 Hz runtime through a [`HidOutputPump`],
//! and [`StoreResolver`] (`WheelConfigResolver`) answers from the profile store.
//!
//! # Attach (`OutputLink::attach`)
//!
//! 1. Create the `HidOutputPump` over the transport (a length mismatch hands
//!    the transport back; it gets a best-effort StopAll and is dropped).
//! 2. `RuntimeHandle::attach_output`: the runtime resets its output policy
//!    and has published range and autocenter when this returns.
//! 3. Publish the device layer's ready barrier on the pump and wait until it
//!    is written (bounded by `ready_timeout`, abandoned when `cancel` fires).
//! 4. Remember the attach; start the soft-stop steering feed when enabled.
//!
//! Any failure after step 1 undoes it: `detach_output` (best effort) and
//! `HidOutputPump::shutdown`, which writes a final StopAll unless the
//! transport already failed, and closes the transport.
//!
//! # Detach (`OutputLink::detach`)
//!
//! Stop the steering feed (clearing the sink); `device_removed` on the
//! coordinator when asked to reset effects (the runtime stops publishing
//! force before the transport goes away); `detach_output`, whose StopAll
//! barrier is the last report the runtime ever publishes to the pump; wait for
//! it unless the pump faulted; then `HidOutputPump::shutdown` (a final StopAll
//! on a healthy transport, none on a failed one) and drop. The settings
//! returned are read *after* the reset: with the owner released the policy
//! has put back the wheel default, which is what the device layer should
//! remember for the next attach (deliberate: the contract text says "in
//! effect when it was called", which would remember a game's profile range).
//!
//! # Readiness
//!
//! `device_ready_changed` runs `Coordinator::set_device_ready` on the runtime
//! thread before the device snapshot announcing it is published.

use crate::config::{HostOptions, SteeringSink};
use crate::input::{SteeringFeed, SteeringFeedConfig};
use crate::service::{RuntimeAccess, lock};
use crate::threads::ThreadCounters;
use logicontrol_common::{CancelToken, Clock, ConfigurationId, DiagnosticSink, Severity};
use logicontrol_devices::{
    AttachId, DetachRequest, LinkAttachment, LinkError, OutputLink, OutputState,
    WheelConfigResolution, WheelConfigResolver, WheelIdentityRequest,
};
use logicontrol_hid::report::format_command;
use logicontrol_hid::{HidDeviceInfo, HidInputReader, HidTransport};
use logicontrol_protocol::{ClassicWheelProtocol, LogitechCommand, RuntimeSettings, WheelModel};
use logicontrol_runtime::{
    FlushError, HidOutputPump, OutputId, OutputSink, PumpOptions, RuntimeError, SteeringInput,
};
use logicontrol_store::{DiagnosticBuffer, ProfileStore};
use std::sync::Arc;
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Feeds the runtime's own steering mailbox.
pub(crate) struct RuntimeSteering(pub SteeringInput);

impl SteeringSink for RuntimeSteering {
    fn publish(&self, raw_position: i32) {
        self.0.publish(raw_position);
    }

    fn clear(&self) {
        self.0.clear();
    }
}

/// Publishes to several sinks in order.
pub(crate) struct FanOut(pub Vec<Arc<dyn SteeringSink>>);

impl SteeringSink for FanOut {
    fn publish(&self, raw_position: i32) {
        for sink in &self.0 {
            sink.publish(raw_position);
        }
    }

    fn clear(&self) {
        for sink in &self.0 {
            sink.clear();
        }
    }
}

/// The soft-stop pieces the link needs to run a steering feed per attach.
pub(crate) struct SteeringSetup {
    pub reader: Arc<dyn HidInputReader>,
    pub sink: Arc<dyn SteeringSink>,
}

struct Attached {
    attach: AttachId,
    pump: Arc<HidOutputPump>,
    device: HidDeviceInfo,
    protocol: ClassicWheelProtocol,
    feed: Option<SteeringFeed>,
}

/// The `OutputLink` implementation. See the module docs.
pub(crate) struct RuntimeLink {
    runtime: Arc<RuntimeAccess>,
    clock: Arc<dyn Clock>,
    diagnostics: Arc<DiagnosticBuffer>,
    counters: Arc<ThreadCounters>,
    /// Bound on runtime commands issued from the device layer.
    call_timeout: Duration,
    cleanup_timeout: Duration,
    pump_write_timeout: Duration,
    raise_priority: bool,
    steering_read_timeout: Duration,
    steering: Option<SteeringSetup>,
    attached: Mutex<Option<Attached>>,
    /// Steering feed threads that did not stop within their bound (a hung
    /// reader); joined at host shutdown.
    orphans: Mutex<Vec<JoinHandle<()>>>,
}

fn link_error(error: RuntimeError) -> LinkError {
    match error {
        RuntimeError::Timeout | RuntimeError::TimeoutWhileRunning => LinkError::Timeout,
        other => LinkError::Unavailable(other.to_string()),
    }
}

/// The seven command bytes of a framed report (`report_id` + command + padding).
fn command_of(report: &[u8], protocol: &ClassicWheelProtocol) -> Option<LogitechCommand> {
    if report.len() != protocol.report_len()
        || report.first() != Some(&protocol.report_id())
        || report.len() < LogitechCommand::LENGTH + 1
    {
        return None;
    }
    let mut bytes = [0u8; LogitechCommand::LENGTH];
    bytes.copy_from_slice(&report[1..=LogitechCommand::LENGTH]);
    Some(LogitechCommand(bytes))
}

/// Best-effort StopAll and close for a transport that never reached a pump.
fn abandon(
    mut transport: Box<dyn HidTransport>,
    protocol: &ClassicWheelProtocol,
    timeout: Duration,
) {
    if let Ok(stop) = format_command(
        &protocol.stop_all(),
        protocol.report_id(),
        protocol.report_len(),
    ) {
        let _ = transport.write_output_report(&stop, timeout);
    }
}

impl RuntimeLink {
    pub fn new(
        runtime: Arc<RuntimeAccess>,
        clock: Arc<dyn Clock>,
        diagnostics: Arc<DiagnosticBuffer>,
        counters: Arc<ThreadCounters>,
        options: &HostOptions,
        steering: Option<SteeringSetup>,
    ) -> Self {
        Self {
            runtime,
            clock,
            diagnostics,
            counters,
            call_timeout: options
                .device
                .output_ready_timeout
                .to_duration()
                .max(options.runtime_invoke_timeout),
            cleanup_timeout: options.cleanup_timeout,
            pump_write_timeout: options.pump_write_timeout,
            raise_priority: options.raise_priority,
            steering_read_timeout: options.steering_read_timeout,
            steering,
            attached: Mutex::new(None),
            orphans: Mutex::new(Vec::new()),
        }
    }

    fn log(&self, severity: Severity, message: String) {
        self.diagnostics.record(severity, "output", message);
    }

    /// The attach whose pump is `output`.
    pub fn attach_for_output(&self, output: OutputId) -> Option<AttachId> {
        lock(&self.attached)
            .as_ref()
            .filter(|attached| attached.pump.id() == output)
            .map(|attached| attached.attach)
    }

    pub fn current_attach(&self) -> Option<AttachId> {
        lock(&self.attached)
            .as_ref()
            .map(|attached| attached.attach)
    }

    /// The attached native interface (input monitor).
    pub fn attached_device(&self) -> Option<HidDeviceInfo> {
        lock(&self.attached)
            .as_ref()
            .map(|attached| attached.device.clone())
    }

    /// Escalation when the runtime does not answer: shuts the pump down
    /// directly (final StopAll on a healthy transport, transport closed) and
    /// returns the attach so the device layer can be told to detach.
    pub fn force_output_stop(&self) -> Option<AttachId> {
        let (attach, pump) = {
            let attached = lock(&self.attached);
            let attached = attached.as_ref()?;
            (attached.attach, Arc::clone(&attached.pump))
        };
        pump.shutdown();
        Some(attach)
    }

    /// Stops the steering feed of the current attach (shutdown).
    pub fn stop_steering_feed(&self) {
        let feed = lock(&self.attached)
            .as_mut()
            .and_then(|attached| attached.feed.take());
        if let Some(feed) = feed {
            self.stop_feed(feed);
        }
    }

    fn stop_feed(&self, feed: SteeringFeed) {
        if let Some(orphan) = feed.stop() {
            self.log(
                Severity::Warning,
                "the steering reader did not return in time; its thread is left to finish".into(),
            );
            lock(&self.orphans).push(orphan);
        }
    }

    /// Joins steering feed threads that outlived their stop (host shutdown).
    pub fn join_orphans(&self) {
        let orphans = std::mem::take(&mut *lock(&self.orphans));
        for orphan in orphans {
            let _ = orphan.join();
        }
    }

    /// Undoes a partial attach: runtime detach (best effort) and pump shutdown.
    fn undo_attach(&self, pump: &Arc<HidOutputPump>) {
        if let Ok(Some(detached)) = self.runtime.handle().detach_output(self.cleanup_timeout)
            && !pump.is_faulted()
        {
            let _ = detached
                .sink
                .wait_for_barrier(detached.stop_all, self.cleanup_timeout);
        }
        pump.shutdown();
    }

    fn wait_ready(
        &self,
        pump: &HidOutputPump,
        command: LogitechCommand,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<(), LinkError> {
        const SLICE: Duration = Duration::from_millis(20);
        let deadline = Instant::now() + timeout;
        let ticket = pump.publish_barrier(command);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match pump.wait_for_barrier(ticket, remaining.min(SLICE)) {
                Ok(()) => return Ok(()),
                Err(FlushError::Timeout) => {
                    if cancel.is_cancelled() {
                        return Err(LinkError::Cancelled);
                    }
                    if remaining.is_zero() {
                        return Err(LinkError::Timeout);
                    }
                }
                Err(FlushError::Faulted) => {
                    return Err(LinkError::Hid(logicontrol_hid::HidError::InvalidData(
                        "the output faulted before the wheel was ready".into(),
                    )));
                }
                Err(FlushError::Closed) => {
                    return Err(LinkError::Unavailable("the output was closed".into()));
                }
            }
        }
    }
}

impl OutputLink for RuntimeLink {
    fn apply_settings(&self, settings: &RuntimeSettings) -> Result<(), LinkError> {
        let settings = *settings;
        match self.runtime.call(self.call_timeout, move |c, now| {
            c.set_runtime_settings(now, settings)
        }) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(code)) => Err(LinkError::Unavailable(format!("settings refused: {code}"))),
            Err(error) => Err(link_error(error)),
        }
    }

    fn output_state(&self) -> Result<OutputState, LinkError> {
        self.runtime
            .call(self.call_timeout, |c, _| OutputState {
                settings: c.runtime_settings(),
                emergency_stop_latched: c.is_emergency_stop_latched(),
            })
            .map_err(link_error)
    }

    fn attach(&self, attachment: LinkAttachment, cancel: &CancelToken) -> Result<(), LinkError> {
        let LinkAttachment {
            attach,
            transport,
            definition,
            protocol,
            ready_barrier,
            ready_timeout,
        } = attachment;
        let device = transport.device().clone();
        let Some(ready) = command_of(&ready_barrier, &protocol) else {
            abandon(transport, &protocol, self.pump_write_timeout);
            return Err(LinkError::Unavailable(
                "the ready barrier is not a framed command".into(),
            ));
        };
        let options = PumpOptions {
            write_timeout: self.pump_write_timeout,
            raise_priority: self.raise_priority,
            ..PumpOptions::new(Arc::clone(&self.clock))
        };
        let pump = match HidOutputPump::new(transport, protocol, options) {
            Ok(pump) => pump,
            Err(failed) => {
                abandon(failed.transport, &protocol, self.pump_write_timeout);
                return Err(LinkError::Hid(failed.error));
            }
        };
        if cancel.is_cancelled() {
            pump.shutdown();
            return Err(LinkError::Cancelled);
        }
        let sink: Arc<dyn OutputSink> = pump.clone();
        if let Err(error) = self
            .runtime
            .handle()
            .attach_output(sink, protocol, ready_timeout)
        {
            self.undo_attach(&pump);
            return Err(link_error(error));
        }
        if let Err(error) = self.wait_ready(&pump, ready, ready_timeout, cancel) {
            self.undo_attach(&pump);
            return Err(error);
        }
        let feed = self.steering.as_ref().map(|setup| {
            SteeringFeed::start(SteeringFeedConfig {
                reader: Arc::clone(&setup.reader),
                sink: Arc::clone(&setup.sink),
                device: device.clone(),
                read_timeout: self.steering_read_timeout,
                counters: Arc::clone(&self.counters),
                diagnostics: Arc::clone(&self.diagnostics),
            })
        });
        self.log(
            Severity::Info,
            format!(
                "{} attached for output on {} (attach {attach})",
                definition.display_name, device.path
            ),
        );
        *lock(&self.attached) = Some(Attached {
            attach,
            pump,
            device,
            protocol,
            feed: feed.flatten(),
        });
        Ok(())
    }

    fn publish_barriers(&self, attach: AttachId, reports: &[Vec<u8>]) {
        let attached = lock(&self.attached);
        let Some(attached) = attached.as_ref().filter(|a| a.attach == attach) else {
            return;
        };
        for report in reports {
            if let Some(command) = command_of(report, &attached.protocol) {
                attached.pump.publish_barrier(command);
            }
        }
    }

    fn detach(&self, request: &DetachRequest) -> Option<RuntimeSettings> {
        let mut attached = {
            let mut slot = lock(&self.attached);
            if slot.as_ref().is_some_and(|a| a.attach == request.attach) {
                slot.take()?
            } else {
                return None;
            }
        };
        if let Some(feed) = attached.feed.take() {
            self.stop_feed(feed);
        }
        if request.reset_effects {
            let _ = self
                .runtime
                .call(self.cleanup_timeout, |c, now| c.device_removed(now));
        }
        let settings = self
            .runtime
            .call(self.cleanup_timeout, |c, _| c.runtime_settings())
            .unwrap_or_else(|_| self.runtime.view().settings);
        match self.runtime.handle().detach_output(request.stop_timeout) {
            Ok(Some(detached)) if !attached.pump.is_faulted() => {
                if let Err(error) = detached
                    .sink
                    .wait_for_barrier(detached.stop_all, request.stop_timeout)
                {
                    self.log(
                        Severity::Warning,
                        format!("the StopAll before detach was not confirmed: {error}"),
                    );
                }
            }
            Ok(_) => {}
            Err(error) => self.log(
                Severity::Warning,
                format!("the runtime did not detach the output: {error}"),
            ),
        }
        attached.pump.shutdown();
        self.log(
            Severity::Info,
            format!(
                "output detached from {} ({}, attach {})",
                attached.device.path, request.reason, request.attach
            ),
        );
        Some(settings)
    }

    fn device_ready_changed(&self, ready: bool) {
        if let Err(error) = self.runtime.call(self.call_timeout, move |c, now| {
            c.set_device_ready(now, ready)
        }) {
            self.log(
                Severity::Warning,
                format!("the runtime did not take the wheel readiness ({ready}): {error}"),
            );
        }
    }
}

/// The `WheelConfigResolver` over the profile store.
pub(crate) struct StoreResolver {
    store: Arc<ProfileStore>,
    diagnostics: Arc<DiagnosticBuffer>,
}

impl StoreResolver {
    pub fn new(store: Arc<ProfileStore>, diagnostics: Arc<DiagnosticBuffer>) -> Self {
        Self { store, diagnostics }
    }
}

impl WheelConfigResolver for StoreResolver {
    fn resolve(&self, request: &WheelIdentityRequest) -> WheelConfigResolution {
        match self.store.resolve_wheel(
            request.model,
            request.revision,
            request.display_name,
            &request.aliases,
        ) {
            Ok(resolution) => WheelConfigResolution {
                configuration: resolution.configuration_id,
                conflict: resolution.identity_status
                    == logicontrol_protocol::WheelIdentityStatus::Conflicting,
            },
            Err(error) => {
                // The wheel stays usable with a configuration that exists
                // only in memory; profile edits for it report WheelNotFound.
                self.diagnostics.record(
                    Severity::Error,
                    "profiles",
                    format!(
                        "the {} could not be saved as a wheel configuration: {}",
                        request.display_name, error.message
                    ),
                );
                WheelConfigResolution {
                    configuration: ConfigurationId(uuid::Uuid::new_v4()),
                    conflict: false,
                }
            }
        }
    }

    fn default_settings(
        &self,
        configuration: ConfigurationId,
        _model: WheelModel,
        _display_name: &str,
    ) -> RuntimeSettings {
        self.store
            .default_runtime_settings(configuration)
            .unwrap_or(RuntimeSettings::DEFAULT)
    }

    fn remove_configuration(&self, configuration: ConfigurationId) -> bool {
        self.store.remove_wheel_configuration(configuration).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logicontrol_protocol::catalog::definition;

    #[test]
    fn framed_reports_convert_back_to_commands() {
        let protocol = ClassicWheelProtocol::new(definition(WheelModel::DrivingForceGT)).unwrap();
        let command = protocol.disable_autocenter();
        let report = format_command(&command, protocol.report_id(), protocol.report_len()).unwrap();
        assert_eq!(command_of(&report, &protocol), Some(command));
        assert_eq!(command_of(&report[..7], &protocol), None);
        let mut numbered = report.clone();
        numbered[0] = 9;
        assert_eq!(command_of(&numbered, &protocol), None);
    }
}
