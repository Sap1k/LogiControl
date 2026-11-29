// SPDX-License-Identifier: GPL-3.0-or-later

use super::lock;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How often a blocked fake re-checks its abort condition (cancellation).
const ABORT_POLL: Duration = Duration::from_millis(2);

/// A one-shot barrier that holds a fake call until the test releases it.
///
/// The fake calls [`Gate::pass`] internally; the test waits for the call to
/// arrive with [`Gate::wait_entered`] and lets it continue with
/// [`Gate::release`]. Once released, a gate stays open.
///
/// ```
/// use logicontrol_hid::testing::Gate;
/// let gate = Gate::new();
/// assert!(!gate.wait_entered(std::time::Duration::ZERO));
/// gate.release();
/// assert!(gate.is_released());
/// ```
#[derive(Clone, Default, Debug)]
pub struct Gate(Arc<GateInner>);

#[derive(Default, Debug)]
struct GateInner {
    state: Mutex<GateState>,
    changed: Condvar,
}

#[derive(Default, Debug)]
struct GateState {
    entered: u32,
    released: bool,
}

impl Gate {
    /// A closed gate.
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the gate and wakes every blocked call. Idempotent.
    pub fn release(&self) {
        lock(&self.0.state).released = true;
        self.0.changed.notify_all();
    }

    /// `true` once [`release`](Self::release) was called.
    pub fn is_released(&self) -> bool {
        lock(&self.0.state).released
    }

    /// How many calls have reached the gate so far.
    pub fn entered_count(&self) -> u32 {
        lock(&self.0.state).entered
    }

    /// Waits up to `timeout` (real time) for a call to reach the gate.
    pub fn wait_entered(&self, timeout: Duration) -> bool {
        let state = lock(&self.0.state);
        let (state, _) = self
            .0
            .changed
            .wait_timeout_while(state, timeout, |state| state.entered == 0)
            .unwrap_or_else(|e| e.into_inner());
        state.entered > 0
    }

    /// Called by a fake: records arrival, then blocks until the gate is
    /// released (`true`) or `abort` returns `true` (`false`).
    pub(crate) fn pass(&self, abort: &dyn Fn() -> bool) -> bool {
        let mut state = lock(&self.0.state);
        state.entered += 1;
        self.0.changed.notify_all();
        loop {
            if state.released {
                return true;
            }
            if abort() {
                return false;
            }
            state = self
                .0
                .changed
                .wait_timeout(state, ABORT_POLL)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// Sleeps (real time) for up to `duration`, returning early with `false`
/// when `abort` returns `true`.
pub(crate) fn sleep_unless(duration: Duration, abort: &dyn Fn() -> bool) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if abort() {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep((deadline - now).min(ABORT_POLL));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_blocks_until_released() {
        let gate = Gate::new();
        let waiter = gate.clone();
        let thread = std::thread::spawn(move || waiter.pass(&|| false));
        assert!(gate.wait_entered(Duration::from_secs(10)));
        assert_eq!(gate.entered_count(), 1);
        assert!(!thread.is_finished());
        gate.release();
        assert!(thread.join().unwrap());
        // A released gate lets later calls straight through.
        assert!(gate.pass(&|| false));
        assert_eq!(gate.entered_count(), 2);
    }

    #[test]
    fn gate_pass_can_be_aborted() {
        let gate = Gate::new();
        assert!(!gate.pass(&|| true));
        assert!(!gate.is_released());
    }

    #[test]
    fn sleep_unless_aborts() {
        assert!(!sleep_unless(Duration::from_secs(60), &|| true));
        assert!(sleep_unless(Duration::ZERO, &|| false));
    }
}
