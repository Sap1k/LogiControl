// SPDX-License-Identifier: GPL-3.0-or-later

//! The runtime thread and its handle.
//!
//! The thread owns a [`RuntimeCore`] (and therefore the mixer and the attached
//! output). Other threads reach the mixer only through
//! [`RuntimeHandle::invoke`]; output attachment, StopAll and shutdown are
//! commands executed on the same thread between ticks, so they are totally
//! ordered with rendering.

use crate::core::{Command, Completion, DetachedOutput, RuntimeCore, StepKind};
use crate::events::{DEFAULT_EVENT_CAPACITY, EventQueue, EventReceiver, RuntimeEvent};
use crate::sink::{FlushError, OutputSink};
use crate::steering::SteeringInput;
use crate::telemetry::{RuntimeTelemetry, RuntimeTelemetryRecorder};
use crate::timer::{TickTimer, TimerWaker};
use logicontrol_common::{Clock, Micros};
use logicontrol_engine::Mixer;
use logicontrol_protocol::ClassicWheelProtocol;
use std::collections::VecDeque;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::{JoinHandle, ThreadId};
use std::time::{Duration, Instant};

/// Name of the runtime thread (as the legacy one).
pub const RUNTIME_THREAD_NAME: &str = "LogiControl 500 Hz effect engine";
/// Default bound on waiting for the final StopAll at shutdown.
pub const DEFAULT_SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_millis(500);
/// Bound on waiting for the StopAll published by the internal-failure path.
pub const FAIL_SAFE_FLUSH_TIMEOUT: Duration = Duration::from_millis(250);
/// How long a caller whose command was dropped waits for the runtime to record why.
const TERMINATION_WAIT: Duration = Duration::from_secs(2);

/// Runtime thread options.
#[derive(Clone, Debug)]
pub struct RuntimeOptions {
    pub thread_name: String,
    /// Raise the thread to `THREAD_PRIORITY_HIGHEST` and MMCSS "Games"/critical.
    pub raise_priority: bool,
    /// How long shutdown waits for the final StopAll to be written.
    pub shutdown_flush_timeout: Duration,
    /// Host event queue capacity (see [`EventReceiver`] for the overflow policy).
    pub event_capacity: usize,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            thread_name: RUNTIME_THREAD_NAME.to_owned(),
            raise_priority: true,
            shutdown_flush_timeout: DEFAULT_SHUTDOWN_FLUSH_TIMEOUT,
            event_capacity: DEFAULT_EVENT_CAPACITY,
        }
    }
}

/// Why a runtime call failed.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum RuntimeError {
    /// The runtime has shut down (or is shutting down).
    Stopped,
    /// The runtime thread failed internally and stopped.
    Faulted { reason: String },
    /// The command was not started before the timeout. It has been cancelled
    /// and will never run.
    Timeout,
    /// The command had already started when the timeout elapsed. It runs to
    /// completion on the runtime thread and its result is discarded.
    TimeoutWhileRunning,
    /// An output is already attached.
    AlreadyAttached,
    /// Called on the runtime thread itself (it would wait for itself).
    OnRuntimeThread,
    /// The output stage did not confirm the StopAll.
    Flush(FlushError),
    /// The runtime could not be started.
    Start(String),
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stopped => f.write_str("the effect runtime has stopped"),
            Self::Faulted { reason } => write!(f, "the effect runtime failed: {reason}"),
            Self::Timeout => f.write_str(
                "the effect runtime did not start the command in time; it was cancelled",
            ),
            Self::TimeoutWhileRunning => f.write_str(
                "the effect runtime did not finish the command in time; its result was discarded",
            ),
            Self::AlreadyAttached => f.write_str("an output is already attached"),
            Self::OnRuntimeThread => f.write_str("this call cannot be made on the runtime thread"),
            Self::Flush(error) => write!(f, "the output stage did not confirm StopAll: {error}"),
            Self::Start(detail) => write!(f, "the effect runtime could not start: {detail}"),
        }
    }
}

impl std::error::Error for RuntimeError {}

