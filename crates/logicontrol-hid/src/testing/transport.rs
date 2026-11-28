// SPDX-License-Identifier: GPL-3.0-or-later

use super::gate::{Gate, sleep_unless};
use super::{lock, path_key};
use crate::api::{HidDeviceInfo, HidError, HidTransport, HidTransportFactory};
use crate::report::validate_output_report;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Which output path a report took.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum OutputPath {
    /// [`HidTransport::set_output_report`] (`HidD_SetOutputReport`, mode switching only).
    SetOutput,
    /// [`HidTransport::write_output_report`] (overlapped `WriteFile`, force feedback).
    Write,
}

/// One output attempt as recorded in an [`OutputLog`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct OutputRecord {
    /// Position in the log, starting at 0.
    pub index: u64,
    /// Which transport (see [`FakeTransportInfo::id`]) sent it.
    pub transport_id: u64,
    /// The device's interface path.
    pub device_path: String,
    pub path: OutputPath,
    pub report: Vec<u8>,
    /// What the call returned.
    pub outcome: Result<(), HidError>,
}

/// An ordered, shareable log of every output attempt across every fake
/// transport that shares it.
///
/// Attempts are appended when the call returns, so the order is the order in
/// which reports "reached the wire". Failed attempts are logged too, with
/// their error in [`OutputRecord::outcome`]; [`reports`](Self::reports)
/// returns only successful ones.
#[derive(Clone, Default, Debug)]
pub struct OutputLog {
    inner: Arc<LogInner>,
}

#[derive(Default, Debug)]
struct LogInner {
    records: Mutex<Vec<OutputRecord>>,
    changed: Condvar,
}

impl OutputLog {
    /// An empty log.
    pub fn new() -> Self {
        Self::default()
    }

    /// Every record, in order.
    pub fn records(&self) -> Vec<OutputRecord> {
        lock(&self.inner.records).clone()
    }

    /// Number of records.
    pub fn len(&self) -> usize {
        lock(&self.inner.records).len()
    }

    /// `true` when nothing has been recorded.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Removes every record (indices keep increasing).
    pub fn clear(&self) {
        lock(&self.inner.records).clear();
    }

    /// The successful reports sent on `path`, in order.
    pub fn reports(&self, path: OutputPath) -> Vec<Vec<u8>> {
        lock(&self.inner.records)
            .iter()
            .filter(|r| r.path == path && r.outcome.is_ok())
            .map(|r| r.report.clone())
            .collect()
    }

    /// Every record for the device at `device_path` (case-insensitive), in order.
    pub fn for_device(&self, device_path: &str) -> Vec<OutputRecord> {
        let key = path_key(device_path);
        lock(&self.inner.records)
            .iter()
            .filter(|r| path_key(&r.device_path) == key)
            .cloned()
            .collect()
    }

    /// Waits up to `timeout` (real time) until `predicate` holds for the records.
    pub fn wait_until(
        &self,
        timeout: Duration,
        mut predicate: impl FnMut(&[OutputRecord]) -> bool,
    ) -> bool {
        let records = lock(&self.inner.records);
        let (records, _) = self
            .inner
            .changed
            .wait_timeout_while(records, timeout, |records| !predicate(records))
            .unwrap_or_else(|e| e.into_inner());
        predicate(&records)
    }

    /// Waits up to `timeout` (real time) until at least `count` records exist.
    pub fn wait_for_len(&self, count: usize, timeout: Duration) -> bool {
        self.wait_until(timeout, |records| records.len() >= count)
    }

    fn push(
        &self,
        transport_id: u64,
        device_path: &str,
        path: OutputPath,
        report: &[u8],
        outcome: Result<(), HidError>,
    ) {
        let mut records = lock(&self.inner.records);
        let index = records.last().map_or(0, |r| r.index + 1);
        records.push(OutputRecord {
            index,
            transport_id,
            device_path: device_path.to_owned(),
            path,
            report: report.to_vec(),
            outcome,
        });
        self.inner.changed.notify_all();
    }
}

