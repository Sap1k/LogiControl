// SPDX-License-Identifier: GPL-3.0-or-later

//! Reading the wheel's input reports: the control-plane input monitor and
//! the soft-stop steering feed.
//!
//! # Input monitor
//!
//! One control connection at a time owns the monitor. Its thread reads the
//! selected wheel's input reports through `HidInputReader` and publishes the
//! latest [`InputSnapshot`]. Snapshot sequence numbers come from one counter
//! for the life of the broker (not from the reader, which restarts at 1 on
//! every open), so `afterSequence` stays meaningful across restarts; every
//! state change (start, report, error, stop) takes a new number. The monitor
//! stops when its owner stops it or disconnects, when the selected wheel
//! changes, on a reader error (reported in `error`) and at shutdown.
//!
//! # Steering feed (soft stop, experimental, off by default)
//!
//! While a wheel is attached and the host runs with soft stop enabled, a feed
//! thread reads that wheel's input reports, takes the steering axis (Generic
//! Desktop X), normalises its logical range to `0..=16_383` and publishes each
//! sample to the steering sink (the runtime's `SteeringInput`).
//!
//! Staleness tracks **reader liveness, not wheel motion**. HID devices often
//! report only when something changes, so a wheel held still against the end
//! stop sends nothing; the coordinator releases the range lock after 100 ms
//! without a sample. Therefore, while the input handle is open and healthy,
//! every read that times out without a new report re-publishes the last known
//! position (reads wait `steering_read_timeout`, 25 ms by default, so the
//! coordinator sees a sample at least about every 25 ms). Before the first
//! report there is nothing to publish. The feed stops publishing and calls
//! `clear()` as soon as a read fails, the device detaches (which includes a
//! wheel-selection change), or the feed is stopped. A reader that hangs inside
//! a read publishes nothing, so the coordinator's own staleness rule releases
//! the lock. Publishing goes through a gate that `stop` closes before it
//! clears the sink, so no sample can follow the clear even if the reader
//! thread is still blocked.
//!
//! The sign convention, the engage/release thresholds and the feel at the end
//! stop are unverified until a hardware run.

use crate::config::SteeringSink;
use crate::failure::Failure;
use crate::service::DeviceView;
use crate::threads::{ThreadCounters, ThreadKind};
use logicontrol_common::lock;
use logicontrol_common::{CancelToken, DeviceId, DiagnosticSink, SessionId, Severity};
use logicontrol_engine::MAXIMUM_RAW_STEERING_POSITION;
use logicontrol_hid::{HidDeviceInfo, HidInputReader, HidInputReport};
use logicontrol_protocol::control::{InputControlValue, InputSnapshot};
use logicontrol_protocol::ipc::{ErrorKind, ResultCode};
use logicontrol_store::{DiagnosticBuffer, WallClock};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use time::OffsetDateTime;

/// Generic Desktop page.
const GENERIC_DESKTOP: u16 = 0x01;
/// Simulation Controls page.
const SIMULATION: u16 = 0x02;
/// How long `stop` waits for a reader thread before leaving it to finish.
const STOP_BOUND: Duration = Duration::from_secs(1);

/// The display name of an input usage.
///
/// Steering, accelerator, brake and clutch are named where the usage
/// identifies them (Generic Desktop X is the wheel; the Simulation Controls
/// page has dedicated usages). Other axes get their generic HID name; the
/// hat switch is named so it can be told apart from the axes.
pub fn axis_name(usage_page: u16, usage: u16) -> String {
    let name = match (usage_page, usage) {
        (GENERIC_DESKTOP, 0x30) | (SIMULATION, 0xC8) => "Steering",
        (SIMULATION, 0xC4) => "Accelerator",
        (SIMULATION, 0xC5) => "Brake",
        (SIMULATION, 0xC6) => "Clutch",
        (GENERIC_DESKTOP, 0x31) => "Y axis",
        (GENERIC_DESKTOP, 0x32) => "Z axis",
        (GENERIC_DESKTOP, 0x33) => "X rotation",
        (GENERIC_DESKTOP, 0x34) => "Y rotation",
        (GENERIC_DESKTOP, 0x35) => "Z rotation",
        (GENERIC_DESKTOP, 0x36) => "Slider",
        (GENERIC_DESKTOP, 0x37) => "Dial",
        (GENERIC_DESKTOP, 0x38) => "Wheel",
        (GENERIC_DESKTOP, 0x39) => "Hat switch",
        _ => return format!("Usage {usage_page:04X}:{usage:04X}"),
    };
    name.to_owned()
}

