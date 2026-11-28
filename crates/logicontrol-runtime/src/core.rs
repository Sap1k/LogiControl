// SPDX-License-Identifier: GPL-3.0-or-later

//! The sans-IO 500 Hz tick core (the loop body and `RenderAndPublish` of the
//! legacy `EffectRuntime`).
//!
//! [`RuntimeCore::step`] performs exactly one iteration of the legacy loop for
//! a given `now`. It never sleeps, spawns or reads a device; the only clock it
//! reads is the injected one, for post-render timestamps (computation time,
//! missed deadlines and command latency). Tests drive it with a
//! [`logicontrol_common::ManualClock`] and a recording sink.

use crate::events::RuntimeEvent;
use crate::sink::{BarrierTicket, FaultWaker, OutputSink};
use crate::steering::{self, SteeringInput, SteeringMailbox};
use crate::telemetry::{RuntimeTelemetry, RuntimeTelemetryRecorder};
use crate::timer::TimerWaker;
use logicontrol_common::{Clock, Micros};
use logicontrol_engine::{CoordinatorEvent, Mixer, MixerSnapshot};
use logicontrol_protocol::{ClassicWheelProtocol, FirmwareSlot, LogitechCommand};
use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;

/// Mixing rate.
pub const FREQUENCY_HZ: i64 = 500;
/// Tick period (2 ms).
pub const PERIOD: Micros = Micros(1_000_000 / FREQUENCY_HZ);
/// The waitable timer is armed this much before the deadline; the rest is spun on QPC.
pub const DEADLINE_GUARD: Micros = Micros(250);
/// Pending host events kept by the core between drains; older non-critical ones are dropped.
pub const CORE_EVENT_CAPACITY: usize = 256;
/// Commands reserved without allocation per batch.
const COMMAND_RESERVE: usize = 64;

/// Runs after the post-command render has been published (used to acknowledge `invoke`).
pub type Completion = Box<dyn FnOnce() + Send>;

/// A unit of work executed on the runtime thread between ticks. It may return a
/// [`Completion`] that runs once the batch has been rendered and published.
pub type Command<M> = Box<dyn FnOnce(&mut RuntimeCore<M>, Micros) -> Option<Completion> + Send>;

struct QueuedCommand<M> {
    command: Command<M>,
    enqueued_at: Micros,
}

/// What [`RuntimeCore::step`] did.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum StepKind {
    /// Nothing was due.
    Idle,
    /// A timer tick was rendered.
    Tick,
    /// Pending commands ran, then the result was rendered and published.
    Commands,
    /// The attached sink had faulted: it was detached and the mixer stopped.
    OutputFault,
}

/// The result of one [`RuntimeCore::step`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct StepReport {
    pub kind: StepKind,
    /// The mixer snapshot rendered by this step (`None` when idle).
    pub snapshot: Option<MixerSnapshot>,
    /// Whole periods skipped by this tick.
    pub missed_deadlines: u64,
    /// Commands executed by this step.
    pub commands: u32,
    /// When the next tick is due; `None` while the mixer is idle.
    pub next_deadline: Option<Micros>,
}

/// An output sink removed from the runtime, with the ticket of the StopAll
/// barrier published to it as its last report.
pub struct DetachedOutput {
    pub sink: Arc<dyn OutputSink>,
    pub stop_all: BarrierTicket,
}

impl fmt::Debug for DetachedOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DetachedOutput")
            .field("sink", &self.sink.id())
            .field("stop_all", &self.stop_all)
            .finish()
    }
}

/// [`RuntimeCore::attach_output`] refused.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum AttachError {
    /// An output is already attached; detach it first (legacy threw the same).
    AlreadyAttached,
}

/// The tick core. Owns the mixer and the attached output sink.
pub struct RuntimeCore<M> {
    mixer: M,
    clock: Arc<dyn Clock>,
    protocol: Option<ClassicWheelProtocol>,
    sink: Option<Arc<dyn OutputSink>>,
    output_generation: u64,
    had_active_effects: bool,
    applied_range: Option<i32>,
    applied_idle_autocenter: Option<i32>,
    deadline: Option<Micros>,
    commands: VecDeque<QueuedCommand<M>>,
    batch_enqueued: Vec<Micros>,
    completions: Vec<Completion>,
    mixer_events: Vec<CoordinatorEvent>,
    events: VecDeque<RuntimeEvent>,
    dropped_events: u64,
    last_barrier: Option<BarrierTicket>,
    telemetry: Arc<RuntimeTelemetryRecorder>,
    steering: Arc<SteeringMailbox>,
}

