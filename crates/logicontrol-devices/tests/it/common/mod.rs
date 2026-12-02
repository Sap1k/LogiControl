// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared fakes for the device-lifecycle tests: a recording [`OutputLink`]
//! that writes through the fake HID transports, a scripted
//! [`WheelConfigResolver`], and fixture builders.

#![allow(dead_code)]

use logicontrol_common::{
    CancelToken, ConfigurationId, DeviceId, ManualClock, MemoryDiagnostics, Micros,
};
use logicontrol_devices::{
    AttachId, DetachRequest, DeviceManagerConfig, DeviceManagerHandle, DeviceOptions,
    DeviceSnapshot, HidBackend, InlineDriver, LinkAttachment, LinkError, OutputLink, OutputState,
    WheelConfigResolution, WheelConfigResolver, WheelIdentityRequest,
};
use logicontrol_hid::testing::{
    FakeCalibrationMonitor, FakeEnumerator, FakeNotificationSource, FakeTransportFactory,
    OutputPath, devices,
};
use logicontrol_hid::{HidDeviceInfo, HidTransport};
use logicontrol_protocol::{ClassicWheelProtocol, LifecycleReason, RuntimeSettings, WheelModel};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

pub const STOP_ALL: [u8; 8] = [0, 0xF3, 0, 0, 0, 0, 0, 0];
pub const DISABLE_AUTOCENTER: [u8; 8] = [0, 0xF5, 0, 0, 0, 0, 0, 0];

/// The legacy test options (`BrokerDeviceManagerTests.TestOptions`), with
/// the native-mode poll interval equal to the debounce like the legacy loop.
pub fn test_options() -> DeviceOptions {
    DeviceOptions {
        rescan_debounce: Duration::from_millis(1),
        native_mode_timeout: Duration::from_millis(100),
        native_mode_poll_interval: Duration::from_millis(1),
        calibration_timeout: Duration::from_millis(100),
        native_mode_settle_delay: Duration::ZERO,
        output_ready_timeout: Duration::from_secs(1),
        power_retry_delay: Duration::from_secs(1),
        select_timeout: Duration::from_secs(10),
    }
}

/// Legacy `Snapshot(productId, suffix, container)`.
pub fn snapshot(product_id: u16, suffix: &str, container: Uuid) -> HidDeviceInfo {
    devices::legacy_test_device(product_id, suffix, container)
}

pub fn with_version(mut device: HidDeviceInfo, version: u16) -> HidDeviceInfo {
    device.version = version;
    device
}

pub fn new_container() -> Uuid {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    Uuid::from_u128(0x1000_0000_0000 + u128::from(NEXT.fetch_add(1, Ordering::SeqCst)))
}