/// Result of [`RuntimeHandle::stop_all_and_drain`].
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum DrainOutcome {
    /// The StopAll (and everything ordered before it) has been written.
    Written,
    /// No output was attached; the mixer was stopped.
    NoOutput,
}

/// Result of [`RuntimeHandle::shutdown`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum ShutdownOutcome {
    /// The final StopAll was written to the attached output.
    StopAllWritten,
    /// No output was attached.
    NoOutput,
    /// The final StopAll was published but not confirmed.
    StopAllNotConfirmed(FlushError),
    /// The runtime had already failed internally (its fail-safe path ran then).
    Faulted { reason: String },
    /// Called on the runtime thread: shutdown was requested but not awaited.
    NotJoined,
}

const RUNNING: u8 = 0;
const STOPPING: u8 = 1;
const STOPPED: u8 = 2;
const FAULTED: u8 = 3;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

struct Mailbox<M> {
    queue: VecDeque<(Micros, Command<M>)>,
    shutdown: bool,
}

struct Shared<M> {
    mailbox: Mutex<Mailbox<M>>,
    waker: TimerWaker,
    state: AtomicU8,
    fault_reason: Mutex<Option<String>>,
    /// Signalled (with ault_reason) when the thread reaches STOPPED or FAULTED.
    terminated: Condvar,
    shutdown_outcome: Mutex<Option<ShutdownOutcome>>,
    telemetry: Arc<RuntimeTelemetryRecorder>,
    events: Arc<EventQueue>,
    last_output: Mutex<Option<Arc<dyn OutputSink>>>,
    clock: Arc<dyn Clock>,
    mmcss_active: AtomicBool,
    core_dropped_events: AtomicU64,
    thread_id: OnceLock<ThreadId>,
    steering: SteeringInput,
}

impl<M> Shared<M> {
    fn not_running_error(&self) -> RuntimeError {
        if self.state.load(Ordering::SeqCst) == FAULTED {
            RuntimeError::Faulted {
                reason: lock(&self.fault_reason).clone().unwrap_or_default(),
            }
        } else {
            RuntimeError::Stopped
        }
    }

    /// The error for a command the runtime dropped. The command's guard is
    /// dropped while the thread unwinds, slightly before the thread records
    /// why; wait (bounded) for that record.
    fn abandoned_error(&self) -> RuntimeError {
        let reason = lock(&self.fault_reason);
        let _ = self
            .terminated
            .wait_timeout_while(reason, TERMINATION_WAIT, |_| {
                matches!(self.state.load(Ordering::SeqCst), RUNNING | STOPPING)
            })
            .unwrap_or_else(|e| e.into_inner());
        self.not_running_error()
    }

    fn set_terminal(&self, state: u8, reason: Option<String>) {
        let mut stored = lock(&self.fault_reason);
        if reason.is_some() {
            *stored = reason;
        }
        self.state.store(state, Ordering::SeqCst);
        self.terminated.notify_all();
    }

    fn on_runtime_thread(&self) -> bool {
        self.thread_id
            .get()
            .is_some_and(|id| *id == std::thread::current().id())
    }

    fn request_shutdown(&self) {
        {
            let mut mailbox = lock(&self.mailbox);
            mailbox.shutdown = true;
            let _ =
                self.state
                    .compare_exchange(RUNNING, STOPPING, Ordering::SeqCst, Ordering::SeqCst);
        }
        (self.waker)();
    }
}

enum ReplyState<R> {
    Pending,
    Running,
    Done(R),
    /// The caller timed out before the command started; it will not run.
    Cancelled,
    /// The caller timed out while the command ran; the result is discarded.
    CallerGone,
    /// The runtime dropped the command (stopped or faulted).
    Abandoned,
}

struct Reply<R> {
    state: Mutex<ReplyState<R>>,
    changed: Condvar,
}

struct ReplyGuard<R> {
    reply: Arc<Reply<R>>,
    finished: bool,
}

impl<R> ReplyGuard<R> {
    fn start(&self) -> bool {
        let mut state = lock(&self.reply.state);
        if matches!(*state, ReplyState::Pending) {
            *state = ReplyState::Running;
            true
        } else {
            false
        }
    }