impl<M: Mixer> fmt::Debug for RuntimeCore<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimeCore")
            .field("output", &self.sink.as_ref().map(|s| s.id()))
            .field("deadline", &self.deadline)
            .field("had_active_effects", &self.had_active_effects)
            .field("applied_range", &self.applied_range)
            .field("applied_idle_autocenter", &self.applied_idle_autocenter)
            .field("pending_commands", &self.commands.len())
            .finish_non_exhaustive()
    }
}

impl<M: Mixer> RuntimeCore<M> {
    /// A core with no output attached. `clock` supplies post-render timestamps.
    pub fn new(mixer: M, clock: Arc<dyn Clock>) -> Self {
        let deadline = mixer
            .has_active_effects()
            .then(|| clock.now().saturating_add(PERIOD));
        Self {
            steering: Arc::new(SteeringMailbox::new(Arc::clone(&clock))),
            mixer,
            clock,
            protocol: None,
            sink: None,
            output_generation: 0,
            had_active_effects: false,
            applied_range: None,
            applied_idle_autocenter: None,
            deadline,
            commands: VecDeque::with_capacity(COMMAND_RESERVE),
            batch_enqueued: Vec::with_capacity(COMMAND_RESERVE),
            completions: Vec::with_capacity(COMMAND_RESERVE),
            mixer_events: Vec::with_capacity(CORE_EVENT_CAPACITY),
            events: VecDeque::with_capacity(CORE_EVENT_CAPACITY + 8),
            dropped_events: 0,
            last_barrier: None,
            telemetry: Arc::new(RuntimeTelemetryRecorder::default()),
        }
    }

    pub fn mixer(&self) -> &M {
        &self.mixer
    }

    pub fn mixer_mut(&mut self) -> &mut M {
        &mut self.mixer
    }

    /// The attached sink, if any.
    pub fn output(&self) -> Option<&Arc<dyn OutputSink>> {
        self.sink.as_ref()
    }

    /// Increments whenever an output is attached or removed.
    pub fn output_generation(&self) -> u64 {
        self.output_generation
    }

    /// When the next tick is due; `None` while the mixer is idle.
    pub fn next_deadline(&self) -> Option<Micros> {
        self.deadline
    }

    /// Commands waiting for the next [`step`](Self::step).
    pub fn pending_commands(&self) -> usize {
        self.commands.len()
    }

    /// Events dropped because nobody drained them.
    pub fn dropped_events(&self) -> u64 {
        self.dropped_events
    }

    pub fn telemetry(&self) -> RuntimeTelemetry {
        let mut snapshot = self.telemetry.snapshot();
        snapshot.output = self.sink.as_ref().and_then(|sink| sink.telemetry());
        snapshot
    }

    pub(crate) fn telemetry_recorder(&self) -> Arc<RuntimeTelemetryRecorder> {
        Arc::clone(&self.telemetry)
    }

    /// A handle through which another thread reports the steering position.
    /// Every handle feeds this core's single latest-value mailbox, which
    /// [`step`](Self::step) reads first (see [`SteeringInput`]).
    pub fn steering_input(&self) -> SteeringInput {
        SteeringInput::new(Arc::clone(&self.steering))
    }

    /// Installs the callback [`SteeringInput`] uses to wake whoever drives
    /// this core (the runtime thread installs its timer's waker). Can be set
    /// once; returns false if a waker was already installed.
    pub fn set_steering_waker(&self, waker: TimerWaker) -> bool {
        self.steering.set_waker(waker)
    }

    /// Queues a command for the next step. `enqueued_at` is used for the
    /// command-to-mix latency histogram.
    pub fn submit(&mut self, enqueued_at: Micros, command: Command<M>) {
        self.commands.push_back(QueuedCommand {
            command,
            enqueued_at,
        });
    }

