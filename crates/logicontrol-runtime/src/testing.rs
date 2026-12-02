// SPDX-License-Identifier: GPL-3.0-or-later

//! Test helpers for this and other crates (feature `testing`): a recording
//! [`OutputSink`] and a [`TickTimer`] driven by a [`ManualClock`].

use crate::sink::{BarrierTicket, FaultWaker, FlushError, OutputId, OutputSink};
use crate::timer::{TickTimer, TimerWaker, WaitOutcome};
use logicontrol_common::{Clock, ManualClock, Micros, ignore_poison, lock};
use logicontrol_engine::ConditionSlotChange;
use logicontrol_protocol::LogitechCommand;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// One publication seen by a [`RecordingSink`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum SinkRecord {
    Force(i32),
    Condition(ConditionSlotChange),
    Barrier(LogitechCommand),
}

/// Records every publication in order. Barrier waits succeed immediately
/// unless the sink has been faulted with [`set_faulted`](Self::set_faulted).
#[derive(Debug)]
pub struct RecordingSink {
    id: OutputId,
    records: Mutex<Vec<SinkRecord>>,
    faulted: AtomicBool,
    waker: Mutex<Option<FaultWakerDebug>>,
    tickets: AtomicU64,
}

struct FaultWakerDebug(FaultWaker);

impl std::fmt::Debug for FaultWakerDebug {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FaultWaker")
    }
}

impl RecordingSink {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            id: OutputId::next(),
            records: Mutex::new(Vec::new()),
            faulted: AtomicBool::new(false),
            waker: Mutex::new(None),
            tickets: AtomicU64::new(0),
        })
    }

    /// Every publication, in order.
    pub fn records(&self) -> Vec<SinkRecord> {
        lock(&self.records).clone()
    }

    /// Removes and returns every publication.
    pub fn take(&self) -> Vec<SinkRecord> {
        std::mem::take(&mut *lock(&self.records))
    }

    /// The barrier commands only, in order.
    pub fn barriers(&self) -> Vec<LogitechCommand> {
        lock(&self.records)
            .iter()
            .filter_map(|record| match record {
                SinkRecord::Barrier(command) => Some(*command),
                _ => None,
            })
            .collect()
    }

    /// The published forces only, in order.
    pub fn forces(&self) -> Vec<i32> {
        lock(&self.records)
            .iter()
            .filter_map(|record| match record {
                SinkRecord::Force(force) => Some(*force),
                _ => None,
            })
            .collect()
    }

    /// Marks the sink faulted and runs its fault waker.
    pub fn set_faulted(&self) {
        self.faulted.store(true, Ordering::SeqCst);
        let waker = lock(&self.waker).as_ref().map(|w| Arc::clone(&w.0));
        if let Some(waker) = waker {
            waker();
        }
    }

    /// True while a fault waker is installed.
    pub fn has_fault_waker(&self) -> bool {
        lock(&self.waker).is_some()
    }
}

impl OutputSink for RecordingSink {
    fn id(&self) -> OutputId {
        self.id
    }

    fn publish_software_force(&self, force: i32) {
        lock(&self.records).push(SinkRecord::Force(force));
    }

    fn publish_condition_change(&self, change: &ConditionSlotChange) {
        lock(&self.records).push(SinkRecord::Condition(*change));
    }

    fn publish_barrier(&self, command: LogitechCommand) -> BarrierTicket {
        lock(&self.records).push(SinkRecord::Barrier(command));
        BarrierTicket(self.tickets.fetch_add(1, Ordering::SeqCst) + 1)
    }

    fn wait_for_barrier(
        &self,
        _ticket: BarrierTicket,
        _timeout: Duration,
    ) -> Result<(), FlushError> {
        if self.is_faulted() {
            Err(FlushError::Faulted)
        } else {
            Ok(())
        }
    }

    fn is_faulted(&self) -> bool {
        self.faulted.load(Ordering::SeqCst)
    }

    fn set_fault_waker(&self, waker: Option<FaultWaker>) {
        // Install, then check, under the waker lock (see `set_faulted`), so a
        // concurrent fault cannot be missed.
        let call_now = {
            let mut slot = lock(&self.waker);
            *slot = waker.clone().map(FaultWakerDebug);
            waker.filter(|_| self.is_faulted())
        };
        if let Some(waker) = call_now {
            waker();
        }
    }
}

/// Whether the runtime thread is blocked in [`ManualTimer::wait`], and for what.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Default)]
enum Blocked {
    /// Not blocked (running, or a wait just returned).
    #[default]
    No,
    /// Blocked until the deadline or a wake.
    Until(Micros),
    /// Blocked until a wake (idle, no deadline).
    UntilWoken,
}

impl Blocked {
    fn from_deadline(deadline: Option<Micros>) -> Self {
        deadline.map_or(Self::UntilWoken, Self::Until)
    }

    /// `Some(deadline)` while blocked, as [`ManualTimerControl::wait_until_blocked`] reports it.
    fn deadline(self) -> Option<Option<Micros>> {
        match self {
            Self::No => None,
            Self::Until(deadline) => Some(Some(deadline)),
            Self::UntilWoken => Some(None),
        }
    }
}

#[derive(Debug, Default)]
struct ManualState {
    woken: bool,
    blocked: Blocked,
    /// Completed waits (incremented on every return).
    waits: u64,
}

