// SPDX-License-Identifier: GPL-3.0-or-later

//! Hosts the real service in-process with `logicontrol_hid::testing` fakes, a
//! temp data directory, a unique IPC instance, real named pipes, a manual
//! clock and a manual runtime timer.

#![allow(dead_code)]

use logicontrol_client::{ControlApi, PipeControlClient};
use logicontrol_common::{Clock, ManualClock, Micros};
use logicontrol_engine::{Coordinator, Mixer};
use logicontrol_hid::report::format_command;
use logicontrol_hid::testing::{FakeHid, OutputPath, OutputRecord};
use logicontrol_ipc::{ClientConnection, ConnectError, InstanceName, PipeName, Response};
use logicontrol_protocol::catalog::definition;
use logicontrol_protocol::ipc::hello::HelloRequest;
use logicontrol_protocol::ipc::provider::{EffectRequest, ProviderRequest, StartEffectRequest};
use logicontrol_protocol::ipc::{Arch, PROTOCOL_MINOR, ResultCode, Role};
use logicontrol_protocol::{
    ClassicWheelProtocol, EffectCommon, EffectDefinition, EffectParameters, EffectUpdateMask,
    FirmwareSlot, FirmwareSlotOperation, LogitechCommand, WheelModel,
};
use logicontrol_runtime::{ManualTimer, ManualTimerControl};
use logicontrol_service::{
    HostConfig, HostHandle, HostHid, HostOptions, RuntimeTiming, StaticSystemInfo, SteeringSink,
    host,
};
use logicontrol_store::{NullVersionInfo, WallClock};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use time::OffsetDateTime;

/// Generous bound for waits on real threads (CPU contention in stress runs).
pub const WAIT: Duration = Duration::from_secs(20);
pub const DFGT_PATH: &str = "fake-hid";

pub struct FixedWallClock;

impl WallClock for FixedWallClock {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + time::Duration::days(20_000)
    }
}

/// One steering-sink call.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SteeringEvent {
    Publish(i32),
    Clear,
}

#[derive(Default)]
pub struct RecordingSteering {
    events: Mutex<Vec<SteeringEvent>>,
    changed: Condvar,
}

impl RecordingSteering {
    pub fn events(&self) -> Vec<SteeringEvent> {
        self.events.lock().unwrap().clone()
    }

    pub fn wait_until(
        &self,
        timeout: Duration,
        mut predicate: impl FnMut(&[SteeringEvent]) -> bool,
    ) -> bool {
        let events = self.events.lock().unwrap();
        let (events, _) = self
            .changed
            .wait_timeout_while(events, timeout, |events| !predicate(events))
            .unwrap();
        predicate(&events)
    }
}

impl SteeringSink for RecordingSteering {
    fn publish(&self, raw_position: i32) {
        self.events
            .lock()
            .unwrap()
            .push(SteeringEvent::Publish(raw_position));
        self.changed.notify_all();
    }

    fn clear(&self) {
        self.events.lock().unwrap().push(SteeringEvent::Clear);
        self.changed.notify_all();
    }
}

pub fn test_options() -> HostOptions {
    let mut options = HostOptions::default();
    options.device.rescan_debounce = Micros::ZERO;
    options.device.native_mode_settle_delay = Micros::ZERO;
    options.device.native_mode_poll_interval = Micros::ZERO;
    options.device.select_timeout = Micros::from_secs(10);
    options.device.output_ready_timeout = Micros::from_secs(5);
    options.raise_priority = false;
    options.runtime_invoke_timeout = Duration::from_secs(5);
    options.emergency_stop_timeout = Duration::from_secs(5);
    options.cleanup_timeout = Duration::from_secs(10);
    options.drain_timeout = Duration::from_secs(5);
    options.runtime_shutdown_flush_timeout = Duration::from_secs(5);
    options.pump_write_timeout = Duration::from_secs(2);
    options
}

pub struct Builder {
    pub hid: FakeHid,
    pub soft_stop: bool,
    pub observer: Option<Arc<RecordingSteering>>,
    pub options: HostOptions,
    pub instance: Option<InstanceName>,
    pub dir: Option<tempfile::TempDir>,
}

impl Builder {
    pub fn new(hid: FakeHid) -> Self {
        Self {
            hid,
            soft_stop: false,
            observer: None,
            options: test_options(),
            instance: None,
            dir: None,
        }
    }

    pub fn soft_stop(mut self, observer: Arc<RecordingSteering>) -> Self {
        self.soft_stop = true;
        self.observer = Some(observer);
        self
    }

    pub fn options(mut self, change: impl FnOnce(&mut HostOptions)) -> Self {
        change(&mut self.options);
        self
    }

