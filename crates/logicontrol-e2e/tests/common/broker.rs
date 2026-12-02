// SPDX-License-Identifier: GPL-3.0-or-later

//! The real broker service (`logicontrol_service::host::start`), in-process,
//! on `logicontrol_hid::testing` fakes, a temporary data directory and a
//! unique IPC instance.
//!
//! By default the broker's monotonic clock and its 500 Hz runtime timer are a
//! shared `ManualClock` / `ManualTimer`: broker time (effect playback, owner
//! lease, force-test lease, device timers) moves only when a test calls
//! [`Broker::advance`]. Real time only paces thread hand-off, and every wait
//! on it is a bounded wait for an observable condition (the ordered HID
//! output log, the device snapshot, a control reply). [`Builder::real_time`]
//! uses the production clock and timer instead, for the one test that needs
//! the DLL's real heartbeat against the real lease.

use super::{WAIT, eventually, set_instance_env, unique_instance};
use logicontrol_client::{ControlApi, PipeControlClient};
use logicontrol_common::{Clock, ConfigurationId, ManualClock, Micros, MonotonicClock};
use logicontrol_hid::testing::{FakeHid, OutputPath, OutputRecord};
use logicontrol_ipc::InstanceName;
use logicontrol_protocol::control::Overview;
use logicontrol_runtime::{ManualTimer, ManualTimerControl};
use logicontrol_service::{
    HostConfig, HostHandle, HostHid, HostOptions, RuntimeTiming, SoftStop, StaticSystemInfo,
    SteeringSink, host,
};
use logicontrol_store::{NullVersionInfo, WallClock};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use time::OffsetDateTime;

pub struct FixedWallClock;

impl WallClock for FixedWallClock {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + time::Duration::days(20_000)
    }
}

/// Host options for tests: no debounce or settle delays, generous internal
/// timeouts (CPU contention), normal thread priority.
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

/// One steering-sink call (soft stop).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SteeringEvent {
    Publish(i32),
    Clear,
}

/// Records every steering sample and clear the soft-stop feed publishes.
#[derive(Default)]
pub struct RecordingSteering {
    events: Mutex<Vec<SteeringEvent>>,
    changed: Condvar,
}

impl RecordingSteering {
    pub fn events(&self) -> Vec<SteeringEvent> {
        self.events.lock().unwrap().clone()
    }

