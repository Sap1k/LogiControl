// SPDX-License-Identifier: GPL-3.0-or-later

//! The coalescing HID output pump (successor of `CoalescingHidOutputPump`).
//!
//! One writer thread owns the transport and keeps exactly one write in flight.
//! Publication never blocks the runtime thread and never allocates:
//!
//! - Software force for firmware slot 0 is *coalescing*: publishing replaces
//!   the desired value; only the latest unwritten value is ever written.
//! - Condition changes and barriers share one bounded FIFO. They are never
//!   reordered relative to each other and never dropped: if the FIFO is full,
//!   the pump faults (StopAll, transport closed) instead of losing a report.
//! - A StopAll (`F3`) or slot-0 stop (`13`) barrier records the force version
//!   current at publication. When it is written, slot 0 is marked stopped and
//!   every force published before it is discarded, so nothing published before
//!   the barrier can reach the wheel after it.
//! - All output goes through [`HidTransport::write_output_report`] (the
//!   interrupt OUT pipe) with a bounded timeout; never `set_output_report`.
//!
//! On a write error, timeout, queue overflow or panic the pump stops accepting
//! output, attempts one best-effort StopAll, drops the transport, marks itself
//! faulted and runs the fault waker.

use crate::sink::{
    BarrierTicket, FaultWaker, FlushError, OutputId, OutputSink, encode_condition_change,
    is_slot_zero_reset,
};
use crate::telemetry::{OutputTelemetry, OutputTelemetryRecorder};
use logicontrol_common::{Clock, Micros};
use logicontrol_engine::ConditionSlotChange;
use logicontrol_hid::report::{MIN_COMMAND_REPORT_LEN, check_report_length, format_command};
use logicontrol_hid::{HidError, HidTransport};
use logicontrol_protocol::{
    ClassicWheelProtocol, FirmwareSlot, FirmwareSlotOperation, LogitechCommand,
};
use std::collections::VecDeque;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

/// Software force bound (DirectInput scale); force is clamped again here.
pub const MAX_FORCE: i32 = 10_000;
/// Default bound on one HID write (the legacy pump waited without a bound).
pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_millis(100);
/// Default capacity of the ordered FIFO.
pub const DEFAULT_QUEUE_CAPACITY: usize = 256;
/// Largest accepted FIFO capacity.
pub const MAX_QUEUE_CAPACITY: usize = 4_096;
/// Largest accepted write timeout.
pub const MAX_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// The writer thread's name.
pub const WRITER_THREAD_NAME: &str = "LogiControl HID output";

/// Construction options for [`HidOutputPump`].
#[derive(Clone)]
pub struct PumpOptions {
    /// Bound on each HID write, clamped to `1 ms..=MAX_WRITE_TIMEOUT`.
    pub write_timeout: Duration,
    /// Ordered FIFO capacity, clamped to `1..=MAX_QUEUE_CAPACITY`.
    pub queue_capacity: usize,
    /// Raise the writer thread to above-normal priority.
    pub raise_priority: bool,
    /// Clock for latency telemetry.
    pub clock: Arc<dyn Clock>,
}

impl fmt::Debug for PumpOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PumpOptions")
            .field("write_timeout", &self.write_timeout)
            .field("queue_capacity", &self.queue_capacity)
            .field("raise_priority", &self.raise_priority)
            .finish_non_exhaustive()
    }
}

impl PumpOptions {
    /// Defaults with the given clock.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            write_timeout: DEFAULT_WRITE_TIMEOUT,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            raise_priority: true,
            clock,
        }
    }
}

/// Why the pump faulted.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum OutputFaultReason {
    /// A write failed (including [`HidError::Timeout`]).
    Write(HidError),
    /// The ordered FIFO was full; a report could not be accepted.
    QueueOverflow,
    /// The writer thread panicked.
    Panic(String),
}

/// A pump fault.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct OutputFault {
    pub reason: OutputFaultReason,
    /// Whether the best-effort StopAll write succeeded.
    pub stop_all_written: bool,
}

/// The pump could not be started; the transport is handed back untouched.
pub struct PumpStartError {
    pub error: HidError,
    pub transport: Box<dyn HidTransport>,
}

impl fmt::Debug for PumpStartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PumpStartError")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl fmt::Display for PumpStartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the HID output pump could not start: {}", self.error)
    }
}

impl std::error::Error for PumpStartError {}