fn normalize(value: i32, minimum: i32, maximum: i32) -> f64 {
    if maximum <= minimum {
        return 0.0;
    }
    ((f64::from(value) - f64::from(minimum)) / (f64::from(maximum) - f64::from(minimum)))
        .clamp(0.0, 1.0)
}

/// The steering axis (Generic Desktop X) of a report on the `0..=16_383`
/// scale, rounded to nearest; `None` without a usable steering axis.
pub fn steering_position(report: &HidInputReport) -> Option<i32> {
    let value = report
        .values
        .iter()
        .find(|v| v.usage_page == GENERIC_DESKTOP && v.usage == 0x30)?;
    let (minimum, maximum) = (
        i64::from(value.logical_minimum),
        i64::from(value.logical_maximum),
    );
    if maximum <= minimum {
        return None;
    }
    let span = maximum - minimum;
    let offset = i64::from(value.raw_value).clamp(minimum, maximum) - minimum;
    let scale = i64::from(MAXIMUM_RAW_STEERING_POSITION);
    let position = (offset * scale * 2 + span) / (span * 2);
    i32::try_from(position.clamp(0, scale)).ok()
}

/// Signals its receiver when dropped (thread exit, normal or by panic).
struct DoneSignal(Sender<()>);

impl Drop for DoneSignal {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// Cancels, then joins within [`STOP_BOUND`]; returns the handle when the
/// thread did not finish in time.
fn stop_thread(
    cancel: &CancelToken,
    done: &Receiver<()>,
    worker: JoinHandle<()>,
) -> Option<JoinHandle<()>> {
    cancel.cancel();
    match done.recv_timeout(STOP_BOUND) {
        Ok(()) | Err(RecvTimeoutError::Disconnected) => {
            let _ = worker.join();
            None
        }
        Err(RecvTimeoutError::Timeout) => Some(worker),
    }
}

// ------------------------------------------------------------------ monitor

struct MonitorShared {
    snapshot: Mutex<InputSnapshot>,
    sequence: AtomicU64,
}

impl MonitorShared {
    fn update(&self, change: impl FnOnce(&mut InputSnapshot)) {
        let mut snapshot = lock(&self.snapshot);
        change(&mut snapshot);
        snapshot.sequence = self.sequence.fetch_add(1, Ordering::SeqCst) + 1;
    }
}

struct Worker {
    cancel: CancelToken,
    done: Receiver<()>,
    thread: JoinHandle<()>,
}

#[derive(Default)]
struct MonitorState {
    owner: Option<SessionId>,
    worker: Option<Worker>,
    /// Threads that outlived their stop (hung reader); joined at shutdown.
    orphans: Vec<JoinHandle<()>>,
}

/// What a monitor start needs from the service.
pub(crate) struct MonitorStart {
    pub device: HidDeviceInfo,
    pub selected: DeviceId,
    pub devices: Arc<DeviceView>,
    pub counters: Arc<ThreadCounters>,
    pub diagnostics: Arc<DiagnosticBuffer>,
    pub wall_clock: Arc<dyn WallClock>,
}

/// The single-owner input monitor. See the module docs.
pub(crate) struct InputMonitor {
    reader: Arc<dyn HidInputReader>,
    read_timeout: Duration,
    idle_pause: Duration,
    state: Mutex<MonitorState>,
    shared: Arc<MonitorShared>,
}

fn busy() -> Failure {
    Failure::new(
        ResultCode::Conflict,
        ErrorKind::InputMonitorBusy,
        "",
        "another control connection owns the input monitor",
    )
}

impl InputMonitor {
    pub fn new(
        reader: Arc<dyn HidInputReader>,
        read_timeout: Duration,
        idle_pause: Duration,
    ) -> Self {
        Self {
            reader,
            read_timeout,
            idle_pause,
            state: Mutex::new(MonitorState::default()),
            shared: Arc::new(MonitorShared {
                snapshot: Mutex::new(InputSnapshot {
                    is_monitoring: false,
                    sequence: 0,
                    sampled_at: OffsetDateTime::UNIX_EPOCH,
                    axes: Vec::new(),
                    pressed_buttons: Vec::new(),
                    error: None,
                }),
                sequence: AtomicU64::new(0),
            }),
        }
    }