    /// Queues a closure over the mixer (convenience for [`submit`](Self::submit)).
    pub fn submit_mixer(
        &mut self,
        enqueued_at: Micros,
        f: impl FnOnce(&mut M, Micros) + Send + 'static,
    ) where
        M: 'static,
    {
        self.submit(
            enqueued_at,
            Box::new(move |core: &mut RuntimeCore<M>, now| {
                f(&mut core.mixer, now);
                None
            }),
        );
    }

    /// Removes and yields every pending host event, oldest first.
    pub fn drain_events(&mut self) -> std::collections::vec_deque::Drain<'_, RuntimeEvent> {
        self.events.drain(..)
    }

    /// One iteration of the legacy loop.
    ///
    /// In priority order: a faulted sink is detached and the mixer stopped
    /// (legacy `Faulted` wait handle); a due tick is rendered (legacy timer,
    /// which `WaitAny` preferred); pending commands run, then one render is
    /// published (legacy `commandReady`). Otherwise nothing happens.
    ///
    /// Before any of that, the newest steering sample published through a
    /// [`SteeringInput`] (if any) is fed to
    /// [`Mixer::observe_steering_position`] (a pending clear is fed as a
    /// neutral position, see [`SteeringInput::clear`]). If that makes an idle
    /// mixer active (the range lock engaged with a boundary force), a tick is
    /// armed for `now`, so this same step renders and publishes it.
    pub fn step(&mut self, now: Micros) -> StepReport {
        self.take_steering(now);
        let report = if self.sink.as_ref().is_some_and(|sink| sink.is_faulted()) {
            self.handle_output_fault(now)
        } else if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.tick(now)
        } else if !self.commands.is_empty() {
            self.run_commands(now)
        } else {
            StepReport {
                kind: StepKind::Idle,
                snapshot: None,
                missed_deadlines: 0,
                commands: 0,
                next_deadline: self.deadline,
            }
        };
        self.collect_mixer_events();
        report
    }

    /// Attaches `sink` for `protocol` and resets the output policy (legacy
    /// `Attach` + `ResetOutputPolicyForAttach`): the next render re-sends the
    /// range and the idle autocenter (or disables autocenter if effects are
    /// active). When called from a command, that render happens right after
    /// the batch.
    pub fn attach_output(
        &mut self,
        sink: Arc<dyn OutputSink>,
        protocol: ClassicWheelProtocol,
        fault_waker: Option<FaultWaker>,
    ) -> Result<(), AttachError> {
        if self.sink.is_some() {
            return Err(AttachError::AlreadyAttached);
        }
        self.protocol = Some(protocol);
        self.applied_range = None;
        self.applied_idle_autocenter = None;
        self.had_active_effects = false;
        sink.set_fault_waker(fault_waker);
        self.sink = Some(sink);
        self.output_generation += 1;
        Ok(())
    }

    /// Detaches the output. A StopAll barrier is published to it first, so it
    /// is the last report the runtime ever gives that sink; nothing is published
    /// to the sink afterwards. Returns `None` when nothing was attached.
    pub fn detach_output(&mut self) -> Option<DetachedOutput> {
        let sink = self.sink.take()?;
        sink.set_fault_waker(None);
        let stop_all = self.stop_all_command();
        let ticket = sink.publish_barrier(stop_all);
        self.output_generation += 1;
        Some(DetachedOutput {
            sink,
            stop_all: ticket,
        })
    }

    /// Calls [`Mixer::stop_all`] and publishes the result immediately.
    /// Returns the attached sink and the ticket of the last ordered report of
    /// that render (which follows the StopAll barrier in the sink's FIFO).
    pub fn stop_all_now(&mut self, now: Micros) -> Option<(Arc<dyn OutputSink>, BarrierTicket)> {
        self.last_barrier = None;
        self.mixer.stop_all(now);
        self.render_and_publish(now);
        if self.last_barrier.is_none() {
            let stop_all = self.stop_all_command();
            if let Some(sink) = &self.sink {
                self.last_barrier = Some(sink.publish_barrier(stop_all));
            }
        }
        let sink = self.sink.as_ref()?;
        Some((Arc::clone(sink), self.last_barrier.unwrap_or_default()))
    }

    /// Normal shutdown (legacy loop exit plus `Dispose`): [`Mixer::stop_all`],
    /// render and publish, then a final StopAll barrier, and the output is
    /// detached. Returns the detached output so the caller can wait for the
    /// final StopAll.
    pub fn shutdown(&mut self, now: Micros) -> Option<DetachedOutput> {
        self.mixer.stop_all(now);
        self.render_and_publish(now);
        self.collect_mixer_events();
        self.deadline = None;
        self.detach_output()
    }

    /// Internal-failure path. Does not touch the mixer (it may be the reason
    /// for the failure): publishes force 0 and a StopAll barrier to the
    /// attached sink and detaches it.
    pub fn fail_safe(&mut self) -> Option<DetachedOutput> {
        self.deadline = None;
        if let Some(sink) = &self.sink {
            sink.publish_software_force(0);
        }
        self.detach_output()
    }

    /// Delivers the pending steering sample or clear, arming an immediate
    /// tick when it woke the mixer up.
    fn take_steering(&mut self, now: Micros) {
        let Some(pending) = self.steering.take() else {
            return;
        };
        if steering::deliver(&mut self.mixer, now, pending) {
            self.telemetry.record_steering_sample();
        }
        if self.deadline.is_none() && self.mixer.has_active_effects() {
            self.deadline = Some(now);
        }
    }

    fn stop_all_command(&self) -> LogitechCommand {
        match &self.protocol {
            Some(protocol) => protocol.stop_all(),
            // Every classic protocol uses the same StopAll; this is only
            // reachable without an attached sink.
            None => LogitechCommand([0xF3, 0, 0, 0, 0, 0, 0]),
        }
    }

    fn after(&self, now: Micros) -> Micros {
        Micros(self.clock.now().0.max(now.0))
    }

    fn rearm_after_commands(&mut self, after: Micros) {
        if !self.mixer.has_active_effects() {
            self.deadline = None;
        } else if self.deadline.is_none() {
            self.deadline = Some(after.saturating_add(PERIOD));
        }
    }

    fn handle_output_fault(&mut self, now: Micros) -> StepReport {
        let mut output = None;
        if let Some(sink) = self.sink.take() {
            sink.set_fault_waker(None);
            output = Some(sink.id());
            self.output_generation += 1;
        }
        self.telemetry.record_output_fault();
        if let Some(output) = output {
            self.push_event(RuntimeEvent::OutputFaulted { output });
        }
        self.mixer.stop_all(now);
        let snapshot = self.render_and_publish(now);
        let after = self.after(now);
        self.deadline = None;
        self.rearm_after_commands(after);
        StepReport {
            kind: StepKind::OutputFault,
            snapshot: Some(snapshot),
            missed_deadlines: 0,
            commands: 0,
            next_deadline: self.deadline,
        }
    }

    fn tick(&mut self, now: Micros) -> StepReport {
        let deadline = self.deadline.unwrap_or(now);
        let jitter = now.0.saturating_sub(deadline.0);
        let snapshot = self.render_and_publish(now);
        let after = self.after(now);
        let computation = after.0.saturating_sub(now.0);
        let mut next = deadline.saturating_add(PERIOD);
        let mut missed = 0u64;
        if next <= after {
            let periods = (after.0 - next.0) / PERIOD.0 + 1;
            next = Micros(next.0.saturating_add(periods.saturating_mul(PERIOD.0)));
            missed = periods as u64;
        }
        self.telemetry
            .record_tick(jitter, computation, missed, PERIOD.0);
        self.deadline = self.mixer.has_active_effects().then_some(next);
        StepReport {
            kind: StepKind::Tick,
            snapshot: Some(snapshot),
            missed_deadlines: missed,
            commands: 0,
            next_deadline: self.deadline,
        }
    }

    fn run_commands(&mut self, now: Micros) -> StepReport {
        self.batch_enqueued.clear();
        let mut count = 0u32;
        while let Some(queued) = self.commands.pop_front() {
            self.batch_enqueued.push(queued.enqueued_at);
            if let Some(completion) = (queued.command)(self, now) {
                self.completions.push(completion);
            }
            count = count.saturating_add(1);
        }
        let snapshot = self.render_and_publish(now);
        let mixed_at = self.after(now);
        for enqueued_at in &self.batch_enqueued {
            self.telemetry
                .record_command(mixed_at.0.saturating_sub(enqueued_at.0));
        }
        for completion in self.completions.drain(..) {
            completion();
        }
        self.rearm_after_commands(mixed_at);
        StepReport {
            kind: StepKind::Commands,
            snapshot: Some(snapshot),
            missed_deadlines: 0,
            commands: count,
            next_deadline: self.deadline,
        }
    }

    fn publish(&mut self, make: impl FnOnce(&ClassicWheelProtocol) -> LogitechCommand) {
        if let (Some(sink), Some(protocol)) = (&self.sink, &self.protocol) {
            self.last_barrier = Some(sink.publish_barrier(make(protocol)));
        }
    }

    fn publish_force(&self, force: i32) {
        if let Some(sink) = &self.sink {
            sink.publish_software_force(force);
        }
    }

    fn publish_condition_changes(&mut self) {
        while let Some(change) = self.mixer.pop_condition_change() {
            if let Some(sink) = &self.sink {
                sink.publish_condition_change(&change);
            }
        }
    }

    /// Legacy `RenderAndPublish`, statement for statement.
    pub(crate) fn render_and_publish(&mut self, now: Micros) -> MixerSnapshot {
        let snapshot = self.mixer.render(now);
        if self.mixer.take_stop_all_barrier() {
            self.publish(ClassicWheelProtocol::stop_all);
        }

        let settings = self.mixer.runtime_settings();
        if self.applied_range != Some(settings.range_degrees) {
            let mut unsupported = false;
            if let (Some(sink), Some(protocol)) = (&self.sink, &self.protocol) {
                match protocol.range(settings.range_degrees) {
                    Ok(sequence) => {
                        for command in sequence.as_slice() {
                            self.last_barrier = Some(sink.publish_barrier(*command));
                        }
                    }
                    Err(_) => unsupported = true,
                }
            }
            if unsupported {
                self.telemetry.record_unsupported_range();
                self.push_event(RuntimeEvent::UnsupportedRange {
                    degrees: settings.range_degrees,
                });
            }
            self.applied_range = Some(settings.range_degrees);
        }

        if self.mixer.is_output_inhibited() {
            self.publish_force(0);
            self.publish_condition_changes();
            if self.had_active_effects {
                self.publish(|p| p.slot_stop(FirmwareSlot::CONSTANT));
            }
            if self.applied_idle_autocenter != Some(0) {
                self.publish(|p| p.autocenter_parameters(0));
                self.publish(ClassicWheelProtocol::disable_autocenter);
                self.applied_idle_autocenter = Some(0);
            }
            self.had_active_effects = false;
            return snapshot;
        }

        let active = snapshot.active_effect_count > 0;
        if active && !self.had_active_effects {
            self.publish(ClassicWheelProtocol::disable_autocenter);
        }

        self.publish_force(snapshot.software_force);
        self.publish_condition_changes();

        let idle = settings.idle_autocenter;
        if !active && (self.had_active_effects || self.applied_idle_autocenter != Some(idle)) {
            if self.had_active_effects {
                self.publish(|p| p.slot_stop(FirmwareSlot::CONSTANT));
            }
            self.publish(|p| p.autocenter_parameters(idle));
            if idle > 0 {
                self.publish(ClassicWheelProtocol::enable_autocenter);
            } else {
                self.publish(ClassicWheelProtocol::disable_autocenter);
            }
            self.applied_idle_autocenter = Some(idle);
        }

        self.had_active_effects = active;
        snapshot
    }

    fn collect_mixer_events(&mut self) {
        let mut pending = std::mem::take(&mut self.mixer_events);
        self.mixer.drain_events(&mut pending);
        for event in pending.drain(..) {
            self.push_event(RuntimeEvent::Coordinator(event));
        }
        self.mixer_events = pending;
    }

    pub(crate) fn push_event(&mut self, event: RuntimeEvent) {
        if self.events.len() >= CORE_EVENT_CAPACITY {
            if let Some(index) = self.events.iter().position(|e| !e.is_critical()) {
                self.events.remove(index);
                self.dropped_events += 1;
            } else if !event.is_critical() {
                self.dropped_events += 1;
                return;
            }
        }
        self.events.push_back(event);
    }
}
