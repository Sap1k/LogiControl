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
use logicontrol_common::{Clock, Micros, ignore_poison, lock, panic_text};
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
use std::sync::{Arc, Condvar, Mutex};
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

/// Where the pump is in its life. Publications are accepted only while
/// [`Running`](Self::Running); every later state refuses them.
#[derive(Debug)]
enum Lifecycle {
    /// Accepting publications; the writer works through them.
    Running,
    /// A barrier did not fit in the ordered FIFO. The writer turns this into a
    /// [`OutputFaultReason::QueueOverflow`] fault unless shutdown wins first.
    Overflowed,
    /// [`HidOutputPump::shutdown`] was requested: the writer stops, writes a
    /// final StopAll and drops the transport.
    ShuttingDown,
    /// Fault handling has begun (StopAll attempt, transport drop) but is not
    /// yet observable as a fault: flushes keep waiting, nothing reports done.
    Faulting,
    /// The writer exited after a shutdown; the transport is dropped.
    Finished,
    /// The pump faulted; the StopAll was attempted and the transport dropped.
    /// Entered in the same critical section that sets `PumpShared::faulted`.
    Faulted {
        fault: OutputFault,
        /// The fault waker (if any) has returned: fault handling is complete.
        handled: bool,
    },
}

impl Lifecycle {
    /// The writer has exited and nothing more will be written.
    fn is_terminal(&self) -> bool {
        matches!(self, Self::Finished | Self::Faulted { .. })
    }

    fn is_faulted(&self) -> bool {
        matches!(self, Self::Faulted { .. })
    }
}

struct PumpState {
    lifecycle: Lifecycle,
    queue: VecDeque<Pending>,
    issued_ticket: u64,
    written_ticket: u64,
    desired_force: i32,
    desired_published_at: Micros,
    desired_version: u64,
    submitted_version: u64,
    in_flight: bool,
}

impl PumpState {
    /// True while anything published has not been written (or discarded) yet,
    /// or fault handling has begun.
    fn busy(&self) -> bool {
        matches!(
            self.lifecycle,
            Lifecycle::Faulting | Lifecycle::Faulted { .. }
        ) || !self.queue.is_empty()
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
    /// Lock-free mirror of [`Lifecycle::Faulted`] for [`OutputSink::is_faulted`];
    /// only ever stored while `state` is locked, before waiters are notified.
    faulted: AtomicBool,
    waker: Mutex<Option<FaultWaker>>,
    canceller: Box<dyn Fn() + Send + Sync>,
    telemetry: OutputTelemetryRecorder,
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
                lifecycle: Lifecycle::Running,
                queue: VecDeque::with_capacity(capacity),
                issued_ticket: 0,
                written_ticket: 0,
                desired_force: 0,
                desired_published_at: Micros::ZERO,
                desired_version: 0,
                submitted_version: 0,
                in_flight: false,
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
        match &lock(&self.shared.state).lifecycle {
            Lifecycle::Faulted { fault, .. } => Some(fault.clone()),
            _ => None,
        }
    }

    /// Waits up to `timeout` for the pump to fault and fault handling to
    /// complete: StopAll attempted, transport dropped, [`fault`](Self::fault)
    /// and [`is_faulted`](OutputSink::is_faulted) set, and the fault waker (if
    /// any) has returned. This is the last fault signal the pump gives.
    pub fn wait_faulted(&self, timeout: Duration) -> bool {
        let state = lock(&self.shared.state);
        let (state, _) = ignore_poison(self.shared.progress.wait_timeout_while(
            state,
            timeout,
            |s| !fault_handled(s),
        ));
        fault_handled(&state)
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
        let (state, _) = ignore_poison(self.shared.progress.wait_timeout_while(
            state,
            timeout,
            |s| !s.lifecycle.is_terminal() && s.busy(),
        ));
        if state.lifecycle.is_faulted() {
            Err(FlushError::Faulted)
        } else if state.busy() {
            if state.lifecycle.is_terminal() {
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
            if matches!(state.lifecycle, Lifecycle::Running | Lifecycle::Overflowed) {
                state.lifecycle = Lifecycle::ShuttingDown;
            }
            self.shared.work.notify_all();
        }
        let grace = self.shared.write_timeout * 2 + Duration::from_millis(100);
        let finished = {
            let state = lock(&self.shared.state);
            let (state, _) = ignore_poison(self.shared.progress.wait_timeout_while(
                state,
                grace,
                |s| !s.lifecycle.is_terminal(),
            ));
            state.lifecycle.is_terminal()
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
        if !matches!(state.lifecycle, Lifecycle::Running) {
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
        if !matches!(state.lifecycle, Lifecycle::Running) {
            // Never written; waiters see the fault or the shutdown.
            return BarrierTicket(ticket);
        }
        if state.queue.len() >= shared.capacity {
            state.lifecycle = Lifecycle::Overflowed;
            shared.work.notify_one();
            return BarrierTicket(ticket);
        }
        let force_reset_version =
            is_slot_zero_reset(&shared.protocol, &command).then_some(state.desired_version);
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
        let (state, _) = ignore_poison(self.shared.progress.wait_timeout_while(
            state,
            timeout,
            |s| s.written_ticket < ticket.0 && !s.lifecycle.is_terminal(),
        ));
        if state.written_ticket >= ticket.0 {
            Ok(())
        } else if state.lifecycle.is_faulted() {
            Err(FlushError::Faulted)
        } else if state.lifecycle.is_terminal() {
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
            lock(&shared.state).queue.clear();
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
            state.lifecycle = Lifecycle::Finished;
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
    lock(&shared.state).lifecycle = Lifecycle::Faulting;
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
        state.lifecycle = Lifecycle::Faulted {
            fault: OutputFault {
                reason,
                stop_all_written,
            },
            handled: false,
        };
        shared.faulted.store(true, Ordering::SeqCst);
        shared.progress.notify_all();
    }
    let waker = lock(&shared.waker).clone();
    if let Some(waker) = waker {
        // A panicking waker must not leave `wait_faulted` callers hanging.
        let _ = catch_unwind(AssertUnwindSafe(|| waker()));
    }
    let mut state = lock(&shared.state);
    if let Lifecycle::Faulted { handled, .. } = &mut state.lifecycle {
        *handled = true;
    }
    shared.progress.notify_all();
}

/// The fault waker (if any) has returned after a fault: fault handling is complete.
fn fault_handled(state: &PumpState) -> bool {
    matches!(state.lifecycle, Lifecycle::Faulted { handled: true, .. })
}

fn writer_loop(shared: &PumpShared, transport: &mut Option<Box<dyn HidTransport>>) -> Exit {
    let mut slot_zero_started = false;
    loop {
        let work = {
            let mut state = lock(&shared.state);
            loop {
                match state.lifecycle {
                    Lifecycle::ShuttingDown => return Exit::Shutdown,
                    Lifecycle::Overflowed => {
                        state.lifecycle = Lifecycle::Faulting;
                        return Exit::Fault(OutputFaultReason::QueueOverflow);
                    }
                    _ => {}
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
                state = ignore_poison(shared.work.wait(state));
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
            if matches!(state.lifecycle, Lifecycle::ShuttingDown) {
                // A write cancelled by shutdown is not a device fault.
                return Exit::Shutdown;
            }
            // In the critical section that clears `in_flight`, so a flush
            // never sees an idle pump between the failure and the fault.
            state.lifecycle = Lifecycle::Faulting;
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
