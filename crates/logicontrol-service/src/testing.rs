// SPDX-License-Identifier: GPL-3.0-or-later

//! An in-process broker for tests in this and other crates (feature
//! `testing`).
//!
//! [`Builder`] starts the real host ([`crate::host::start`]) on
//! `logicontrol_hid::testing` fakes, a temporary data directory and a unique
//! IPC instance, over real named pipes. By default the broker's monotonic
//! clock and its 500 Hz runtime timer are a shared `ManualClock` /
//! `ManualTimer`: broker time (effect playback, owner lease, force-test
//! lease, device timers) moves only when a test calls [`TestBroker::advance`].
//! Real time only paces thread hand-off, and every wait on it is bounded by
//! [`WAIT`]. [`Builder::real_time`] uses the production clock and timer
//! instead.
//!
//! Nothing here touches a physical device, the production pipe names or the
//! real `%LOCALAPPDATA%\LogiControl`. No production code enables this
//! feature.

use crate::config::{HostConfig, HostHid, HostOptions, RuntimeTiming, SoftStop, SteeringSink};
use crate::host::{self, HostHandle, StartError};
use crate::system_info::StaticSystemInfo;
use logicontrol_client::{ControlApi, PipeControlClient};
use logicontrol_common::{
    Clock, ConfigurationId, ManualClock, Micros, MonotonicClock, ignore_poison, lock,
};
use logicontrol_engine::Coordinator;
use logicontrol_hid::HidInputReader;
use logicontrol_hid::testing::{FakeHid, OutputPath, OutputRecord};
use logicontrol_ipc::InstanceName;
use logicontrol_protocol::control::Overview;
use logicontrol_runtime::{ManualTimer, ManualTimerControl};
use logicontrol_store::{NullVersionInfo, WallClock};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use time::OffsetDateTime;

/// Bound for every wait on real threads. Generous, so that a loaded machine
/// never turns a correct test into a failure.
pub const WAIT: Duration = Duration::from_secs(20);

/// Where the manual clock starts.
const CLOCK_START: Micros = Micros::from_secs(1_000);

/// A wall clock that always reads 2024-10-04 00:00 UTC (day 20 000 of the
/// Unix epoch), for stable profile and diagnostic timestamps.
#[derive(Copy, Clone, Debug, Default)]
pub struct FixedWallClock;

impl WallClock for FixedWallClock {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + time::Duration::days(20_000)
    }
}

/// One call on a [`RecordingSteering`] sink.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SteeringEvent {
    /// A steering sample on the `0..=16_383` scale.
    Publish(i32),
    /// The steering position became unknown.
    Clear,
}

/// Records every steering sample and clear the soft-stop feed publishes.
#[derive(Debug, Default)]
pub struct RecordingSteering {
    events: Mutex<Vec<SteeringEvent>>,
    changed: Condvar,
}

impl RecordingSteering {
    /// Every call so far, in order.
    pub fn events(&self) -> Vec<SteeringEvent> {
        lock(&self.events).clone()
    }

    /// Waits up to `timeout` until `predicate` holds for the calls so far;
    /// returns whether it does.
    pub fn wait_until(
        &self,
        timeout: Duration,
        mut predicate: impl FnMut(&[SteeringEvent]) -> bool,
    ) -> bool {
        let events = lock(&self.events);
        let (events, _) = ignore_poison(self.changed.wait_timeout_while(
            events,
            timeout,
            |events| !predicate(events),
        ));
        predicate(&events)
    }
}

impl SteeringSink for RecordingSteering {
    fn publish(&self, raw_position: i32) {
        lock(&self.events).push(SteeringEvent::Publish(raw_position));
        self.changed.notify_all();
    }

    fn clear(&self) {
        lock(&self.events).push(SteeringEvent::Clear);
        self.changed.notify_all();
    }
}