#[derive(Debug)]
struct ManualShared {
    clock: ManualClock,
    state: Mutex<ManualState>,
    changed: Condvar,
}

/// A [`TickTimer`] for tests: time only moves when the test moves the shared
/// [`ManualClock`] (directly or with [`ManualTimerControl::fire`]).
#[derive(Debug)]
pub struct ManualTimer {
    shared: Arc<ManualShared>,
}

/// The test's side of a [`ManualTimer`].
#[derive(Clone, Debug)]
pub struct ManualTimerControl {
    shared: Arc<ManualShared>,
}

impl ManualTimer {
    /// A timer over `clock`, and its control.
    pub fn new(clock: ManualClock) -> (ManualTimer, ManualTimerControl) {
        let shared = Arc::new(ManualShared {
            clock,
            state: Mutex::new(ManualState::default()),
            changed: Condvar::new(),
        });
        (
            ManualTimer {
                shared: Arc::clone(&shared),
            },
            ManualTimerControl { shared },
        )
    }
}

impl TickTimer for ManualTimer {
    fn wait(&mut self, deadline: Option<Micros>) -> WaitOutcome {
        let shared = &self.shared;
        let mut state = lock(&shared.state);
        loop {
            if state.woken {
                state.woken = false;
                state.blocked = Blocked::No;
                state.waits += 1;
                shared.changed.notify_all();
                return WaitOutcome::Woken;
            }
            if deadline.is_some_and(|deadline| shared.clock.now() >= deadline) {
                state.blocked = Blocked::No;
                state.waits += 1;
                shared.changed.notify_all();
                return WaitOutcome::Elapsed;
            }
            let blocked = Blocked::from_deadline(deadline);
            if state.blocked != blocked {
                state.blocked = blocked;
                shared.changed.notify_all();
            }
            state = ignore_poison(shared.changed.wait(state));
        }
    }

    fn waker(&self) -> TimerWaker {
        let shared = Arc::clone(&self.shared);
        Arc::new(move || {
            lock(&shared.state).woken = true;
            shared.changed.notify_all();
        })
    }
}

impl ManualTimerControl {
    /// The shared clock.
    pub fn clock(&self) -> &ManualClock {
        &self.shared.clock
    }

    /// Waits (real time, up to `timeout`) until the runtime thread is blocked
    /// in `wait` with no wake pending, and returns the deadline it waits for
    /// (`Some(None)` = idle, waiting only for a wake). `None` on timeout.
    pub fn wait_until_blocked(&self, timeout: Duration) -> Option<Option<Micros>> {
        let state = lock(&self.shared.state);
        let (state, _) = ignore_poison(self.shared.changed.wait_timeout_while(
            state,
            timeout,
            |state| state.blocked == Blocked::No || state.woken,
        ));
        if state.woken {
            None
        } else {
            state.blocked.deadline()
        }
    }

    /// Sets the clock and lets a blocked waiter re-check its deadline.
    pub fn set_clock(&self, now: Micros) {
        let _state = lock(&self.shared.state);
        self.shared.clock.set(now);
        self.shared.changed.notify_all();
    }

    /// Completed waits so far.
    pub fn waits(&self) -> u64 {
        lock(&self.shared.state).waits
    }

    /// Waits until the runtime thread is blocked with a deadline, sets the
    /// clock to `deadline + lateness`, and waits until the thread has processed
    /// that tick and blocked again. Returns the deadline that fired, or `None`
    /// when the thread was idle or did not block in time.
    pub fn fire(&self, lateness: Micros, timeout: Duration) -> Option<Micros> {
        let started = Instant::now();
        let deadline = self.wait_until_blocked(timeout)??;
        let waits = {
            let state = lock(&self.shared.state);
            self.shared.clock.set(deadline.saturating_add(lateness));
            self.shared.changed.notify_all();
            state.waits
        };
        let remaining = timeout.saturating_sub(started.elapsed());
        let state = lock(&self.shared.state);
        let (state, _) = ignore_poison(self.shared.changed.wait_timeout_while(
            state,
            remaining,
            |state| state.waits == waits || state.blocked == Blocked::No || state.woken,
        ));
        (state.waits > waits && state.blocked != Blocked::No).then_some(deadline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_timer_wakes_and_elapses() {
        let clock = ManualClock::new(Micros(0));
        let (mut timer, control) = ManualTimer::new(clock.clone());
        timer.waker()();
        assert_eq!(timer.wait(None), WaitOutcome::Woken);
        clock.set(Micros(10));
        assert_eq!(timer.wait(Some(Micros(5))), WaitOutcome::Elapsed);

        let thread = std::thread::spawn(move || {
            let first = timer.wait(Some(Micros(2_000)));
            let second = timer.wait(Some(Micros(4_000)));
            (first, second, timer)
        });
        assert_eq!(
            control.fire(Micros(3), Duration::from_secs(10)),
            Some(Micros(2_000))
        );
        assert_eq!(control.clock().now(), Micros(2_003));
        assert_eq!(
            control.wait_until_blocked(Duration::from_secs(10)),
            Some(Some(Micros(4_000)))
        );
        control.set_clock(Micros(4_000));
        let (first, second, timer) = thread.join().unwrap();
        assert_eq!(first, WaitOutcome::Elapsed);
        assert_eq!(second, WaitOutcome::Elapsed);
        drop(timer);
    }
}
