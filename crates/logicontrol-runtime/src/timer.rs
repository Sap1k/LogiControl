// SPDX-License-Identifier: GPL-3.0-or-later

//! How the runtime thread waits: a deadline on the runtime clock or a wake-up.

use logicontrol_common::{Clock, ManualClock, Micros, ignore_poison, lock};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Why [`TickTimer::wait`] returned.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum WaitOutcome {
    /// The deadline was reached (the clock reads at least the deadline).
    Elapsed,
    /// The waker fired (commands, an output fault or shutdown are pending).
    Woken,
}

/// Interrupts a blocked [`TickTimer::wait`]. Level-triggered: a wake that
/// arrives while the thread is not waiting makes the next wait return at once.
pub type TimerWaker = Arc<dyn Fn() + Send + Sync>;

/// The runtime thread's blocking primitive.
pub trait TickTimer: Send {
    /// Blocks until the runtime clock reaches `deadline` ([`WaitOutcome::Elapsed`])
    /// or the waker fires ([`WaitOutcome::Woken`]). With `None`, waits only for the waker.
    fn wait(&mut self, deadline: Option<Micros>) -> WaitOutcome;

    /// A handle that wakes the waiting thread from any thread.
    fn waker(&self) -> TimerWaker;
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