    pub fn try_start(self) -> Result<Harness, (host::StartError, FakeHid)> {
        let clock = ManualClock::new(Micros::from_secs(1_000));
        let (timer, timer_control) = ManualTimer::new(clock.clone());
        let dir = self.dir.unwrap_or_else(|| tempfile::tempdir().unwrap());
        let instance = self
            .instance
            .unwrap_or_else(logicontrol_ipc::testing::unique_instance);
        let hid = HostHid {
            enumerator: Arc::new(self.hid.enumerator.clone()),
            transports: Arc::new(self.hid.transports.clone()),
            calibration: Arc::new(self.hid.calibration.clone()),
            input: Arc::new(self.hid.input.clone()),
            notifications: Arc::new(self.hid.notifications.clone()),
        };
        let shared_clock: Arc<dyn Clock> = Arc::new(clock.clone());
        let mut config = HostConfig::new(hid, dir.path(), Arc::clone(&shared_clock));
        config.fake_hid = true;
        config.instance = Some(instance.clone());
        config.wall_clock = Arc::new(FixedWallClock);
        config.version_info = Arc::new(NullVersionInfo);
        config.system_info = Arc::new(StaticSystemInfo {
            operating_system: "Test OS".into(),
            memory_integrity_enabled: Some(true),
        });
        config.soft_stop_enabled = self.soft_stop;
        config.steering_observer = self.observer.clone().map(|o| o as Arc<dyn SteeringSink>);
        config.runtime_timing = RuntimeTiming::Custom {
            clock: shared_clock,
            timer: Box::new(timer),
        };
        config.options = self.options;
        match host::start(config) {
            Ok(host) => Ok(Harness {
                host: Some(host),
                hid: self.hid,
                clock,
                timer: timer_control,
                instance,
                observer: self.observer,
                dir,
            }),
            Err(error) => Err((error, self.hid)),
        }
    }

    pub fn start(self) -> Harness {
        match self.try_start() {
            Ok(harness) => harness,
            Err((error, _)) => panic!("host did not start: {error}"),
        }
    }
}

pub struct Harness {
    pub host: Option<HostHandle>,
    pub hid: FakeHid,
    pub clock: ManualClock,
    pub timer: ManualTimerControl,
    pub instance: InstanceName,
    pub observer: Option<Arc<RecordingSteering>>,
    pub dir: tempfile::TempDir,
}

impl Harness {
    /// The synthetic DFGT (`fake-hid`), attached and ready.
    pub fn synthetic() -> Self {
        let harness = Builder::new(FakeHid::synthetic_wheel()).start();
        harness.wait_ready();
        harness
    }

    pub fn host(&self) -> &HostHandle {
        self.host.as_ref().unwrap()
    }

    pub fn wait_ready(&self) {
        assert!(
            self.host().wait_for_devices(WAIT, |s| s.ready),
            "the wheel did not become ready: {:?}",
            self.host().device_snapshot()
        );
    }

    pub fn wait_not_ready(&self) {
        assert!(self.host().wait_for_devices(WAIT, |s| !s.ready));
    }

    pub fn control(&self) -> PipeControlClient {
        let mut client = PipeControlClient::connect(Some(self.instance.as_str())).unwrap();
        client.set_request_deadline(WAIT);
        client
    }

    pub fn provider(&self) -> FakeProvider {
        FakeProvider::connect(&self.instance).unwrap()
    }

    pub fn try_provider(&self) -> Result<FakeProvider, ConnectError> {
        FakeProvider::connect(&self.instance)
    }

    /// Successful Write reports, in order.
    pub fn writes(&self) -> Vec<Vec<u8>> {
        self.hid.transports.log().reports(OutputPath::Write)
    }

    pub fn records(&self) -> Vec<OutputRecord> {
        self.hid.transports.log().records()
    }

    /// Waits until the write log satisfies `predicate`.
    pub fn wait_writes(&self, mut predicate: impl FnMut(&[Vec<u8>]) -> bool) -> bool {
        self.hid.transports.log().wait_until(WAIT, |records| {
            let writes: Vec<Vec<u8>> = records
                .iter()
                .filter(|r| r.path == OutputPath::Write && r.outcome.is_ok())
                .map(|r| r.report.clone())
                .collect();
            predicate(&writes)
        })
    }

    /// Advances the manual clock (runtime and devices) by `span`.
    pub fn advance(&self, span: Micros) {
        let now = self.clock.now().saturating_add(span);
        self.timer.set_clock(now);
    }

    pub fn shutdown(&mut self) -> HostHandle {
        let host = self.host.take().unwrap();
        host.shutdown();
        host
    }
}

/// Polls `check` until it returns true or [`WAIT`] passes.
pub fn eventually(mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + WAIT;
    loop {
        if check() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(host) = self.host.take() {
            host.shutdown();
        }
    }
}

// ------------------------------------------------------------- reports

pub fn dfgt() -> ClassicWheelProtocol {
    ClassicWheelProtocol::new(definition(WheelModel::DrivingForceGT)).unwrap()
}

pub fn framed(command: LogitechCommand) -> Vec<u8> {
    format_command(&command, 0, 8).unwrap()
}

pub fn stop_all() -> Vec<u8> {
    framed(dfgt().stop_all())
}

pub fn is_stop_all(report: &[u8]) -> bool {
    report == stop_all().as_slice()
}