    pub fn wait_until(&self, mut predicate: impl FnMut(&[SteeringEvent]) -> bool) -> bool {
        let events = self.events.lock().unwrap();
        let (events, _) = self
            .changed
            .wait_timeout_while(events, WAIT, |events| !predicate(events))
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

pub struct Builder {
    pub hid: FakeHid,
    pub soft_stop: bool,
    pub observer: Option<Arc<RecordingSteering>>,
    pub options: HostOptions,
    pub instance: Option<InstanceName>,
    pub dir: Option<Arc<tempfile::TempDir>>,
    pub real_time: bool,
    pub clock_start: Micros,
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
            real_time: false,
            clock_start: Micros::from_secs(1_000),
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

    /// Reuse an instance name (a broker restarted on the same pipes).
    pub fn instance(mut self, instance: InstanceName) -> Self {
        self.instance = Some(instance);
        self
    }

    /// Reuse a data directory (a broker restarted on the same profile store).
    pub fn dir(mut self, dir: Arc<tempfile::TempDir>) -> Self {
        self.dir = Some(dir);
        self
    }

    /// Production runtime timing (QPC clock, waitable timer).
    pub fn real_time(mut self) -> Self {
        self.real_time = true;
        self
    }

    /// Starts the broker and points the provider DLL at its instance.
    pub fn start(self) -> Broker {
        let clock = ManualClock::new(self.clock_start);
        let (timer, timer_control) = ManualTimer::new(clock.clone());
        let dir = self
            .dir
            .unwrap_or_else(|| Arc::new(tempfile::tempdir().expect("temp dir")));
        let instance = self.instance.unwrap_or_else(unique_instance);
        set_instance_env(&instance);
        let hid = HostHid {
            enumerator: Arc::new(self.hid.enumerator.clone()),
            transports: Arc::new(self.hid.transports.clone()),
            calibration: Arc::new(self.hid.calibration.clone()),
            input: Arc::new(self.hid.input.clone()),
            notifications: Arc::new(self.hid.notifications.clone()),
        };
        let (shared_clock, timing): (Arc<dyn Clock>, RuntimeTiming) = if self.real_time {
            let monotonic: Arc<dyn Clock> = Arc::new(MonotonicClock::new());
            (monotonic, RuntimeTiming::Production)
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
        let mut config = HostConfig::new(hid, dir.path(), shared_clock);
        config.fake_hid = true;
        config.instance = Some(instance.clone());
        config.wall_clock = Arc::new(FixedWallClock);
        config.version_info = Arc::new(NullVersionInfo);
        config.system_info = Arc::new(StaticSystemInfo {
            operating_system: "Test OS".into(),
            memory_integrity_enabled: Some(true),
        });
        if self.soft_stop {
            config.soft_stop = SoftStop::On {
                observer: self
                    .observer
                    .clone()
                    .map(|observer| observer as Arc<dyn SteeringSink>),
            };
        }
        config.runtime_timing = timing;
        config.options = self.options;
        let host = match host::start(config) {
            Ok(host) => host,
            Err(error) => panic!("the broker did not start: {error}"),
        };
        Broker {
            host: Some(host),
            hid: self.hid,
            clock,
            timer: timer_control,
            instance,
            observer: self.observer,
            dir,
            real_time: self.real_time,
        }
    }
}

/// A running broker and its fakes.
pub struct Broker {
    pub host: Option<HostHandle>,
    pub hid: FakeHid,
    pub clock: ManualClock,
    pub timer: ManualTimerControl,
    pub instance: InstanceName,
    pub observer: Option<Arc<RecordingSteering>>,
    pub dir: Arc<tempfile::TempDir>,
    pub real_time: bool,
}

impl Broker {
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

    pub fn wait_not_ready(&self) {
        assert!(
            self.host().wait_for_devices(WAIT, |s| !s.ready),
            "the wheel stayed ready"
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

    /// Waits until the successful-write log satisfies `predicate`.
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

    /// Waits until the write log, from index `mark` on, satisfies `predicate`;
    /// panics with the log otherwise.
    pub fn expect_writes(
        &self,
        mark: usize,
        what: &str,
        mut predicate: impl FnMut(&[Vec<u8>]) -> bool,
    ) {
        let ok = self.wait_writes(|w| w.len() >= mark && predicate(&w[mark..]));
        assert!(
            ok,
            "{what}: writes since {mark}: {:02x?}",
            &self.writes()[mark.min(self.writes().len())..]
        );
    }

    /// Waits until the writes from `mark` on that change the wheel's state
    /// (see [`super::effective_since`]) are exactly `expected`.
    pub fn expect_changes(&self, mark: usize, what: &str, expected: &[Vec<u8>]) {
        let ok = self.wait_writes(|w| super::effective_since(w, mark) == expected);
        assert!(
            ok,
            "{what}: expected {expected:02x?}, got {:02x?}",
            super::effective_since(&self.writes(), mark)
        );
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

    /// Shuts down and checks the lifecycle invariants every scenario must end
    /// with: the last successful write to each attached wheel is a firmware
    /// StopAll, every transport was dropped, every broker thread was joined,
    /// and nothing is written afterwards.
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
                    last[1], 0xF3,
                    "last write to {} is not StopAll: {:02x?}",
                    transport.device.path, last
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

impl Drop for Broker {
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

/// The test executable's own path as the broker records providers (the
/// provider DLL runs inside this process).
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

/// Waits until the broker has no provider session left.
pub fn wait_no_sessions(broker: &Broker) {
    assert!(
        eventually(|| broker.host().cached_status().session_count == 0),
        "provider sessions left: {:?}",
        broker.host().cached_status()
    );
}

/// The path of a temp directory (for diagnostics in assertions).
pub fn dir_of(broker: &Broker) -> &Path {
    broker.dir.path()
}