/// Host options for tests: no debounce or settle delays, generous internal
/// timeouts (a loaded machine), normal thread priority.
pub fn test_options() -> HostOptions {
    let mut options = HostOptions::default();
    options.device.rescan_debounce = Duration::ZERO;
    options.device.native_mode_settle_delay = Duration::ZERO;
    options.device.native_mode_poll_interval = Duration::ZERO;
    options.device.select_timeout = Duration::from_secs(10);
    options.device.output_ready_timeout = Duration::from_secs(5);
    options.raise_priority = false;
    options.runtime_invoke_timeout = Duration::from_secs(5);
    options.emergency_stop_timeout = Duration::from_secs(5);
    options.cleanup_timeout = Duration::from_secs(10);
    options.drain_timeout = Duration::from_secs(5);
    options.runtime_shutdown_flush_timeout = Duration::from_secs(5);
    options.pump_write_timeout = Duration::from_secs(2);
    options
}

/// Configures a [`TestBroker`]. Every field has a test default.
pub struct Builder {
    /// The fake HID backend the broker uses.
    pub hid: FakeHid,
    /// `Some`: soft stop on, every steering sample also recorded here.
    pub soft_stop: Option<Arc<RecordingSteering>>,
    /// Host options; [`test_options`] by default.
    pub options: HostOptions,
    /// IPC instance; a fresh unique one by default.
    pub instance: Option<InstanceName>,
    /// Data directory; a fresh temporary one by default.
    pub dir: Option<Arc<TempDir>>,
    /// Production clock and timer instead of manual time.
    pub real_time: bool,
    /// Input reader instead of `hid.input` (for readers the fakes do not offer).
    pub input: Option<Arc<dyn HidInputReader>>,
}

impl Builder {
    /// A builder over `hid` with every default.
    pub fn new(hid: FakeHid) -> Self {
        Self {
            hid,
            soft_stop: None,
            options: test_options(),
            instance: None,
            dir: None,
            real_time: false,
            input: None,
        }
    }

    /// Soft stop on; every steering sample and clear also goes to `observer`.
    pub fn soft_stop(mut self, observer: Arc<RecordingSteering>) -> Self {
        self.soft_stop = Some(observer);
        self
    }

    /// Changes the host options.
    pub fn options(mut self, change: impl FnOnce(&mut HostOptions)) -> Self {
        change(&mut self.options);
        self
    }

    /// Reuses an instance name (a broker restarted on the same pipes).
    pub fn instance(mut self, instance: InstanceName) -> Self {
        self.instance = Some(instance);
        self
    }

    /// Reuses a data directory (a broker restarted on the same profile store).
    pub fn dir(mut self, dir: Arc<TempDir>) -> Self {
        self.dir = Some(dir);
        self
    }

    /// Production runtime timing (monotonic clock, waitable timer).
    pub fn real_time(mut self) -> Self {
        self.real_time = true;
        self
    }

    /// Reads input through `reader` instead of the fake's own reader.
    pub fn input_reader(mut self, reader: Arc<dyn HidInputReader>) -> Self {
        self.input = Some(reader);
        self
    }

    /// Starts the broker; on failure hands back the error and the fake HID
    /// (so a test can check that nothing touched it).
    pub fn try_start(self) -> Result<TestBroker, (StartError, FakeHid)> {
        let clock = ManualClock::new(CLOCK_START);
        let (timer, timer_control) = ManualTimer::new(clock.clone());
        let dir = match self.dir {
            Some(dir) => dir,
            None => Arc::new(tempfile::tempdir().expect("a temporary data directory")),
        };
        let instance = self
            .instance
            .unwrap_or_else(logicontrol_ipc::testing::unique_instance);
        let hid = HostHid {
            enumerator: Arc::new(self.hid.enumerator.clone()),
            transports: Arc::new(self.hid.transports.clone()),
            calibration: Arc::new(self.hid.calibration.clone()),
            input: self
                .input
                .unwrap_or_else(|| Arc::new(self.hid.input.clone())),
            notifications: Arc::new(self.hid.notifications.clone()),
        };
        let (broker_clock, timing): (Arc<dyn Clock>, RuntimeTiming) = if self.real_time {
            (Arc::new(MonotonicClock::new()), RuntimeTiming::Production)
        } else {
            let manual: Arc<dyn Clock> = Arc::new(clock.clone());
            (
                Arc::clone(&manual),
                RuntimeTiming::Custom {
                    clock: manual,
                    timer: Box::new(timer),
                },
            )
        };
        let mut config = HostConfig::new(hid, dir.path(), broker_clock);
        config.fake_hid = true;
        config.instance = Some(instance.clone());
        config.wall_clock = Arc::new(FixedWallClock);
        config.version_info = Arc::new(NullVersionInfo);
        config.system_info = Arc::new(StaticSystemInfo {
            operating_system: "Test OS".into(),
            memory_integrity_enabled: Some(true),
        });
        if let Some(observer) = &self.soft_stop {
            config.soft_stop = SoftStop::On {
                observer: Some(Arc::clone(observer) as Arc<dyn SteeringSink>),
            };
        }
        config.runtime_timing = timing;
        config.options = self.options;
        match host::start(config) {
            Ok(host) => Ok(TestBroker {
                host: Some(host),
                hid: self.hid,
                clock,
                timer: timer_control,
                instance,
                observer: self.soft_stop,
                dir,
                real_time: self.real_time,
            }),
            Err(error) => Err((error, self.hid)),
        }
    }