    /// Gives `owner` the monitor for `start.device` and starts reading.
    pub fn start(&self, owner: SessionId, start: MonitorStart) -> Result<(), Failure> {
        let mut state = lock(&self.state);
        match state.owner {
            Some(current) if current != owner => return Err(busy()),
            Some(_)
                if state
                    .worker
                    .as_ref()
                    .is_some_and(|w| !w.thread.is_finished()) =>
            {
                return Ok(());
            }
            _ => {}
        }
        if let Some(worker) = state.worker.take()
            && let Some(orphan) = stop_thread(&worker.cancel, &worker.done, worker.thread)
        {
            state.orphans.push(orphan);
        }
        let now = start.wall_clock.now();
        self.shared.update(|snapshot| {
            snapshot.is_monitoring = true;
            snapshot.sampled_at = now;
            snapshot.axes.clear();
            snapshot.pressed_buttons.clear();
            snapshot.error = None;
        });
        let cancel = CancelToken::new();
        let (sender, done) = mpsc::channel();
        let shared = Arc::clone(&self.shared);
        let reader = Arc::clone(&self.reader);
        let thread_cancel = cancel.clone();
        let (read_timeout, idle_pause) = (self.read_timeout, self.idle_pause);
        let counters = Arc::clone(&start.counters);
        let diagnostics = Arc::clone(&start.diagnostics);
        let spawned = counters.spawn(
            ThreadKind::InputMonitor,
            "logicontrol-input-monitor",
            move || {
                let _done = DoneSignal(sender);
                monitor_main(
                    &shared,
                    reader.as_ref(),
                    &start,
                    &thread_cancel,
                    read_timeout,
                    idle_pause,
                );
            },
        );
        match spawned {
            Ok(thread) => {
                state.owner = Some(owner);
                state.worker = Some(Worker {
                    cancel,
                    done,
                    thread,
                });
                Ok(())
            }
            Err(error) => {
                self.shared.update(|snapshot| {
                    snapshot.is_monitoring = false;
                    snapshot.error = Some(format!("the input monitor could not start: {error}"));
                });
                diagnostics.record(
                    Severity::Error,
                    "input",
                    format!("cannot start the input monitor thread: {error}"),
                );
                Err(Failure::internal("the input monitor could not start"))
            }
        }
    }

    /// Stops the monitor for its owner (idempotent when nobody owns it).
    pub fn stop(&self, owner: SessionId) -> Result<(), Failure> {
        let mut state = lock(&self.state);
        match state.owner {
            None => Ok(()),
            Some(current) if current != owner => Err(busy()),
            Some(_) => {
                self.stop_locked(&mut state);
                Ok(())
            }
        }
    }

    /// Releases the monitor if `owner` holds it (connection closed).
    pub fn release(&self, owner: SessionId) {
        let mut state = lock(&self.state);
        if state.owner == Some(owner) {
            self.stop_locked(&mut state);
        }
    }

    /// Stops the monitor whoever owns it and joins every thread (shutdown).
    pub fn stop_all(&self) {
        let orphans = {
            let mut state = lock(&self.state);
            if state.owner.is_some() {
                self.stop_locked(&mut state);
            }
            std::mem::take(&mut state.orphans)
        };
        for orphan in orphans {
            let _ = orphan.join();
        }
    }

    fn stop_locked(&self, state: &mut MonitorState) {
        state.owner = None;
        if let Some(worker) = state.worker.take()
            && let Some(orphan) = stop_thread(&worker.cancel, &worker.done, worker.thread)
        {
            state.orphans.push(orphan);
        }
        self.shared
            .update(|snapshot| snapshot.is_monitoring = false);
    }