/// Whether a gated call gives up when its transport's canceller fires.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum GateMode {
    /// Return [`HidError::Cancelled`] when cancelled while blocked.
    HonorCancel,
    /// Stay blocked until released, even when cancelled (a stuck driver).
    IgnoreCancel,
}

/// Scripts and observes every transport opened for one device path.
///
/// Obtain it with [`FakeTransportFactory::control`] before or after the code
/// under test opens the device; all transports opened for that path (including
/// reopened ones) share it, and call numbers count across them.
///
/// ```
/// use logicontrol_hid::testing::{FakeTransportFactory, GateMode, OutputPath, devices};
/// use logicontrol_hid::{HidError, HidTransportFactory};
/// use logicontrol_protocol::WheelModel;
/// use std::time::Duration;
///
/// let device = devices::native(WheelModel::DrivingForceGT, "w");
/// let factory = FakeTransportFactory::new();
/// let control = factory.control(&device.path);
/// control.fail_next_write(HidError::NotConnected);
///
/// let mut transport = factory.open_for_output(&device).unwrap();
/// let report = [0u8, 0xF3, 0, 0, 0, 0, 0, 0];
/// assert_eq!(transport.write_output_report(&report, Duration::from_millis(5)), Err(HidError::NotConnected));
/// assert_eq!(transport.write_output_report(&report, Duration::from_millis(5)), Ok(()));
/// transport.set_output_report(&report).unwrap();
///
/// let log = factory.log();
/// assert_eq!(log.reports(OutputPath::Write), vec![report.to_vec()]);
/// assert_eq!(log.records()[2].path, OutputPath::SetOutput);
/// assert_eq!(control.write_count(), 2);
/// ```
#[derive(Clone, Default, Debug)]
pub struct FakeTransportControl {
    inner: Arc<Mutex<ControlState>>,
}

#[derive(Default, Debug)]
struct ControlState {
    write: PathScript,
    set_output: PathScript,
    write_delay: Duration,
    opens: u64,
    drops: u64,
    cancels: u64,
}

#[derive(Default, Debug)]
struct PathScript {
    results: VecDeque<Result<(), HidError>>,
    persistent_error: Option<HidError>,
    gates: Vec<(u64, Gate, GateMode)>,
    calls: u64,
}

impl FakeTransportControl {
    fn script(state: &mut ControlState, path: OutputPath) -> &mut PathScript {
        match path {
            OutputPath::SetOutput => &mut state.set_output,
            OutputPath::Write => &mut state.write,
        }
    }

    /// Queues the result of a future call on `path` (consumed in order).
    pub fn push_result(&self, path: OutputPath, result: Result<(), HidError>) {
        Self::script(&mut lock(&self.inner), path)
            .results
            .push_back(result);
    }

    /// Makes the next `write_output_report` fail with `error`.
    pub fn fail_next_write(&self, error: HidError) {
        self.push_result(OutputPath::Write, Err(error));
    }

    /// Makes the next `set_output_report` fail with `error`.
    pub fn fail_next_set_output(&self, error: HidError) {
        self.push_result(OutputPath::SetOutput, Err(error));
    }

    /// Makes every call on `path` fail with `error` (after queued results), until cleared with `None`.
    pub fn fail_always(&self, path: OutputPath, error: Option<HidError>) {
        Self::script(&mut lock(&self.inner), path).persistent_error = error;
    }

    /// Holds the `call`-th call on `path` (1-based, counted across every
    /// transport of this device path) at the returned gate.
    pub fn gate(&self, path: OutputPath, call: u64, mode: GateMode) -> Gate {
        let gate = Gate::new();
        Self::script(&mut lock(&self.inner), path)
            .gates
            .push((call, gate.clone(), mode));
        gate
    }

    /// [`gate`](Self::gate) for `write_output_report`.
    pub fn gate_write(&self, call: u64, mode: GateMode) -> Gate {
        self.gate(OutputPath::Write, call, mode)
    }