    /// Starts the broker; panics when it does not start.
    pub fn start(self) -> TestBroker {
        match self.try_start() {
            Ok(broker) => broker,
            Err((error, _)) => panic!("the broker did not start: {error}"),
        }
    }
}

/// A running in-process broker and its fakes. Dropping it shuts the broker
/// down (after printing its diagnostics when the test is failing).
pub struct TestBroker {
    /// The host; `None` after [`Self::shutdown`].
    pub host: Option<HostHandle>,
    /// The fake HID backend.
    pub hid: FakeHid,
    /// Broker time (unused with [`Builder::real_time`]).
    pub clock: ManualClock,
    /// Moves broker time ([`Self::advance`]).
    pub timer: ManualTimerControl,
    /// The IPC instance the pipes are named after.
    pub instance: InstanceName,
    /// The steering observer when soft stop is on.
    pub observer: Option<Arc<RecordingSteering>>,
    /// The data directory, kept alive with the broker.
    pub dir: Arc<TempDir>,
    /// Whether the broker runs on production timing.
    pub real_time: bool,
}

impl TestBroker {
    /// The synthetic Driving Force GT (`fake-hid`), attached and ready.
    pub fn synthetic() -> Self {
        let broker = Builder::new(FakeHid::synthetic_wheel()).start();
        broker.wait_ready();
        broker
    }

    /// The running host; panics after [`Self::shutdown`].
    pub fn host(&self) -> &HostHandle {
        self.host.as_ref().expect("the broker was shut down")
    }

    /// Waits until a wheel is attached and ready.
    pub fn wait_ready(&self) {
        assert!(
            self.host().wait_for_devices(WAIT, |s| s.ready),
            "the wheel did not become ready: {:?}",
            self.host().device_snapshot()
        );
    }

    /// Waits until no wheel is ready.
    pub fn wait_not_ready(&self) {
        assert!(
            self.host().wait_for_devices(WAIT, |s| !s.ready),
            "the wheel stayed ready"
        );
    }

    /// Waits until the broker has no provider session left.
    pub fn wait_no_sessions(&self) {
        assert!(
            eventually(|| self.host().cached_status().session_count == 0),
            "provider sessions left: {:?}",
            self.host().cached_status()
        );
    }

    /// The selected wheel's configuration ID.
    pub fn wheel(&self) -> ConfigurationId {
        self.host()
            .device_snapshot()
            .selected()
            .expect("a selected wheel")
            .configuration_id
    }

    /// A control client (the UI's) on this broker.
    pub fn control(&self) -> PipeControlClient {
        let mut client = PipeControlClient::connect(Some(&self.instance)).expect("control client");
        client.set_request_deadline(WAIT);
        client
    }

    /// The full overview through `control`.
    pub fn overview(&self, control: &mut PipeControlClient) -> Overview {
        control
            .overview(None)
            .expect("overview")
            .expect("a full overview")
    }

    /// Every output attempt, in order.
    pub fn records(&self) -> Vec<OutputRecord> {
        self.hid.transports.log().records()
    }

    /// Successful `WriteFile` (interrupt OUT) reports, in order.
    pub fn writes(&self) -> Vec<Vec<u8>> {
        self.hid.transports.log().reports(OutputPath::Write)
    }

