// SPDX-License-Identifier: GPL-3.0-or-later

//! How the runtime thread waits: a deadline on the runtime clock or a wake-up.

use logicontrol_common::Micros;
use std::sync::Arc;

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