    /// Delays every successful write by `delay` of real time. A delay longer
    /// than the call's timeout returns [`HidError::Timeout`] after the timeout;
    /// the canceller ends the wait early with [`HidError::Cancelled`].
    pub fn set_write_delay(&self, delay: Duration) {
        lock(&self.inner).write_delay = delay;
    }

    /// Number of `write_output_report` calls so far (every outcome).
    pub fn write_count(&self) -> u64 {
        lock(&self.inner).write.calls
    }

    /// Number of `set_output_report` calls so far (every outcome).
    pub fn set_output_count(&self) -> u64 {
        lock(&self.inner).set_output.calls
    }

    /// Number of transports opened for this path.
    pub fn open_count(&self) -> u64 {
        lock(&self.inner).opens
    }

    /// Number of transports for this path that were dropped (closed).
    pub fn drop_count(&self) -> u64 {
        lock(&self.inner).drops
    }

    /// Number of canceller invocations on transports of this path.
    pub fn cancel_count(&self) -> u64 {
        lock(&self.inner).cancels
    }
}

/// Inspection data for one transport the factory opened.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct FakeTransportInfo {
    /// Unique per factory, starting at 1, in open order.
    pub id: u64,
    pub device: HidDeviceInfo,
    /// `true` once the transport was dropped.
    pub dropped: bool,
    /// Canceller invocations on this transport.
    pub cancels: u64,
}

#[derive(Debug)]
struct TransportShared {
    id: u64,
    device: HidDeviceInfo,
    /// Bumped by the canceller and by drop; in-flight calls compare it.
    cancel_generation: AtomicU64,
    /// Canceller invocations only.
    cancels: AtomicU64,
    dropped: AtomicBool,
}

/// A scriptable [`HidTransportFactory`]; see [`FakeTransportControl`] for an example.
///
/// Every transport it opens appends to the same [`OutputLog`]
/// ([`log`](Self::log)). Opening can fail once ([`fail_next_open`](Self::fail_next_open))
/// or persistently for one path ([`fail_opens_for`](Self::fail_opens_for)).
#[derive(Clone, Default, Debug)]
pub struct FakeTransportFactory {
    inner: Arc<FactoryInner>,
}

#[derive(Default, Debug)]
struct FactoryInner {
    log: OutputLog,
    state: Mutex<FactoryState>,
}

#[derive(Default, Debug)]
struct FactoryState {
    controls: HashMap<String, FakeTransportControl>,
    open_errors: VecDeque<HidError>,
    path_open_errors: HashMap<String, HidError>,
    opened: Vec<Arc<TransportShared>>,
    open_calls: u64,
    next_id: u64,
}

impl FakeTransportFactory {
    /// A factory with its own empty log.
    pub fn new() -> Self {
        Self::default()
    }

    /// A factory that appends to an existing (possibly shared) log.
    pub fn with_log(log: OutputLog) -> Self {
        Self {
            inner: Arc::new(FactoryInner {
                log,
                state: Mutex::default(),
            }),
        }
    }

    /// The log every transport of this factory appends to.
    pub fn log(&self) -> OutputLog {
        self.inner.log.clone()
    }

    /// The control for `device_path` (case-insensitive), created on first use.
    pub fn control(&self, device_path: &str) -> FakeTransportControl {
        lock(&self.inner.state)
            .controls
            .entry(path_key(device_path))
            .or_default()
            .clone()
    }

    /// Makes the next `open_for_output` call fail with `error`.
    pub fn fail_next_open(&self, error: HidError) {
        lock(&self.inner.state).open_errors.push_back(error);
    }

    /// Makes every open of `device_path` fail with `error` until cleared with `None`.
    pub fn fail_opens_for(&self, device_path: &str, error: Option<HidError>) {
        let key = path_key(device_path);
        let mut state = lock(&self.inner.state);
        match error {
            Some(error) => {
                state.path_open_errors.insert(key, error);
            }
            None => {
                state.path_open_errors.remove(&key);
            }
        }
    }