    /// Successful `HidD_SetOutputReport` reports, in order.
    pub fn set_outputs(&self) -> Vec<Vec<u8>> {
        self.hid.transports.log().reports(OutputPath::SetOutput)
    }

    /// Successful writes to `device_path`, in order.
    pub fn writes_to(&self, device_path: &str) -> Vec<Vec<u8>> {
        self.hid
            .transports
            .log()
            .for_device(device_path)
            .into_iter()
            .filter(|r| r.path == OutputPath::Write && r.outcome.is_ok())
            .map(|r| r.report)
            .collect()
    }

    /// Waits up to [`WAIT`] until the successful-write log satisfies
    /// `predicate`; returns whether it does.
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

    /// Advances broker time (runtime and device manager) by `span`.
    pub fn advance(&self, span: Micros) {
        assert!(!self.real_time, "advance() on a real-time broker");
        let now = self.clock.now().saturating_add(span);
        self.timer.set_clock(now);
    }

    /// Current broker time.
    pub fn now(&self) -> Micros {
        self.clock.now()
    }

    /// Ordered shutdown; returns the stopped host for inspection.
    pub fn shutdown(&mut self) -> HostHandle {
        let host = self.host.take().expect("already shut down");
        host.shutdown();
        host
    }

    /// Shuts down and checks what every scenario must end with: the last
    /// successful write to each opened wheel is a firmware StopAll, every
    /// transport was dropped, every broker thread was joined, no connection
    /// is left, and nothing is written afterwards.
    pub fn finish(mut self) {
        let host = self.shutdown();
        assert!(host.is_shut_down());
        let log = self.hid.transports.log();
        for transport in self.hid.transports.opened() {
            assert!(
                transport.dropped,
                "transport {} was not dropped",
                transport.id
            );
            let writes: Vec<_> = log
                .for_device(&transport.device.path)
                .into_iter()
                .filter(|r| r.path == OutputPath::Write && r.outcome.is_ok())
                .map(|r| r.report)
                .collect();
            if let Some(last) = writes.last() {
                assert_eq!(
                    last.get(1),
                    Some(&0xF3),
                    "last write to {} is not StopAll: {last:02x?}",
                    transport.device.path
                );
            }
        }
        assert_eq!(
            host.thread_stats().live(),
            0,
            "broker threads left: {:?}",
            host.thread_stats()
        );
        assert_eq!(host.open_connections(), 0);
        let count = log.len();
        assert!(
            !log.wait_until(Duration::from_millis(50), |r| r.len() != count),
            "output after shutdown"
        );
    }
}

impl Drop for TestBroker {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let Some(host) = &self.host
        {
            // Context for a failed assertion: the broker's own account.
            for entry in host.diagnostics().iter().rev() {
                eprintln!(
                    "broker diagnostic: [{:?}] {}: {}",
                    entry.severity, entry.area, entry.message
                );
            }
        }
        if let Some(host) = self.host.take() {
            host.shutdown();
        }
    }
}

impl HostHandle {
    /// Makes the runtime thread panic inside a command, which is the
    /// runtime's internal-failure path (fail-safe StopAll, `RuntimeFaulted`).
    pub fn inject_runtime_panic(&self) {
        let _ = self.service().runtime.handle().invoke(
            |_: &mut Coordinator, _| -> () { panic!("injected runtime fault (test hook)") },
            Duration::from_secs(5),
        );
    }
}

/// Polls `check` every 5 ms until it holds or [`WAIT`] passes; returns
/// whether it held.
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

/// The test executable's own path, normalised as the broker records a
/// provider running in this process.
pub fn own_executable() -> String {
    let path = std::env::current_exe().expect("current_exe");
    logicontrol_store::normalize_executable_path(path.to_str().expect("UTF-8 path"))
        .expect("normalisable path")
}

/// Whether the broker logged a diagnostic in `area` containing `fragment`.
pub fn has_diagnostic(host: &HostHandle, area: &str, fragment: &str) -> bool {
    host.diagnostics()
        .iter()
        .any(|entry| entry.area == area && entry.message.contains(fragment))
}