    /// The latest snapshot when it is newer than `after_sequence`.
    pub fn snapshot(&self, after_sequence: u64) -> Option<InputSnapshot> {
        let snapshot = lock(&self.shared.snapshot);
        (snapshot.sequence > after_sequence).then(|| snapshot.clone())
    }
}

fn monitor_main(
    shared: &MonitorShared,
    reader: &dyn HidInputReader,
    start: &MonitorStart,
    cancel: &CancelToken,
    read_timeout: Duration,
    idle_pause: Duration,
) {
    let fail = |message: String| {
        shared.update(|snapshot| {
            snapshot.is_monitoring = false;
            snapshot.error = Some(message);
        });
    };
    let mut stream = match reader.open(&start.device) {
        Ok(stream) => stream,
        Err(error) => {
            start.diagnostics.record(
                Severity::Warning,
                "input",
                format!(
                    "the input monitor could not open {}: {error}",
                    start.device.path
                ),
            );
            fail(format!("The wheel's input could not be opened: {error}"));
            return;
        }
    };
    start.diagnostics.record(
        Severity::Info,
        "input",
        format!("input monitor started on {}", start.device.path),
    );
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let snapshot = start.devices.snapshot();
        if snapshot.selected_device != Some(start.selected)
            || snapshot
                .attached_device_path
                .as_deref()
                .is_some_and(|path| !path.eq_ignore_ascii_case(&start.device.path))
        {
            fail("The selected wheel changed; start the input monitor again.".to_owned());
            return;
        }
        let began = Instant::now();
        match stream.next_report(read_timeout) {
            Ok(Some(report)) => {
                let axes = report
                    .values
                    .iter()
                    .map(|value| InputControlValue {
                        usage_page: value.usage_page,
                        usage: value.usage,
                        name: axis_name(value.usage_page, value.usage),
                        raw_value: value.raw_value,
                        logical_minimum: value.logical_minimum,
                        logical_maximum: value.logical_maximum,
                        normalized_value: normalize(
                            value.raw_value,
                            value.logical_minimum,
                            value.logical_maximum,
                        ),
                    })
                    .collect();
                let sampled_at = OffsetDateTime::from(report.sampled_at);
                shared.update(|snapshot| {
                    snapshot.is_monitoring = true;
                    snapshot.sampled_at = sampled_at;
                    snapshot.axes = axes;
                    snapshot.pressed_buttons = report.pressed_buttons;
                    snapshot.error = None;
                });
            }
            Ok(None) => {
                if began.elapsed() < read_timeout / 2 {
                    cancel.wait_timeout(idle_pause);
                }
            }
            Err(error) => {
                start.diagnostics.record(
                    Severity::Warning,
                    "input",
                    format!("the input monitor stopped: {error}"),
                );
                fail(format!("Reading the wheel's input failed: {error}"));
                return;
            }
        }
    }
}

// ------------------------------------------------------------ steering feed

/// Publishing gate: closed by `stop` before it clears the sink.
struct FeedGate {
    open: Mutex<bool>,
    sink: Arc<dyn SteeringSink>,
}

impl FeedGate {
    fn publish(&self, raw_position: i32) {
        let open = lock(&self.open);
        if *open {
            self.sink.publish(raw_position);
        }
    }

    /// Closes the gate and clears the sink (once).
    fn close(&self) {
        let mut open = lock(&self.open);
        if *open {
            *open = false;
            self.sink.clear();
        }
    }
}

pub(crate) struct SteeringFeedConfig {
    pub reader: Arc<dyn HidInputReader>,
    pub sink: Arc<dyn SteeringSink>,
    pub device: HidDeviceInfo,
    pub read_timeout: Duration,
    pub counters: Arc<ThreadCounters>,
    pub diagnostics: Arc<DiagnosticBuffer>,
}

/// A running steering feed. See the module docs.
pub(crate) struct SteeringFeed {
    cancel: CancelToken,
    gate: Arc<FeedGate>,
    done: Receiver<()>,
    thread: JoinHandle<()>,
}