    /// Number of `open_for_output` calls, including failed ones.
    pub fn open_count(&self) -> u64 {
        lock(&self.inner.state).open_calls
    }

    /// Every transport opened so far, in open order.
    pub fn opened(&self) -> Vec<FakeTransportInfo> {
        lock(&self.inner.state)
            .opened
            .iter()
            .map(|shared| FakeTransportInfo {
                id: shared.id,
                device: shared.device.clone(),
                dropped: shared.dropped.load(Ordering::SeqCst),
                cancels: shared.cancels.load(Ordering::SeqCst),
            })
            .collect()
    }

    /// Number of opened transports that have not been dropped.
    pub fn live_count(&self) -> usize {
        self.opened().iter().filter(|t| !t.dropped).count()
    }

    /// Opens a transport and returns the concrete fake.
    pub fn open_fake(&self, device: &HidDeviceInfo) -> Result<FakeTransport, HidError> {
        let key = path_key(&device.path);
        let mut state = lock(&self.inner.state);
        state.open_calls += 1;
        if let Some(error) = state.open_errors.pop_front() {
            return Err(error);
        }
        if let Some(error) = state.path_open_errors.get(&key) {
            return Err(error.clone());
        }
        state.next_id += 1;
        let shared = Arc::new(TransportShared {
            id: state.next_id,
            device: device.clone(),
            cancel_generation: AtomicU64::new(0),
            cancels: AtomicU64::new(0),
            dropped: AtomicBool::new(false),
        });
        state.opened.push(Arc::clone(&shared));
        let control = state.controls.entry(key).or_default().clone();
        drop(state);
        lock(&control.inner).opens += 1;
        Ok(FakeTransport {
            shared,
            control,
            log: self.inner.log.clone(),
        })
    }
}

impl HidTransportFactory for FakeTransportFactory {
    fn open_for_output(&self, device: &HidDeviceInfo) -> Result<Box<dyn HidTransport>, HidError> {
        Ok(Box::new(self.open_fake(device)?))
    }
}

/// A fake output handle created by [`FakeTransportFactory`].
///
/// Both output paths validate the report length like the real transport,
/// consult the path's [`FakeTransportControl`] script, and append the attempt
/// to the shared [`OutputLog`]. The canceller makes an in-flight gated
/// ([`GateMode::HonorCancel`]) or delayed write return [`HidError::Cancelled`].
#[derive(Debug)]
pub struct FakeTransport {
    shared: Arc<TransportShared>,
    control: FakeTransportControl,
    log: OutputLog,
}

impl FakeTransport {
    /// This transport's id (see [`FakeTransportInfo::id`]).
    pub fn id(&self) -> u64 {
        self.shared.id
    }

    /// The control shared by every transport of this device path.
    pub fn control(&self) -> FakeTransportControl {
        self.control.clone()
    }

    fn send(
        &mut self,
        path: OutputPath,
        report: &[u8],
        timeout: Option<Duration>,
    ) -> Result<(), HidError> {
        let outcome = self.attempt(path, report, timeout);
        self.log.push(
            self.shared.id,
            &self.shared.device.path,
            path,
            report,
            outcome.clone(),
        );
        outcome
    }