/// The G27 of the legacy tests: revision 0x1234 on USB port 3.
pub fn legacy_g27() -> HidDeviceInfo {
    let mut g27 = with_version(snapshot(0xC29B, "g27", new_container()), 0x1234);
    g27.location_paths = vec!["PCIROOT(0)#USBROOT(0)#USB(3)".to_owned()];
    g27
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkEvent {
    Apply(RuntimeSettings),
    Attach {
        attach: AttachId,
        path: String,
    },
    AttachFailed {
        attach: AttachId,
    },
    Detach {
        attach: AttachId,
        reason: LifecycleReason,
        reset_effects: bool,
    },
    DeviceRemoved,
    Ready(bool),
}

struct Attached {
    attach: AttachId,
    transport: Box<dyn HidTransport>,
    protocol: ClassicWheelProtocol,
    faulted: bool,
}

struct LinkState {
    /// The coordinator's settings in effect (a game profile's while a game owns the wheel).
    settings: RuntimeSettings,
    /// The wheel's own settings (what the service returns from `detach`).
    wheel_settings: RuntimeSettings,
    /// A game owns the wheel: applied settings are its profile's.
    game_owner: bool,
    emergency_stop: bool,
    attached: Option<Attached>,
    events: Vec<LinkEvent>,
    faults: Vec<AttachId>,
}

type FaultSink = Box<dyn Fn(AttachId) + Send + Sync>;

/// A recording output link: the "coordinator" is a settings value and an
/// Emergency Stop flag; the "pump" writes synchronously to the fake transport.
pub struct RecordingLink {
    state: Mutex<LinkState>,
    fault_sink: Mutex<Option<FaultSink>>,
}

impl Default for RecordingLink {
    fn default() -> Self {
        Self {
            state: Mutex::new(LinkState {
                settings: RuntimeSettings::DEFAULT,
                wheel_settings: RuntimeSettings::DEFAULT,
                game_owner: false,
                emergency_stop: false,
                attached: None,
                events: Vec::new(),
                faults: Vec::new(),
            }),
            fault_sink: Mutex::new(None),
        }
    }
}

impl RecordingLink {
    fn lock(&self) -> std::sync::MutexGuard<'_, LinkState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn settings(&self) -> RuntimeSettings {
        self.lock().settings
    }

    pub fn set_emergency_stop(&self, latched: bool) {
        self.lock().emergency_stop = latched;
    }

    pub fn events(&self) -> Vec<LinkEvent> {
        self.lock().events.clone()
    }

    pub fn attached(&self) -> Option<(AttachId, String)> {
        self.lock()
            .attached
            .as_ref()
            .map(|a| (a.attach, a.transport.device().path.clone()))
    }

    pub fn take_faults(&self) -> Vec<AttachId> {
        std::mem::take(&mut self.lock().faults)
    }

    /// A game takes (`true`) or releases (`false`) the wheel; while it owns
    /// the wheel, applied settings are its profile's and the wheel's own
    /// settings are kept aside.
    pub fn set_game_owner(&self, owns: bool) {
        let mut state = self.lock();
        state.game_owner = owns;
        if !owns {
            state.settings = state.wheel_settings;
        }
    }

    /// Simulates the output pump failing: it stops writing and the fault is
    /// recorded and reported to the sink. Returns the failed attach.
    pub fn inject_pump_fault(&self) -> Option<AttachId> {
        let attach = {
            let mut state = self.lock();
            let attached = state.attached.as_mut()?;
            attached.faulted = true;
            let attach = attached.attach;
            state.faults.push(attach);
            attach
        };
        if let Some(sink) = self
            .fault_sink
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            sink(attach);
        }
        Some(attach)
    }

    pub fn set_fault_sink(&self, sink: impl Fn(AttachId) + Send + Sync + 'static) {
        *self.fault_sink.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(sink));
    }

    fn stop_all(protocol: &ClassicWheelProtocol) -> Vec<u8> {
        logicontrol_hid::report::format_command(
            &protocol.stop_all(),
            protocol.report_id(),
            protocol.report_len(),
        )
        .unwrap_or_default()
    }
}

impl OutputLink for RecordingLink {
    fn apply_settings(&self, settings: &RuntimeSettings) -> Result<(), LinkError> {
        let mut state = self.lock();
        state.settings = *settings;
        if !state.game_owner {
            state.wheel_settings = *settings;
        }
        state.events.push(LinkEvent::Apply(*settings));
        Ok(())
    }

    fn output_state(&self) -> Result<OutputState, LinkError> {
        let state = self.lock();
        Ok(OutputState {
            settings: state.settings,
            emergency_stop_latched: state.emergency_stop,
        })
    }

    fn attach(&self, attachment: LinkAttachment, _cancel: &CancelToken) -> Result<(), LinkError> {
        assert!(
            self.lock().attached.is_none(),
            "attach while another transport is attached"
        );
        let LinkAttachment {
            attach,
            mut transport,
            protocol,
            ready_barrier,
            ready_timeout,
            ..
        } = attachment;
        // The ready barrier is written without holding the state lock: the
        // fake transport may block at a test gate.
        match transport.write_output_report(&ready_barrier, ready_timeout) {
            Ok(()) => {
                let path = transport.device().path.clone();
                let mut state = self.lock();
                state.events.push(LinkEvent::Attach { attach, path });
                state.attached = Some(Attached {
                    attach,
                    transport,
                    protocol,
                    faulted: false,
                });
                Ok(())
            }
            Err(error) => {
                let _ = transport.write_output_report(&Self::stop_all(&protocol), ready_timeout);
                self.lock().events.push(LinkEvent::AttachFailed { attach });
                Err(LinkError::Hid(error))
            }
        }
    }