impl SteeringFeed {
    /// Starts the feed thread; `None` (logged, sink cleared) when it cannot start.
    pub fn start(config: SteeringFeedConfig) -> Option<Self> {
        let gate = Arc::new(FeedGate {
            open: Mutex::new(true),
            sink: Arc::clone(&config.sink),
        });
        let cancel = CancelToken::new();
        let (sender, done) = mpsc::channel();
        let thread_gate = Arc::clone(&gate);
        let thread_cancel = cancel.clone();
        let counters = Arc::clone(&config.counters);
        let diagnostics = Arc::clone(&config.diagnostics);
        let spawned = counters.spawn(
            ThreadKind::SteeringFeed,
            "logicontrol-steering-feed",
            move || {
                let _done = DoneSignal(sender);
                feed_main(&config, &thread_gate, &thread_cancel);
                thread_gate.close();
            },
        );
        match spawned {
            Ok(thread) => Some(Self {
                cancel,
                gate,
                done,
                thread,
            }),
            Err(error) => {
                gate.close();
                diagnostics.record(
                    Severity::Error,
                    "soft-stop",
                    format!("cannot start the steering feed: {error}"),
                );
                None
            }
        }
    }

    /// Stops publishing, clears the sink and joins the thread within a bound.
    /// Returns the thread when a hung read kept it from finishing in time.
    pub fn stop(self) -> Option<JoinHandle<()>> {
        self.cancel.cancel();
        self.gate.close();
        stop_thread(&self.cancel, &self.done, self.thread)
    }
}

fn feed_main(config: &SteeringFeedConfig, gate: &FeedGate, cancel: &CancelToken) {
    let mut stream = match config.reader.open(&config.device) {
        Ok(stream) => stream,
        Err(error) => {
            config.diagnostics.record(
                Severity::Warning,
                "soft-stop",
                format!(
                    "the steering input of {} could not be opened; soft stop is inactive: {error}",
                    config.device.path
                ),
            );
            return;
        }
    };
    config.diagnostics.record(
        Severity::Info,
        "soft-stop",
        format!("steering feed started on {}", config.device.path),
    );
    let mut last: Option<i32> = None;
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let began = Instant::now();
        match stream.next_report(config.read_timeout) {
            Ok(Some(report)) => {
                if let Some(position) = steering_position(&report) {
                    last = Some(position);
                }
                if let Some(position) = last {
                    gate.publish(position);
                }
            }
            Ok(None) => {
                // The handle is healthy but the wheel sent nothing: the
                // position is unchanged, so say so again (see module docs).
                if let Some(position) = last {
                    gate.publish(position);
                }
                let elapsed = began.elapsed();
                if elapsed < config.read_timeout {
                    cancel.wait_timeout(config.read_timeout - elapsed);
                }
            }
            Err(error) => {
                config.diagnostics.record(
                    Severity::Warning,
                    "soft-stop",
                    format!("the steering feed stopped: {error}"),
                );
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logicontrol_hid::testing::input_report;

    #[test]
    fn steering_is_normalised_to_the_raw_scale() {
        let at = |raw, min, max| {
            steering_position(&input_report(1, &[(0x01, 0x30, raw, min, max)], &[]))
        };
        assert_eq!(at(0, 0, 16_383), Some(0));
        assert_eq!(at(16_383, 0, 16_383), Some(16_383));
        assert_eq!(at(512, 0, 1_023), Some(8_200));
        assert_eq!(at(0, -32_768, 32_767), Some(8_192));
        assert_eq!(at(-40_000, -32_768, 32_767), Some(0));
        assert_eq!(at(5, 10, 10), None);
        assert_eq!(
            steering_position(&input_report(1, &[(0x01, 0x31, 5, 0, 255)], &[])),
            None
        );
    }

    #[test]
    fn axis_names_identify_driving_controls_and_the_hat() {
        assert_eq!(axis_name(0x01, 0x30), "Steering");
        assert_eq!(axis_name(0x02, 0xC4), "Accelerator");
        assert_eq!(axis_name(0x02, 0xC5), "Brake");
        assert_eq!(axis_name(0x02, 0xC6), "Clutch");
        assert_eq!(axis_name(0x01, 0x39), "Hat switch");
        assert_eq!(axis_name(0x01, 0x31), "Y axis");
        assert_eq!(axis_name(0xFF00, 0x0001), "Usage FF00:0001");
        assert_eq!(normalize(5, 0, 10), 0.5);
        assert_eq!(normalize(15, 0, 10), 1.0);
        assert_eq!(normalize(1, 3, 3), 0.0);
    }
}