struct Pending {
    command: LogitechCommand,
    published_at: Micros,
    ticket: u64,
    /// For slot-0 resets: the force version current at publication.
    force_reset_version: Option<u64>,
}

#[derive(Default)]
struct PumpState {
    queue: VecDeque<Pending>,
    issued_ticket: u64,
    written_ticket: u64,
    desired_force: i32,
    desired_published_at: Micros,
    desired_version: u64,
    submitted_version: u64,
    in_flight: bool,
    /// False once shut down or faulted: publications are ignored.
    accepting: bool,
    shutdown: bool,
    overflow: bool,
    /// Fault handling has begun (StopAll attempt, transport drop) but is not
    /// yet observable as a fault: flushes keep waiting, nothing reports done.
    faulting: bool,
    /// Set together with `fault`, `finished` and `PumpShared::faulted` in one
    /// critical section, after the transport has been dropped.
    faulted: bool,
    /// The fault waker (if any) has returned: fault handling is complete.
    fault_handled: bool,
    finished: bool,
    fault: Option<OutputFault>,
}

impl PumpState {
    /// True while anything published has not been written (or discarded) yet,
    /// or fault handling is still in progress.
    fn busy(&self) -> bool {
        self.faulting
            || !self.queue.is_empty()
            || self.in_flight
            || self.submitted_version != self.desired_version
    }
}