    fn attempt(
        &mut self,
        path: OutputPath,
        report: &[u8],
        timeout: Option<Duration>,
    ) -> Result<(), HidError> {
        let generation = self.shared.cancel_generation.load(Ordering::SeqCst);
        let validation = validate_output_report(report, &self.shared.device);
        let (scripted, gate, delay) = {
            let mut state = lock(&self.control.inner);
            let delay = match path {
                OutputPath::Write => state.write_delay,
                OutputPath::SetOutput => Duration::ZERO,
            };
            let script = FakeTransportControl::script(&mut state, path);
            script.calls += 1;
            if validation.is_err() {
                // Invalid reports never reach the script: they fail like the real transport.
                (None, None, Duration::ZERO)
            } else {
                let call = script.calls;
                let scripted = script
                    .results
                    .pop_front()
                    .or_else(|| script.persistent_error.clone().map(Err));
                let gate = script
                    .gates
                    .iter()
                    .find(|(n, _, _)| *n == call)
                    .map(|(_, gate, mode)| (gate.clone(), *mode));
                (scripted, gate, delay)
            }
        };

        validation?;
        if let Some(Err(error)) = scripted {
            return Err(error);
        }

        let cancelled = || self.shared.cancel_generation.load(Ordering::SeqCst) != generation;
        if let Some((gate, mode)) = gate {
            let released = match mode {
                GateMode::HonorCancel => gate.pass(&cancelled),
                GateMode::IgnoreCancel => gate.pass(&|| false),
            };
            if !released || (mode == GateMode::HonorCancel && cancelled()) {
                return Err(HidError::Cancelled);
            }
        }

        if !delay.is_zero() {
            let budget = timeout.map_or(delay, |timeout| timeout.min(delay));
            if !sleep_unless(budget, &cancelled) {
                return Err(HidError::Cancelled);
            }
            if budget < delay {
                return Err(HidError::Timeout);
            }
        }
        Ok(())
    }
}

impl HidTransport for FakeTransport {
    fn device(&self) -> &HidDeviceInfo {
        &self.shared.device
    }

    fn set_output_report(&mut self, report: &[u8]) -> Result<(), HidError> {
        self.send(OutputPath::SetOutput, report, None)
    }

    fn write_output_report(&mut self, report: &[u8], timeout: Duration) -> Result<(), HidError> {
        self.send(OutputPath::Write, report, Some(timeout))
    }

    fn canceller(&self) -> Box<dyn Fn() + Send + Sync> {
        let shared = Arc::clone(&self.shared);
        let control = self.control.clone();
        Box::new(move || {
            shared.cancels.fetch_add(1, Ordering::SeqCst);
            shared.cancel_generation.fetch_add(1, Ordering::SeqCst);
            lock(&control.inner).cancels += 1;
        })
    }
}