    fn detach(&self, request: &DetachRequest) -> Option<RuntimeSettings> {
        let mut state = self.lock();
        state.events.push(LinkEvent::Detach {
            attach: request.attach,
            reason: request.reason,
            reset_effects: request.reset_effects,
        });
        if request.reset_effects {
            // Like the service: the reset releases the owner and its profile.
            state.events.push(LinkEvent::DeviceRemoved);
            state.game_owner = false;
            state.settings = state.wheel_settings;
        }
        let matches = state
            .attached
            .as_ref()
            .is_some_and(|a| a.attach == request.attach);
        if !matches {
            return None;
        }
        let mut attached = state.attached.take()?;
        if !attached.faulted {
            let stop = Self::stop_all(&attached.protocol);
            let _ = attached
                .transport
                .write_output_report(&stop, request.stop_timeout);
        }
        drop(attached);
        Some(state.wheel_settings)
    }

    fn device_ready_changed(&self, ready: bool) {
        self.lock().events.push(LinkEvent::Ready(ready));
    }
}

/// A scripted store.
#[derive(Default)]
pub struct FakeResolver {
    state: Mutex<ResolverState>,
}

#[derive(Default)]
struct ResolverState {
    fixed: Option<WheelConfigResolution>,
    defaults: HashMap<WheelModel, RuntimeSettings>,
    requests: Vec<WheelIdentityRequest>,
    removed: Vec<ConfigurationId>,
    next: u128,
    refuse_removal: bool,
}

impl FakeResolver {
    pub fn fixed(resolution: WheelConfigResolution) -> Self {
        let resolver = Self::default();
        resolver.lock().fixed = Some(resolution);
        resolver
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ResolverState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_default(&self, model: WheelModel, settings: RuntimeSettings) {
        self.lock().defaults.insert(model, settings);
    }

    pub fn requests(&self) -> Vec<WheelIdentityRequest> {
        self.lock().requests.clone()
    }

    pub fn removed(&self) -> Vec<ConfigurationId> {
        self.lock().removed.clone()
    }
}

impl WheelConfigResolver for FakeResolver {
    fn resolve(&self, request: &WheelIdentityRequest) -> WheelConfigResolution {
        let mut state = self.lock();
        state.requests.push(request.clone());
        if let Some(fixed) = state.fixed {
            return fixed;
        }
        state.next += 1;
        WheelConfigResolution {
            configuration: ConfigurationId(Uuid::from_u128(0xC0F1_0000 + state.next)),
            conflict: false,
        }
    }

    fn default_settings(
        &self,
        _configuration: ConfigurationId,
        model: WheelModel,
        _display_name: &str,
    ) -> RuntimeSettings {
        self.lock()
            .defaults
            .get(&model)
            .copied()
            .unwrap_or(RuntimeSettings::DEFAULT)
    }

    fn remove_configuration(&self, configuration: ConfigurationId) -> bool {
        let mut state = self.lock();
        state.removed.push(configuration);
        !state.refuse_removal
    }
}

/// Fakes shared by a test.
pub struct Fixture {
    pub enumerator: FakeEnumerator,
    pub factory: FakeTransportFactory,
    pub calibration: FakeCalibrationMonitor,
    pub notifications: FakeNotificationSource,
    pub link: Arc<RecordingLink>,
    pub resolver: Arc<FakeResolver>,
    pub diagnostics: MemoryDiagnostics,
}

impl Fixture {
    pub fn new(enumerator: FakeEnumerator) -> Self {
        Self::with_resolver(enumerator, FakeResolver::default())
    }

    pub fn with_resolver(enumerator: FakeEnumerator, resolver: FakeResolver) -> Self {
        Self {
            enumerator,
            factory: FakeTransportFactory::new(),
            calibration: FakeCalibrationMonitor::succeeding(),
            notifications: FakeNotificationSource::new(),
            link: Arc::new(RecordingLink::default()),
            resolver: Arc::new(resolver),
            diagnostics: MemoryDiagnostics::new(),
        }
    }

    pub fn sequence(lists: Vec<Vec<HidDeviceInfo>>) -> Self {
        Self::new(FakeEnumerator::with_sequence(lists))
    }

    pub fn backend(&self) -> HidBackend {
        HidBackend {
            enumerator: Arc::new(self.enumerator.clone()),
            transports: Arc::new(self.factory.clone()),
            calibration: Arc::new(self.calibration.clone()),
        }
    }

    pub fn inline(&self) -> InlineDriver {
        self.inline_with(test_options())
    }

    pub fn inline_with(&self, options: DeviceOptions) -> InlineDriver {
        InlineDriver::new(
            options,
            self.backend(),
            self.link.clone(),
            self.resolver.clone(),
            Arc::new(self.diagnostics.clone()),
        )
    }