    fn complete(mut self, value: R) {
        let mut state = lock(&self.reply.state);
        if matches!(*state, ReplyState::Running) {
            *state = ReplyState::Done(value);
        }
        self.finished = true;
        self.reply.changed.notify_all();
    }
}

impl<R> Drop for ReplyGuard<R> {
    fn drop(&mut self) {
        if !self.finished {
            let mut state = lock(&self.reply.state);
            if matches!(*state, ReplyState::Pending | ReplyState::Running) {
                *state = ReplyState::Abandoned;
            }
            self.reply.changed.notify_all();
        }
    }
}

impl<R> Reply<R> {
    fn wait(&self, timeout: Duration) -> Result<R, Option<RuntimeError>> {
        let state = lock(&self.state);
        let (mut state, _) = self
            .changed
            .wait_timeout_while(state, timeout, |s| {
                matches!(s, ReplyState::Pending | ReplyState::Running)
            })
            .unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *state, ReplyState::Abandoned) {
            ReplyState::Done(value) => Ok(value),
            ReplyState::Pending => {
                *state = ReplyState::Cancelled;
                Err(Some(RuntimeError::Timeout))
            }
            ReplyState::Running => {
                *state = ReplyState::CallerGone;
                Err(Some(RuntimeError::TimeoutWhileRunning))
            }
            // `None`: ask the runtime state whether it stopped or faulted.
            ReplyState::Abandoned | ReplyState::Cancelled | ReplyState::CallerGone => Err(None),
        }
    }
}

struct HandleInner<M: Mixer + 'static> {
    shared: Arc<Shared<M>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl<M: Mixer + 'static> HandleInner<M> {
    fn shutdown(&self) -> ShutdownOutcome {
        self.shared.request_shutdown();
        if self.shared.on_runtime_thread() {
            return ShutdownOutcome::NotJoined;
        }
        let worker = lock(&self.worker).take();
        if let Some(worker) = worker {
            let _ = worker.join();
        }
        if let Some(outcome) = lock(&self.shared.shutdown_outcome).clone() {
            return outcome;
        }
        match self.shared.not_running_error() {
            RuntimeError::Faulted { reason } => ShutdownOutcome::Faulted { reason },
            _ => ShutdownOutcome::NoOutput,
        }
    }
}

impl<M: Mixer + 'static> Drop for HandleInner<M> {
    fn drop(&mut self) {
        // The last handle going away is a normal shutdown.
        let _ = self.shutdown();
    }
}

/// A cloneable handle to a running effect runtime. When the last clone is
/// dropped the runtime shuts down (the same path as [`shutdown`](Self::shutdown)).
pub struct RuntimeHandle<M: Mixer + 'static> {
    inner: Arc<HandleInner<M>>,
}

impl<M: Mixer + 'static> Clone for RuntimeHandle<M> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<M: Mixer + 'static> fmt::Debug for RuntimeHandle<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimeHandle")
            .field("state", &self.inner.shared.state.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

/// Starts the runtime thread with an explicit clock and timer (tests use
/// `ManualClock` + [`crate::ManualTimer`]).
pub fn start<M: Mixer + 'static>(
    mixer: M,
    clock: Arc<dyn Clock>,
    timer: Box<dyn TickTimer>,
    options: RuntimeOptions,
) -> Result<RuntimeHandle<M>, RuntimeError> {
    let core = RuntimeCore::new(mixer, Arc::clone(&clock));
    core.set_steering_waker(timer.waker());
    let shared = Arc::new(Shared {
        mailbox: Mutex::new(Mailbox {
            queue: VecDeque::with_capacity(64),
            shutdown: false,
        }),
        waker: timer.waker(),
        state: AtomicU8::new(RUNNING),
        fault_reason: Mutex::new(None),
        terminated: Condvar::new(),
        shutdown_outcome: Mutex::new(None),
        telemetry: core.telemetry_recorder(),
        events: Arc::new(EventQueue::new(options.event_capacity)),
        last_output: Mutex::new(None),
        clock,
        mmcss_active: AtomicBool::new(false),
        core_dropped_events: AtomicU64::new(0),
        thread_id: OnceLock::new(),
        steering: core.steering_input(),
    });
    let thread_shared = Arc::clone(&shared);
    let worker = std::thread::Builder::new()
        .name(options.thread_name.clone())
        .spawn(move || runtime_main(thread_shared, core, timer, options))
        .map_err(|error| RuntimeError::Start(error.to_string()))?;
    Ok(RuntimeHandle {
        inner: Arc::new(HandleInner {
            shared,
            worker: Mutex::new(Some(worker)),
        }),
    })
}