struct PumpShared {
    protocol: ClassicWheelProtocol,
    report_id: u8,
    report_len: usize,
    write_timeout: Duration,
    capacity: usize,
    clock: Arc<dyn Clock>,
    state: Mutex<PumpState>,
    /// Writer waits here for work.
    work: Condvar,
    /// Barrier waiters, flushers and `stop` wait here.
    progress: Condvar,
    /// Lock-free mirror of `PumpState::faulted` for [`OutputSink::is_faulted`];
    /// only ever stored while `state` is locked, before waiters are notified.
    faulted: AtomicBool,
    waker: Mutex<Option<FaultWaker>>,
    canceller: Box<dyn Fn() + Send + Sync>,
    telemetry: OutputTelemetryRecorder,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The coalescing HID output pump. See the module documentation.
///
/// Dropping the last reference stops the writer thread: queued reports are
/// discarded, a final StopAll is written if the transport is still healthy, and
/// the transport is dropped.
pub struct HidOutputPump {
    id: OutputId,
    shared: Arc<PumpShared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for HidOutputPump {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HidOutputPump")
            .field("id", &self.id)
            .field("faulted", &self.shared.faulted.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

enum Work {
    Barrier(Pending),
    Force {
        version: u64,
        force: i32,
        published_at: Micros,
    },
}

enum Exit {
    Shutdown,
    Fault(OutputFaultReason),
}

impl HidOutputPump {
    /// Starts a pump over `transport` for `protocol`.
    ///
    /// Fails (returning the transport) when the device's
    /// `HIDP_CAPS.OutputReportByteLength` differs from the protocol's report
    /// length or cannot carry a command, or the thread cannot be spawned.
    pub fn new(
        transport: Box<dyn HidTransport>,
        protocol: ClassicWheelProtocol,
        options: PumpOptions,
    ) -> Result<Arc<Self>, PumpStartError> {
        let device_len = usize::from(transport.device().output_report_len);
        if device_len != protocol.report_len() || device_len < MIN_COMMAND_REPORT_LEN {
            return Err(PumpStartError {
                error: HidError::InvalidReportLength {
                    expected: protocol.report_len(),
                    actual: device_len,
                },
                transport,
            });
        }
        let capacity = options.queue_capacity.clamp(1, MAX_QUEUE_CAPACITY);
        let shared = Arc::new(PumpShared {
            protocol,
            report_id: protocol.report_id(),
            report_len: device_len,
            write_timeout: options
                .write_timeout
                .clamp(Duration::from_millis(1), MAX_WRITE_TIMEOUT),
            capacity,
            clock: options.clock,
            state: Mutex::new(PumpState {
                queue: VecDeque::with_capacity(capacity),
                accepting: true,
                ..PumpState::default()
            }),
            work: Condvar::new(),
            progress: Condvar::new(),
            faulted: AtomicBool::new(false),
            waker: Mutex::new(None),
            canceller: transport.canceller(),
            telemetry: OutputTelemetryRecorder::default(),
        });
        let thread_shared = Arc::clone(&shared);
        let raise_priority = options.raise_priority;
        // The transport moves into the thread through a slot so that a spawn
        // failure can hand it back.
        let slot = Arc::new(Mutex::new(Some(transport)));
        let thread_slot = Arc::clone(&slot);
        let spawned = std::thread::Builder::new()
            .name(WRITER_THREAD_NAME.to_owned())
            .spawn(move || {
                let transport = lock(&thread_slot).take();
                writer_main(&thread_shared, transport, raise_priority);
            });
        match spawned {
            Ok(worker) => Ok(Arc::new(Self {
                id: OutputId::next(),
                shared,
                worker: Mutex::new(Some(worker)),
            })),
            Err(error) => {
                let transport = lock(&slot).take();
                match transport {
                    Some(transport) => Err(PumpStartError {
                        error: HidError::InvalidData(format!(
                            "cannot spawn the HID writer: {error}"
                        )),
                        transport,
                    }),
                    // Unreachable: the thread never ran. Fail closed anyway.
                    None => unreachable_transport(),
                }
            }
        }
    }

    /// The fault, once the pump has faulted.
    pub fn fault(&self) -> Option<OutputFault> {
        lock(&self.shared.state).fault.clone()
    }

    /// Waits up to `timeout` for the pump to fault and fault handling to
    /// complete: StopAll attempted, transport dropped, [`fault`](Self::fault)
    /// and [`is_faulted`](OutputSink::is_faulted) set, and the fault waker (if
    /// any) has returned. This is the last fault signal the pump gives.
    pub fn wait_faulted(&self, timeout: Duration) -> bool {
        let state = lock(&self.shared.state);
        let (state, _) = self
            .shared
            .progress
            .wait_timeout_while(state, timeout, |s| !s.fault_handled)
            .unwrap_or_else(|e| e.into_inner());
        state.fault_handled
    }

    /// Publishes `command` as a barrier and waits until it is written.
    pub fn publish_barrier_and_wait(
        &self,
        command: LogitechCommand,
        timeout: Duration,
    ) -> Result<(), FlushError> {
        let ticket = self.publish_barrier(command);
        self.wait_for_barrier(ticket, timeout)
    }

    /// Waits until everything published so far (ordered reports and the latest
    /// force) has been written or discarded, the pump faults, or `timeout`.
    pub fn flush(&self, timeout: Duration) -> Result<(), FlushError> {
        let state = lock(&self.shared.state);
        let (state, _) = self
            .shared
            .progress
            .wait_timeout_while(state, timeout, |s| !s.faulted && !s.finished && s.busy())
            .unwrap_or_else(|e| e.into_inner());
        if state.faulted {
            Err(FlushError::Faulted)
        } else if state.busy() {
            if state.finished {
                Err(FlushError::Closed)
            } else {
                Err(FlushError::Timeout)
            }
        } else {
            Ok(())
        }
    }

    /// Counters.
    pub fn output_telemetry(&self) -> OutputTelemetry {
        self.shared.telemetry.snapshot()
    }

    /// Stops the writer thread (also done on drop). Queued reports are
    /// discarded; a final StopAll is written if the transport is healthy.
    ///
    /// Waits up to twice the write timeout for an in-flight write, then cancels
    /// it through the transport's canceller.
    pub fn shutdown(&self) {
        {
            let mut state = lock(&self.shared.state);
            state.shutdown = true;
            state.accepting = false;
            self.shared.work.notify_all();
        }
        let grace = self.shared.write_timeout * 2 + Duration::from_millis(100);
        let finished = {
            let state = lock(&self.shared.state);
            let (state, _) = self
                .shared
                .progress
                .wait_timeout_while(state, grace, |s| !s.finished)
                .unwrap_or_else(|e| e.into_inner());
            state.finished
        };
        if !finished {
            (self.shared.canceller)();
        }
        let worker = lock(&self.worker).take();
        if let Some(worker) = worker
            && worker.thread().id() != std::thread::current().id()
        {
            let _ = worker.join();
        }
    }
}

#[cold]
fn unreachable_transport() -> ! {
    // A failed spawn never runs the closure, so the transport is always still
    // in the slot. Abort rather than continue without an owner for it.
    std::process::abort()
}

impl Drop for HidOutputPump {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl OutputSink for HidOutputPump {
    fn id(&self) -> OutputId {
        self.id
    }

    fn publish_software_force(&self, force: i32) {
        let shared = &self.shared;
        let now = shared.clock.now();
        let mut state = lock(&shared.state);
        if !state.accepting {
            return;
        }
        state.desired_force = force.clamp(-MAX_FORCE, MAX_FORCE);
        state.desired_published_at = now;
        let prior = state.desired_version;
        state.desired_version += 1;
        shared.telemetry.record_desired_publication();
        if prior > state.submitted_version {
            shared.telemetry.record_coalesced();
        }
        shared.work.notify_one();
    }

    fn publish_condition_change(&self, change: &ConditionSlotChange) {
        let command = encode_condition_change(&self.shared.protocol, change);
        self.publish_barrier(command);
    }

    fn publish_barrier(&self, command: LogitechCommand) -> BarrierTicket {
        let shared = &self.shared;
        let now = shared.clock.now();
        let mut state = lock(&shared.state);
        state.issued_ticket += 1;
        let ticket = state.issued_ticket;
        if !state.accepting {
            // Never written; waiters see the fault or the shutdown.
            return BarrierTicket(ticket);
        }
        if state.queue.len() >= shared.capacity {
            state.accepting = false;
            state.overflow = true;
            shared.work.notify_one();
            return BarrierTicket(ticket);
        }
        let force_reset_version = is_slot_zero_reset(&command).then_some(state.desired_version);
        state.queue.push_back(Pending {
            command,
            published_at: now,
            ticket,
            force_reset_version,
        });
        shared
            .telemetry
            .record_barrier_publication(state.queue.len() as u64);
        shared.work.notify_one();
        BarrierTicket(ticket)
    }

    fn wait_for_barrier(&self, ticket: BarrierTicket, timeout: Duration) -> Result<(), FlushError> {
        let state = lock(&self.shared.state);
        let (state, _) = self
            .shared
            .progress
            .wait_timeout_while(state, timeout, |s| {
                s.written_ticket < ticket.0 && !s.faulted && !s.finished
            })
            .unwrap_or_else(|e| e.into_inner());
        if state.written_ticket >= ticket.0 {
            Ok(())
        } else if state.faulted {
            Err(FlushError::Faulted)
        } else if state.finished {
            Err(FlushError::Closed)
        } else {
            Err(FlushError::Timeout)
        }
    }

    fn is_faulted(&self) -> bool {
        self.shared.faulted.load(Ordering::SeqCst)
    }

    fn set_fault_waker(&self, waker: Option<FaultWaker>) {
        // Install first, then check, both under the waker lock. `fault` stores
        // the flag before it takes this lock, so either it sees the new waker
        // or this check sees the flag (possibly both; a waker is idempotent).
        let call_now = {
            let mut slot = lock(&self.shared.waker);
            slot.clone_from(&waker);
            waker.filter(|_| self.is_faulted())
        };
        if let Some(waker) = call_now {
            waker();
        }
    }

    fn telemetry(&self) -> Option<OutputTelemetry> {
        Some(self.output_telemetry())
    }
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

fn writer_main(
    shared: &PumpShared,
    mut transport: Option<Box<dyn HidTransport>>,
    raise_priority: bool,
) {
    if raise_priority {
        crate::platform::raise_writer_priority();
    }
    let outcome = catch_unwind(AssertUnwindSafe(|| writer_loop(shared, &mut transport)));
    match outcome {
        Ok(Exit::Shutdown) => {
            {
                let mut state = lock(&shared.state);
                state.accepting = false;
                state.queue.clear();
            }
            // Final StopAll: nothing the runtime published may outlive the pump.
            let _ = catch_unwind(AssertUnwindSafe(|| {
                write(
                    shared,
                    &mut transport,
                    shared.protocol.stop_all(),
                    shared.clock.now(),
                )
            }));
            drop(transport);
            let mut state = lock(&shared.state);
            state.finished = true;
            state.in_flight = false;
            shared.progress.notify_all();
        }
        Ok(Exit::Fault(reason)) => fault(shared, transport, reason),
        Err(payload) => fault(
            shared,
            transport,
            OutputFaultReason::Panic(panic_text(payload.as_ref())),
        ),
    }
}

/// Fault handling. Invariant: by the time anyone can observe the fault
/// (`wait_faulted`, `wait_for_barrier` or `flush` returning `Faulted`,
/// `is_faulted`, `fault`, the fault waker), the best-effort StopAll has been
/// attempted and the transport dropped, and all of those observations agree.
/// So the observable state is published in one critical section at the end,
/// and the waker runs only after it.
fn fault(
    shared: &PumpShared,
    mut transport: Option<Box<dyn HidTransport>>,
    reason: OutputFaultReason,
) {
    {
        let mut state = lock(&shared.state);
        state.accepting = false;
        state.faulting = true;
    }
    shared.telemetry.record_failure();
    let stop_all_written = catch_unwind(AssertUnwindSafe(|| {
        write(
            shared,
            &mut transport,
            shared.protocol.stop_all(),
            shared.clock.now(),
        )
        .is_ok()
    }))
    .unwrap_or(false);
    drop(transport);
    {
        let mut state = lock(&shared.state);
        state.queue.clear();
        state.desired_force = 0;
        state.submitted_version = state.desired_version;
        state.in_flight = false;
        state.fault = Some(OutputFault {
            reason,
            stop_all_written,
        });
        state.faulted = true;
        state.finished = true;
        shared.faulted.store(true, Ordering::SeqCst);
        shared.progress.notify_all();
    }
    let waker = lock(&shared.waker).clone();
    if let Some(waker) = waker {
        // A panicking waker must not leave `wait_faulted` callers hanging.
        let _ = catch_unwind(AssertUnwindSafe(|| waker()));
    }
    let mut state = lock(&shared.state);
    state.fault_handled = true;
    shared.progress.notify_all();
}

fn writer_loop(shared: &PumpShared, transport: &mut Option<Box<dyn HidTransport>>) -> Exit {
    let mut slot_zero_started = false;
    loop {
        let work = {
            let mut state = lock(&shared.state);
            loop {
                if state.shutdown {
                    return Exit::Shutdown;
                }
                if state.overflow {
                    state.faulting = true;
                    return Exit::Fault(OutputFaultReason::QueueOverflow);
                }
                if let Some(pending) = state.queue.pop_front() {
                    state.in_flight = true;
                    break Work::Barrier(pending);
                }
                if state.desired_version != state.submitted_version {
                    state.in_flight = true;
                    break Work::Force {
                        version: state.desired_version,
                        force: state.desired_force,
                        published_at: state.desired_published_at,
                    };
                }
                state = shared.work.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };

        let result = match &work {
            Work::Barrier(pending) => {
                write(shared, transport, pending.command, pending.published_at)
            }
            Work::Force {
                force,
                published_at,
                ..
            } => {
                if *force != 0 || slot_zero_started {
                    let operation = if slot_zero_started {
                        FirmwareSlotOperation::Update
                    } else {
                        FirmwareSlotOperation::Start
                    };
                    let command =
                        shared
                            .protocol
                            .constant(FirmwareSlot::CONSTANT, operation, *force);
                    write(shared, transport, command, *published_at)
                } else {
                    Ok(())
                }
            }
        };

        let mut state = lock(&shared.state);
        state.in_flight = false;
        if let Err(error) = result {
            if state.shutdown {
                // A write cancelled by shutdown is not a device fault.
                return Exit::Shutdown;
            }
            // In the critical section that clears `in_flight`, so a flush
            // never sees an idle pump between the failure and the fault.
            state.faulting = true;
            return Exit::Fault(OutputFaultReason::Write(error));
        }
        match work {
            Work::Barrier(pending) => {
                if let Some(version) = pending.force_reset_version {
                    slot_zero_started = false;
                    state.submitted_version = state.submitted_version.max(version);
                }
                state.written_ticket = state.written_ticket.max(pending.ticket);
            }
            Work::Force { version, force, .. } => {
                if force != 0 || slot_zero_started {
                    slot_zero_started = true;
                }
                state.submitted_version = state.submitted_version.max(version);
            }
        }
        shared.progress.notify_all();
    }
}

fn write(
    shared: &PumpShared,
    transport: &mut Option<Box<dyn HidTransport>>,
    command: LogitechCommand,
    published_at: Micros,
) -> Result<(), HidError> {
    let transport = transport.as_mut().ok_or(HidError::NotConnected)?;
    let report = format_command(&command, shared.report_id, shared.report_len)?;
    check_report_length(&report, transport.device().output_report_len)?;
    let submitted_at = shared.clock.now();
    shared
        .telemetry
        .record_submission(submitted_at.0.saturating_sub(published_at.0).max(0));
    transport.write_output_report(&report, shared.write_timeout)?;
    let completed_at = shared.clock.now();
    shared.telemetry.record_completion(
        completed_at.0.saturating_sub(published_at.0).max(0),
        completed_at.0.saturating_sub(submitted_at.0).max(0),
    );
    Ok(())
}