    pub fn spawn(&self, options: DeviceOptions, clock: &ManualClock) -> DeviceManagerHandle {
        let handle = DeviceManagerHandle::spawn(DeviceManagerConfig {
            options,
            backend: self.backend(),
            notifications: Arc::new(self.notifications.clone()),
            link: self.link.clone(),
            resolver: self.resolver.clone(),
            diagnostics: Arc::new(self.diagnostics.clone()),
            clock: Arc::new(clock.clone()),
        })
        .expect("spawn the device manager");
        // Tests always call `shutdown()` explicitly; the clone in the sink
        // would otherwise keep the handle alive.
        let sink = handle.clone();
        self.link
            .set_fault_sink(move |attach| sink.report_output_fault(attach));
        handle
    }

    /// Successful writes (interrupt path) to `path`.
    pub fn writes(&self, path: &str) -> Vec<Vec<u8>> {
        self.factory
            .log()
            .for_device(path)
            .into_iter()
            .filter(|r| r.path == OutputPath::Write && r.outcome.is_ok())
            .map(|r| r.report)
            .collect()
    }

    /// Successful `set_output_report` reports to `path`.
    pub fn set_reports(&self, path: &str) -> Vec<Vec<u8>> {
        self.factory
            .log()
            .for_device(path)
            .into_iter()
            .filter(|r| r.path == OutputPath::SetOutput && r.outcome.is_ok())
            .map(|r| r.report)
            .collect()
    }

    /// Paths of every transport opened, in order.
    pub fn opened_paths(&self) -> Vec<String> {
        self.factory
            .opened()
            .into_iter()
            .map(|t| t.device.path)
            .collect()
    }
}

/// Asserts, from the ordered open and output logs (not from counters read at
/// an arbitrary moment), that every transport of `old_path` was closed and
/// that its last report preceded the first report to `new_path`.
pub fn assert_old_closed_before_new(fixture: &Fixture, old_path: &str, new_path: &str) {
    let opened = fixture.factory.opened();
    let old: Vec<_> = opened
        .iter()
        .filter(|t| t.device.path == old_path)
        .collect();
    let first_new = opened
        .iter()
        .find(|t| t.device.path == new_path)
        .expect("new wheel opened");
    assert!(old.iter().all(|t| t.dropped), "old transport still open");
    assert!(
        old.iter().all(|t| t.id < first_new.id),
        "old opened after new"
    );
    let records = fixture.factory.log().records();
    let last_old = records
        .iter()
        .filter(|r| r.device_path == old_path)
        .map(|r| r.index)
        .max();
    let first_new_record = records
        .iter()
        .filter(|r| r.device_path == new_path)
        .map(|r| r.index)
        .min();
    if let (Some(last_old), Some(first_new_record)) = (last_old, first_new_record) {
        assert!(
            last_old < first_new_record,
            "old wheel written after the new one"
        );
    }
}

/// Moves the manual clock in 1 ms steps, waking the driver, until `done`
/// holds for the snapshot. Real-time waits are only for thread hand-off.
pub fn drive_until(
    handle: &DeviceManagerHandle,
    clock: &ManualClock,
    mut done: impl FnMut(&DeviceSnapshot) -> bool,
) -> bool {
    for _ in 0..2_000 {
        if done(&handle.snapshot()) {
            return true;
        }
        let revision = handle.revision();
        clock.advance(Micros::from_millis(1));
        handle.wake();
        handle.wait_for_change(revision, Duration::from_millis(5));
    }
    done(&handle.snapshot())
}

/// Waits (bounded, real time) for `done` without moving the clock.
pub fn wait_until(
    handle: &DeviceManagerHandle,
    mut done: impl FnMut(&DeviceSnapshot) -> bool,
) -> bool {
    for _ in 0..1_000 {
        if done(&handle.snapshot()) {
            return true;
        }
        let revision = handle.revision();
        handle.wait_for_change(revision, Duration::from_millis(10));
    }
    done(&handle.snapshot())
}

pub fn id_of(snapshot: &DeviceSnapshot, model: WheelModel) -> DeviceId {
    snapshot
        .candidates
        .iter()
        .find(|c| c.definition.model == model)
        .map(|c| c.device_id)
        .expect("candidate of model")
}