/// Starts the runtime with the production clock (`QueryPerformanceCounter`)
/// and the high-resolution waitable timer.
pub fn start_default<M: Mixer + 'static>(
    mixer: M,
    options: RuntimeOptions,
) -> Result<RuntimeHandle<M>, RuntimeError> {
    let clock: Arc<dyn Clock> =
        Arc::new(crate::clock::QpcClock::new().map_err(|e| RuntimeError::Start(e.to_string()))?);
    let timer = crate::platform::Win32TickTimer::new(Arc::clone(&clock))
        .map_err(|e| RuntimeError::Start(format!("CreateWaitableTimerExW failed: {e}")))?;
    start(mixer, clock, Box::new(timer), options)
}

impl<M: Mixer + 'static> RuntimeHandle<M> {
    fn shared(&self) -> &Shared<M> {
        &self.inner.shared
    }

    fn enqueue(&self, command: Command<M>) -> Result<(), RuntimeError> {
        let shared = self.shared();
        let enqueued_at = shared.clock.now();
        {
            let mut mailbox = lock(&shared.mailbox);
            if mailbox.shutdown || shared.state.load(Ordering::SeqCst) != RUNNING {
                return Err(shared.not_running_error());
            }
            mailbox.queue.push_back((enqueued_at, command));
        }
        (shared.waker)();
        Ok(())
    }

    /// Runs `f` on the runtime thread with the core, between ticks; the
    /// result is rendered and published before this returns.
    fn invoke_core<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut RuntimeCore<M>, Micros) -> R + Send + 'static,
        timeout: Duration,
    ) -> Result<R, RuntimeError> {
        let shared = self.shared();
        if shared.on_runtime_thread() {
            return Err(RuntimeError::OnRuntimeThread);
        }
        if shared.state.load(Ordering::SeqCst) != RUNNING {
            return Err(shared.not_running_error());
        }
        let reply = Arc::new(Reply {
            state: Mutex::new(ReplyState::Pending),
            changed: Condvar::new(),
        });
        let guard = ReplyGuard {
            reply: Arc::clone(&reply),
            finished: false,
        };
        self.enqueue(Box::new(
            move |core: &mut RuntimeCore<M>, now| -> Option<Completion> {
                if !guard.start() {
                    return None;
                }
                let value = f(core, now);
                Some(Box::new(move || guard.complete(value)))
            },
        ))?;
        reply
            .wait(timeout)
            .map_err(|error| error.unwrap_or_else(|| shared.abandoned_error()))
    }

    /// Runs `f` on the runtime thread between ticks, then renders and publishes
    /// immediately; returns `f`'s result after that publication.
    ///
    /// This is the only way another thread touches the mixer. `now` is the
    /// runtime clock at the start of the command batch.
    ///
    /// Timeout semantics: if the command has not started when `timeout`
    /// elapses it is cancelled and never runs ([`RuntimeError::Timeout`]); if
    /// it has started it runs to completion and its result is discarded
    /// ([`RuntimeError::TimeoutWhileRunning`]). A panic in `f` is an internal
    /// failure of the runtime (see [`RuntimeEvent::RuntimeFaulted`]).
    pub fn invoke<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut M, Micros) -> R + Send + 'static,
        timeout: Duration,
    ) -> Result<R, RuntimeError> {
        self.invoke_core(move |core, now| f(core.mixer_mut(), now), timeout)
    }

    /// Attaches an output for `protocol`. On the runtime thread: the output
    /// policy is reset and the following render publishes, in order, the
    /// steering range, then either autocenter-disable (effects active) or the
    /// idle autocenter parameters and enable/disable, then the current force.
    /// That render has been published when this returns.
    pub fn attach_output(
        &self,
        sink: Arc<dyn OutputSink>,
        protocol: ClassicWheelProtocol,
        timeout: Duration,
    ) -> Result<(), RuntimeError> {
        let waker = Arc::clone(&self.shared().waker);
        self.invoke_core(
            move |core, _| core.attach_output(sink, protocol, Some(waker)),
            timeout,
        )?
        .map_err(|_| RuntimeError::AlreadyAttached)
    }

    /// Detaches the output on the runtime thread. A StopAll barrier is
    /// published to it as the last report the runtime ever gives it; wait for
    /// [`DetachedOutput::stop_all`] with [`OutputSink::wait_for_barrier`]
    /// before dropping it. `Ok(None)` when nothing was attached (for example
    /// because the runtime already detached a faulted output).
    pub fn detach_output(&self, timeout: Duration) -> Result<Option<DetachedOutput>, RuntimeError> {
        self.invoke_core(|core, _| core.detach_output(), timeout)
    }

    /// Calls [`Mixer::stop_all`], publishes the StopAll barrier immediately and
    /// waits (off the runtime thread) until the output has written it.
    /// `timeout` bounds the whole call.
    pub fn stop_all_and_drain(&self, timeout: Duration) -> Result<DrainOutcome, RuntimeError> {
        let started = Instant::now();
        let pending = self.invoke_core(|core, now| core.stop_all_now(now), timeout)?;
        match pending {
            None => Ok(DrainOutcome::NoOutput),
            Some((sink, ticket)) => {
                let remaining = timeout.saturating_sub(started.elapsed());
                sink.wait_for_barrier(ticket, remaining)
                    .map(|()| DrainOutcome::Written)
                    .map_err(RuntimeError::Flush)
            }
        }
    }

    /// The steering-position input for the wheel's input reader (soft stop).
    /// Every clone feeds the same latest-value mailbox, which the runtime
    /// thread reads at each step and feeds to [`Mixer::observe_steering_position`];
    /// see [`SteeringInput`] for the wake-up rule and what
    /// [`SteeringInput::clear`] guarantees. Works in every runtime state;
    /// after shutdown the samples are simply never read.
    pub fn steering_input(&self) -> SteeringInput {
        self.shared().steering.clone()
    }

    /// The host's event receiver (shared by all clones; use one consumer).
    pub fn events(&self) -> EventReceiver {
        EventReceiver::new(Arc::clone(&self.shared().events))
    }

    /// A snapshot of the runtime counters, including the output stage that
    /// is (or was last) attached.
    pub fn telemetry(&self) -> RuntimeTelemetry {
        let shared = self.shared();
        let mut snapshot = shared.telemetry.snapshot();
        snapshot.dropped_events =
            shared.events.dropped() + shared.core_dropped_events.load(Ordering::Relaxed);
        snapshot.mmcss_active = shared.mmcss_active.load(Ordering::Relaxed);
        snapshot.output = lock(&shared.last_output)
            .as_ref()
            .and_then(|sink| sink.telemetry());
        snapshot
    }

    /// True until shutdown is requested or the runtime faults.
    pub fn is_running(&self) -> bool {
        self.shared().state.load(Ordering::SeqCst) == RUNNING
    }

    /// The internal-failure reason, once faulted.
    pub fn fault_reason(&self) -> Option<String> {
        lock(&self.shared().fault_reason).clone()
    }

    /// Normal shutdown: commands already queued run, then on the runtime
    /// thread [`Mixer::stop_all`] is called, the result published, a final
    /// StopAll barrier published and the output detached; the thread waits up
    /// to [`RuntimeOptions::shutdown_flush_timeout`] for that StopAll to be
    /// written, then exits. This call joins the thread. Idempotent.
    pub fn shutdown(&self) -> ShutdownOutcome {
        self.inner.shutdown()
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

fn forward<M: Mixer>(shared: &Shared<M>, core: &mut RuntimeCore<M>, seen_generation: &mut u64) {
    for event in core.drain_events() {
        shared.events.push(event);
    }
    if core.output_generation() != *seen_generation {
        *seen_generation = core.output_generation();
        if let Some(output) = core.output() {
            *lock(&shared.last_output) = Some(Arc::clone(output));
        }
    }
    shared
        .core_dropped_events
        .store(core.dropped_events(), Ordering::Relaxed);
}

fn runtime_main<M: Mixer + 'static>(
    shared: Arc<Shared<M>>,
    mut core: RuntimeCore<M>,
    mut timer: Box<dyn TickTimer>,
    options: RuntimeOptions,
) {
    let _ = shared.thread_id.set(std::thread::current().id());
    let (mmcss, priority_error) = if options.raise_priority {
        crate::platform::raise_runtime_priority()
    } else {
        (None, None)
    };
    shared
        .mmcss_active
        .store(mmcss.is_some(), Ordering::Relaxed);
    if let Some(detail) = priority_error {
        shared
            .events
            .push(RuntimeEvent::PriorityUnavailable { detail });
    }

    let mut seen_generation = core.output_generation();
    let mut local: VecDeque<(Micros, Command<M>)> = VecDeque::with_capacity(64);
    let result = catch_unwind(AssertUnwindSafe(|| {
        loop {
            let shutdown = {
                let mut mailbox = lock(&shared.mailbox);
                std::mem::swap(&mut mailbox.queue, &mut local);
                mailbox.shutdown
            };
            for (enqueued_at, command) in local.drain(..) {
                core.submit(enqueued_at, command);
            }
            loop {
                let report = core.step(shared.clock.now());
                forward(&shared, &mut core, &mut seen_generation);
                if report.kind == StepKind::Idle {
                    break;
                }
            }
            if shutdown {
                break;
            }
            timer.wait(core.next_deadline());
        }
    }));

    match result {
        Ok(()) => {
            let detached = core.shutdown(shared.clock.now());
            forward(&shared, &mut core, &mut seen_generation);
            let outcome = match detached {
                None => ShutdownOutcome::NoOutput,
                Some(DetachedOutput { sink, stop_all }) => {
                    match sink.wait_for_barrier(stop_all, options.shutdown_flush_timeout) {
                        Ok(()) => ShutdownOutcome::StopAllWritten,
                        Err(error) => ShutdownOutcome::StopAllNotConfirmed(error),
                    }
                }
            };
            *lock(&shared.shutdown_outcome) = Some(outcome);
            let abandoned = {
                let mut mailbox = lock(&shared.mailbox);
                shared.set_terminal(STOPPED, None);
                std::mem::take(&mut mailbox.queue)
            };
            drop(abandoned);
            drop(core);
            shared.events.push(RuntimeEvent::Stopped);
        }
        Err(payload) => {
            let reason = panic_text(payload.as_ref());
            let abandoned = {
                let mut mailbox = lock(&shared.mailbox);
                shared.set_terminal(FAULTED, Some(reason.clone()));
                std::mem::take(&mut mailbox.queue)
            };
            shared.telemetry.record_runtime_fault();
            // Output first: it does not depend on the (possibly broken) mixer.
            let detached = catch_unwind(AssertUnwindSafe(|| core.fail_safe()))
                .ok()
                .flatten();
            let now = shared.clock.now();
            let _ = catch_unwind(AssertUnwindSafe(|| core.mixer_mut().stop_all(now)));
            if let Some(DetachedOutput { sink, stop_all }) = detached {
                let _ = sink.wait_for_barrier(stop_all, FAIL_SAFE_FLUSH_TIMEOUT);
            }
            *lock(&shared.shutdown_outcome) = Some(ShutdownOutcome::Faulted {
                reason: reason.clone(),
            });
            drop(abandoned);
            // Dropping the core fails its pending commands; a panicking drop
            // of the mixer must not escape the thread silently either.
            let _ = catch_unwind(AssertUnwindSafe(move || drop(core)));
            shared.events.push(RuntimeEvent::RuntimeFaulted { reason });
        }
    }
    drop(mmcss);
}