/// The slot-0 report a constant effect of `magnitude` produces on a DFGT
/// with default settings, computed by the engine itself.
pub fn expected_constant_start(magnitude: i32) -> Vec<u8> {
    let mut coordinator = Coordinator::default();
    let now = Micros(0);
    coordinator.set_device_ready(now, true);
    let session = coordinator.open_session(now, None).unwrap();
    let handle = coordinator
        .upsert_effect(
            now,
            session,
            0,
            EffectUpdateMask::ALL,
            &constant(magnitude),
            false,
        )
        .unwrap();
    coordinator
        .start_effect(now, session, handle, 1, false, false)
        .unwrap();
    let force = coordinator.render(now).software_force;
    assert_ne!(force, 0);
    framed(dfgt().constant(FirmwareSlot::CONSTANT, FirmwareSlotOperation::Start, force))
}

pub fn range_reports(degrees: i32) -> Vec<Vec<u8>> {
    dfgt()
        .range(degrees)
        .unwrap()
        .as_slice()
        .iter()
        .map(|c| framed(*c))
        .collect()
}

/// Whether `haystack` contains `needle` as a contiguous run.
pub fn contains_run(haystack: &[Vec<u8>], needle: &[Vec<u8>]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

pub fn constant(magnitude: i32) -> EffectDefinition {
    EffectDefinition {
        common: EffectCommon {
            duration_us: EffectCommon::INFINITE_DURATION,
            start_delay_us: 0,
            sample_period_us: 0,
            gain: 10_000,
            direction: 10_000,
            envelope: None,
            axis: 0,
        },
        parameters: EffectParameters::Constant { magnitude },
    }
}

// ------------------------------------------------------------- provider

pub fn provider_hello() -> HelloRequest {
    HelloRequest::new(Role::Provider, Arch::current(), PROTOCOL_MINOR, 0, [0; 20])
}

/// A provider DLL stand-in over the real provider pipe.
pub struct FakeProvider {
    pub connection: ClientConnection,
    pub session_id: u64,
}

impl FakeProvider {
    pub fn connect(instance: &InstanceName) -> Result<Self, ConnectError> {
        let name = PipeName::for_current_user(Role::Provider, Some(instance)).unwrap();
        let (connection, hello) = ClientConnection::connect_with_deadline(
            &name,
            &provider_hello(),
            Duration::from_secs(5),
            WAIT,
        )?;
        Ok(Self {
            connection,
            session_id: hello.session_id,
        })
    }

    pub fn send(&mut self, request: &ProviderRequest) -> Response {
        let (opcode, payload) = request.encode().unwrap();
        self.raw(opcode, &payload)
    }

    pub fn raw(&mut self, opcode: u16, payload: &[u8]) -> Response {
        self.connection.request(opcode, payload, WAIT).unwrap()
    }

    pub fn status(&mut self, request: &ProviderRequest) -> ResultCode {
        self.send(request).status
    }

    pub fn bind(&mut self, path: &str) -> ResultCode {
        self.status(&ProviderRequest::BindDevice { path: path.into() })
    }

    /// Creates a constant effect; returns its handle.
    pub fn upsert_constant(&mut self, magnitude: i32) -> Result<u32, ResultCode> {
        let response = self.send(&ProviderRequest::UpsertEffect(EffectRequest::new(
            0,
            EffectUpdateMask::ALL,
            constant(magnitude),
        )));
        if response.status == ResultCode::Ok {
            Ok(u32::from_le_bytes(
                response.payload[..4].try_into().unwrap(),
            ))
        } else {
            Err(response.status)
        }
    }

    pub fn start(&mut self, handle: u32) -> ResultCode {
        self.status(&ProviderRequest::StartEffect(StartEffectRequest {
            handle,
            iterations: 1,
            flags: 0,
        }))
    }

    pub fn stop(&mut self, handle: u32) -> ResultCode {
        self.status(&ProviderRequest::StopEffect { handle })
    }

    /// Bind, upload and start a constant force; returns the handle.
    pub fn play_constant(&mut self, magnitude: i32) -> u32 {
        assert_eq!(self.bind(DFGT_PATH), ResultCode::Ok);
        let handle = self.upsert_constant(magnitude).unwrap();
        assert_eq!(self.start(handle), ResultCode::Ok);
        handle
    }

    pub fn goodbye(self) {
        self.connection.close(WAIT);
    }
}

/// A raw control connection (for payloads the typed client cannot produce).
pub fn raw_control(instance: &InstanceName) -> ClientConnection {
    let name = PipeName::for_current_user(Role::Control, Some(instance)).unwrap();
    let hello = logicontrol_client::control_hello();
    ClientConnection::connect_with_deadline(&name, &hello, Duration::from_secs(5), WAIT)
        .unwrap()
        .0
}

pub fn overview(client: &mut PipeControlClient) -> logicontrol_protocol::control::Overview {
    client.overview(None).unwrap().unwrap()
}

/// The test executable's own path, normalised as the broker sees providers.
pub fn own_executable() -> String {
    let path = std::env::current_exe().unwrap();
    logicontrol_store::normalize_executable_path(path.to_str().unwrap()).unwrap()
}

pub fn has_diagnostic(host: &HostHandle, area: &str, fragment: &str) -> bool {
    host.diagnostics()
        .iter()
        .any(|entry| entry.area == area && entry.message.contains(fragment))
}