impl Drop for FakeTransport {
    fn drop(&mut self) {
        self.shared.cancel_generation.fetch_add(1, Ordering::SeqCst);
        self.shared.dropped.store(true, Ordering::SeqCst);
        lock(&self.control.inner).drops += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::devices;
    use logicontrol_protocol::WheelModel;

    const REPORT: [u8; 8] = [0, 0xF3, 0, 0, 0, 0, 0, 0];
    const SHORT: Duration = Duration::from_millis(5);
    const LONG: Duration = Duration::from_secs(10);

    fn dfgt(suffix: &str) -> HidDeviceInfo {
        devices::native(WheelModel::DrivingForceGT, suffix)
    }

    #[test]
    fn shared_log_preserves_order_across_transports_and_paths() {
        let factory = FakeTransportFactory::new();
        let a = dfgt("a");
        let b = devices::compatibility(WheelModel::DrivingForceGT, "b");
        let mut ta = factory.open_for_output(&a).unwrap();
        let mut tb = factory.open_for_output(&b).unwrap();

        tb.set_output_report(&[0, 0xF8, 0x0A, 0, 0, 0, 0, 0])
            .unwrap();
        ta.write_output_report(&REPORT, SHORT).unwrap();
        tb.set_output_report(&[0, 0xF8, 0x09, 3, 1, 0, 0, 0])
            .unwrap();
        ta.write_output_report(&[0, 0xF5, 0, 0, 0, 0, 0, 0], SHORT)
            .unwrap();

        let records = factory.log().records();
        let summary: Vec<(u64, u64, OutputPath, u8)> = records
            .iter()
            .map(|r| (r.index, r.transport_id, r.path, r.report[1]))
            .collect();
        assert_eq!(
            summary,
            vec![
                (0, 2, OutputPath::SetOutput, 0xF8),
                (1, 1, OutputPath::Write, 0xF3),
                (2, 2, OutputPath::SetOutput, 0xF8),
                (3, 1, OutputPath::Write, 0xF5),
            ]
        );
        assert_eq!(factory.log().for_device(&b.path).len(), 2);
        assert_eq!(factory.log().reports(OutputPath::Write).len(), 2);
    }

    #[test]
    fn two_factories_can_share_one_log() {
        let log = OutputLog::new();
        let one = FakeTransportFactory::with_log(log.clone());
        let two = FakeTransportFactory::with_log(log.clone());
        one.open_for_output(&dfgt("a"))
            .unwrap()
            .write_output_report(&REPORT, SHORT)
            .unwrap();
        two.open_for_output(&dfgt("b"))
            .unwrap()
            .write_output_report(&REPORT, SHORT)
            .unwrap();
        assert_eq!(log.len(), 2);
    }

    #[test]
    fn length_is_validated_and_failures_are_logged() {
        let factory = FakeTransportFactory::new();
        let mut transport = factory.open_for_output(&dfgt("a")).unwrap();
        assert_eq!(
            transport.write_output_report(&REPORT[..7], SHORT),
            Err(HidError::InvalidReportLength {
                expected: 8,
                actual: 7
            })
        );
        assert_eq!(
            transport.set_output_report(&[0; 9]),
            Err(HidError::InvalidReportLength {
                expected: 8,
                actual: 9
            })
        );
        let log = factory.log();
        assert_eq!(log.len(), 2);
        assert!(log.records().iter().all(|r| r.outcome.is_err()));
        assert!(log.reports(OutputPath::Write).is_empty());
    }

    #[test]
    fn per_call_and_persistent_errors() {
        let device = dfgt("a");
        let factory = FakeTransportFactory::new();
        let control = factory.control(&device.path);
        control.fail_next_set_output(HidError::NotConnected);
        control.push_result(OutputPath::Write, Ok(()));
        control.fail_always(OutputPath::Write, Some(HidError::Io(31)));
        let mut transport = factory.open_for_output(&device).unwrap();

        assert_eq!(
            transport.set_output_report(&REPORT),
            Err(HidError::NotConnected)
        );
        assert_eq!(transport.set_output_report(&REPORT), Ok(()));
        assert_eq!(transport.write_output_report(&REPORT, SHORT), Ok(()));
        assert_eq!(
            transport.write_output_report(&REPORT, SHORT),
            Err(HidError::Io(31))
        );
        control.fail_always(OutputPath::Write, None);
        assert_eq!(transport.write_output_report(&REPORT, SHORT), Ok(()));
        assert_eq!(control.write_count(), 3);
        assert_eq!(control.set_output_count(), 2);
    }

    #[test]
    fn open_errors_and_inspection() {
        let device = dfgt("a");
        let factory = FakeTransportFactory::new();
        factory.fail_next_open(HidError::AccessDenied);
        assert!(matches!(
            factory.open_for_output(&device),
            Err(HidError::AccessDenied)
        ));
        factory.fail_opens_for(&device.path.to_uppercase(), Some(HidError::NotConnected));
        assert!(matches!(
            factory.open_for_output(&device),
            Err(HidError::NotConnected)
        ));
        factory.fail_opens_for(&device.path, None);
        let transport = factory.open_for_output(&device).unwrap();
        assert_eq!(factory.open_count(), 3);
        assert_eq!(factory.live_count(), 1);
        drop(transport);
        let opened = factory.opened();
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].id, 1);
        assert!(opened[0].dropped);
        assert_eq!(factory.control(&device.path).drop_count(), 1);
        assert_eq!(factory.control(&device.path).open_count(), 1);
    }

    #[test]
    fn gate_blocks_a_write_until_released() {
        let device = dfgt("a");
        let factory = FakeTransportFactory::new();
        let gate = factory
            .control(&device.path)
            .gate_write(2, GateMode::IgnoreCancel);
        let mut transport = factory.open_fake(&device).unwrap();
        transport.write_output_report(&REPORT, SHORT).unwrap();

        let log = factory.log();
        let canceller = transport.canceller();
        let thread = std::thread::spawn(move || {
            transport.write_output_report(&[0, 0xF5, 0, 0, 0, 0, 0, 0], LONG)
        });
        assert!(gate.wait_entered(LONG));
        canceller(); // ignored in this mode
        assert_eq!(
            log.len(),
            1,
            "a blocked write is logged only when it returns"
        );
        gate.release();
        assert_eq!(thread.join().unwrap(), Ok(()));
        assert!(log.wait_for_len(2, LONG));
        assert_eq!(log.records()[1].report[1], 0xF5);
        assert_eq!(factory.control(&device.path).cancel_count(), 1);
    }

    #[test]
    fn canceller_unblocks_a_gate_that_honours_cancellation() {
        let device = dfgt("a");
        let factory = FakeTransportFactory::new();
        let gate = factory
            .control(&device.path)
            .gate_write(1, GateMode::HonorCancel);
        let mut transport = factory.open_fake(&device).unwrap();
        let canceller = transport.canceller();
        let thread = std::thread::spawn(move || transport.write_output_report(&REPORT, LONG));
        assert!(gate.wait_entered(LONG));
        canceller();
        assert_eq!(thread.join().unwrap(), Err(HidError::Cancelled));
        let records = factory.log().records();
        assert_eq!(records[0].outcome, Err(HidError::Cancelled));
        assert_eq!(factory.opened()[0].cancels, 1);
        assert!(factory.opened()[0].dropped);
    }

    #[test]
    fn delayed_write_succeeds_times_out_or_is_cancelled() {
        let device = dfgt("a");
        let factory = FakeTransportFactory::new();
        let control = factory.control(&device.path);
        let mut transport = factory.open_fake(&device).unwrap();

        control.set_write_delay(Duration::from_millis(2));
        assert_eq!(transport.write_output_report(&REPORT, LONG), Ok(()));

        control.set_write_delay(Duration::from_secs(60));
        assert_eq!(
            transport.write_output_report(&REPORT, Duration::from_millis(2)),
            Err(HidError::Timeout)
        );

        let canceller = transport.canceller();
        let thread = std::thread::spawn(move || transport.write_output_report(&REPORT, LONG));
        // Wait until the write has started before cancelling.
        while control.write_count() < 3 {
            std::thread::yield_now();
        }
        canceller();
        assert_eq!(thread.join().unwrap(), Err(HidError::Cancelled));
    }

    #[test]
    fn set_output_gates_work_too() {
        let device = devices::compatibility(WheelModel::G27, "a");
        let factory = FakeTransportFactory::new();
        let gate =
            factory
                .control(&device.path)
                .gate(OutputPath::SetOutput, 1, GateMode::HonorCancel);
        let mut transport = factory.open_fake(&device).unwrap();
        let thread = std::thread::spawn(move || transport.set_output_report(&REPORT));
        assert!(gate.wait_entered(LONG));
        gate.release();
        assert_eq!(thread.join().unwrap(), Ok(()));
        assert_eq!(factory.log().reports(OutputPath::SetOutput).len(), 1);
    }

    #[test]
    fn controls_are_shared_across_reopens() {
        let device = dfgt("a");
        let factory = FakeTransportFactory::new();
        let control = factory.control(&device.path);
        control.fail_next_write(HidError::NotConnected);
        drop(factory.open_for_output(&device).unwrap());
        let mut reopened = factory.open_for_output(&device).unwrap();
        assert_eq!(
            reopened.write_output_report(&REPORT, SHORT),
            Err(HidError::NotConnected)
        );
        assert_eq!(control.open_count(), 2);
        assert_eq!(control.drop_count(), 1);
    }
}
