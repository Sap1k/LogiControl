// SPDX-License-Identifier: GPL-3.0-or-later

//! The steering-position path from the input reader thread into the mixer on
//! the runtime thread (the range lock, or "soft stop").
//!
//! A [`SteeringInput`] is a lock-free latest-value mailbox: one atomic word
//! holds the newest unread sample, a pending clear, or nothing. The runtime
//! takes it at the start of every [`RuntimeCore::step`](crate::RuntimeCore::step)
//! and feeds it to [`Mixer::observe_steering_position`]. Only the newest
//! position matters, so there is no queue and samples published between two
//! steps overwrite each other.
//!
//! # Waking an idle runtime
//!
//! While no effect is active the runtime thread sleeps without ticking. A wheel
//! turned into an end stop must still engage the lock, so
//! [`SteeringInput::publish`] wakes the runtime when, and only when:
//!
//! 1. the sample lies in an engage zone (`raw <= RANGE_LOCK_ENGAGE_LOW` or
//!    `raw >= RANGE_LOCK_ENGAGE_HIGH`, the engine's own constants), and
//! 2. no steering wake-up was issued during the last [`STEERING_WAKE_INTERVAL`]
//!    (the coordinator's [`Coordinator::RANGE_LOCK_STALE_AFTER`]), measured on
//!    the runtime clock.
//!
//! Samples in the middle of the range never wake the runtime, and a wheel held
//! at an end stop costs at most one wake-up per interval (10 per second) even
//! when the lock is disabled or cannot produce force. Entering a zone after
//! being outside it for longer than the interval wakes the runtime at once.
//!
//! This is sufficient because the only transition the lock can make while the
//! runtime is idle is "released to engaged", and that needs a sample in an
//! engage zone. Once the coordinator reports activity (an engaged lock with a
//! non-zero boundary force counts, see `Coordinator::has_active_effects`) the
//! runtime ticks at 500 Hz and simply picks up the newest sample every tick;
//! when the lock releases (a sample back in the release zone, staleness, Emergency
//! Stop, ...) the tick that observed it renders and publishes the zero force
//! and the runtime goes idle again. The interval also bounds how long a wheel
//! that stays inside a zone waits before the lock engages again after the
//! coordinator released it for its own reasons (staleness, Emergency Stop
//! reset, StopAll): at most one interval plus one input report.

use logicontrol_common::{Clock, Micros};
use logicontrol_engine::{
    Coordinator, MAXIMUM_RAW_STEERING_POSITION, Mixer, RANGE_LOCK_ENGAGE_HIGH,
    RANGE_LOCK_ENGAGE_LOW, RANGE_LOCK_RELEASE_HIGH, RANGE_LOCK_RELEASE_LOW,
};
use std::fmt;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

use crate::timer::TimerWaker;

/// Minimum spacing between two wake-ups issued by [`SteeringInput::publish`]
/// (runtime clock). Equal to the coordinator's range-lock staleness time.
pub const STEERING_WAKE_INTERVAL: Micros = Coordinator::RANGE_LOCK_STALE_AFTER;

/// The position fed to the mixer when the steering position is cleared: the
/// middle of the release band, which releases an engaged lock at either end
/// and can never engage it.
pub(crate) const NEUTRAL_POSITION: i32 = (RANGE_LOCK_RELEASE_LOW + RANGE_LOCK_RELEASE_HIGH) / 2;

const _: () = assert!(RANGE_LOCK_RELEASE_LOW <= NEUTRAL_POSITION);
const _: () = assert!(NEUTRAL_POSITION <= RANGE_LOCK_RELEASE_HIGH);
const _: () = assert!(NEUTRAL_POSITION > RANGE_LOCK_ENGAGE_LOW);
const _: () = assert!(NEUTRAL_POSITION < RANGE_LOCK_ENGAGE_HIGH);

/// Mailbox word: nothing unread.
const EMPTY: u32 = 0;
/// Mailbox word flag: a sample is unread; the low bits hold the position.
const SAMPLE: u32 = 1 << 30;
/// Mailbox word: a clear is unread.
const CLEAR: u32 = 1 << 31;
/// Mask of the position bits of a sample word.
const POSITION_MASK: u32 = SAMPLE - 1;

const _: () = assert!(MAXIMUM_RAW_STEERING_POSITION as u32 <= POSITION_MASK);

/// No steering wake-up has been issued yet.
const NEVER: i64 = i64::MIN;

/// What the runtime found in the mailbox.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(crate) enum Pending {
    /// The newest raw position, `0..=MAXIMUM_RAW_STEERING_POSITION`.
    Sample(i32),
    /// The position became unknown.
    Clear,
}

impl Pending {
    fn decode(word: u32) -> Option<Self> {
        if word & CLEAR != 0 {
            Some(Self::Clear)
        } else if word & SAMPLE != 0 {
            // At most 30 bits, so the conversion cannot fail.
            i32::try_from(word & POSITION_MASK).ok().map(Self::Sample)
        } else {
            None
        }
    }
}

/// True when `raw` is a position at which a released lock engages.
fn in_engage_zone(raw: i32) -> bool {
    raw <= RANGE_LOCK_ENGAGE_LOW || raw >= RANGE_LOCK_ENGAGE_HIGH
}

pub(crate) struct SteeringMailbox {
    word: AtomicU32,
    /// Runtime-clock time of the last steering wake-up ([`NEVER`] before the first).
    last_wake: AtomicI64,
    clock: Arc<dyn Clock>,
    /// Installed once by the runtime driver (or a test); absent for a bare core.
    waker: OnceLock<TimerWaker>,
}

impl SteeringMailbox {
    pub(crate) fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            word: AtomicU32::new(EMPTY),
            last_wake: AtomicI64::new(NEVER),
            clock,
            waker: OnceLock::new(),
        }
    }

    /// Installs the wake-up callback. Returns false if one was already installed.
    pub(crate) fn set_waker(&self, waker: TimerWaker) -> bool {
        self.waker.set(waker).is_ok()
    }

    /// Takes the unread sample or clear, if any.
    pub(crate) fn take(&self) -> Option<Pending> {
        Pending::decode(self.word.swap(EMPTY, Ordering::AcqRel))
    }

    fn wake(&self) {
        if let Some(waker) = self.waker.get() {
            waker();
        }
    }

    /// Claims the right to wake for a sample in an engage zone (rule 2 of the
    /// module documentation). Concurrent publishers race on one CAS; at most
    /// one of them wins per interval.
    fn claim_wake(&self) -> bool {
        let now = self.clock.now().as_micros();
        let last = self.last_wake.load(Ordering::Relaxed);
        if last != NEVER && now.saturating_sub(last) < STEERING_WAKE_INTERVAL.as_micros() {
            return false;
        }
        self.last_wake
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }
}

/// A cloneable, `Send + Sync` handle through which the wheel's input reader
/// reports the steering position to the runtime. Obtained from
/// [`RuntimeHandle::steering_input`](crate::RuntimeHandle::steering_input) (or
/// [`RuntimeCore::steering_input`](crate::RuntimeCore::steering_input)).
///
/// Every clone feeds the same mailbox; only the newest value is kept.
/// Publishing after the runtime has stopped is harmless: nothing reads it.
#[derive(Clone)]
pub struct SteeringInput {
    mailbox: Arc<SteeringMailbox>,
}

impl fmt::Debug for SteeringInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SteeringInput")
            .field(
                "pending",
                &Pending::decode(self.mailbox.word.load(Ordering::Relaxed)),
            )
            .finish_non_exhaustive()
    }
}

impl SteeringInput {
    pub(crate) fn new(mailbox: Arc<SteeringMailbox>) -> Self {
        Self { mailbox }
    }

    /// Reports the wheel's steering position on the 0..=16383 scale. Cheap, non-blocking, callable at any rate from any thread.
    ///
    /// The value replaces any sample (or clear) the runtime has not read yet;
    /// the runtime feeds the newest one to the mixer at its next step. A value
    /// outside `0..=MAXIMUM_RAW_STEERING_POSITION` is discarded (the mixer
    /// would ignore it). Never allocates; it may signal the runtime's wake
    /// event, which does not block (see the module documentation for when).
    pub fn publish(&self, raw_position: i32) {
        let Ok(position) = u32::try_from(raw_position) else {
            return;
        };
        if raw_position > MAXIMUM_RAW_STEERING_POSITION {
            return;
        }
        let mailbox = &*self.mailbox;
        mailbox.word.store(SAMPLE | position, Ordering::Release);
        if in_engage_zone(raw_position) && mailbox.claim_wake() {
            mailbox.wake();
        }
    }

    /// Declares the position unknown (reader stopped, device detached). The runtime tells the mixer to forget it.
    ///
    /// [`Mixer`] has no "forget" method, so the runtime delivers the forgetting
    /// as an observation of a neutral position (the middle of the release band)
    /// at its next step. Under the coordinator's hysteresis that releases an
    /// engaged lock at either end and can never engage one, so no boundary
    /// force is rendered from that step on. The runtime is always woken.
    ///
    /// Guarantee, for a running runtime: the step that follows this call
    /// (started by the wake-up, normally within microseconds) releases the
    /// lock, and the zero force is published by the next tick at most one
    /// tick period (2 ms) later; if the runtime was idle the lock produced no
    /// force to begin with. Later samples are not delivered until
    /// [`publish`](Self::publish) is called again. A `publish` before that
    /// step supersedes the clear (the newest information wins). As a backstop
    /// the coordinator itself releases a lock that sees no observation for
    /// [`Coordinator::RANGE_LOCK_STALE_AFTER`].
    pub fn clear(&self) {
        self.mailbox.word.store(CLEAR, Ordering::Release);
        self.mailbox.wake();
    }
}

/// Feeds what [`SteeringMailbox::take`] found to `mixer`. Returns true when a
/// real sample (not a clear) was delivered.
pub(crate) fn deliver<M: Mixer>(mixer: &mut M, now: Micros, pending: Pending) -> bool {
    match pending {
        Pending::Sample(raw) => {
            mixer.observe_steering_position(now, raw);
            true
        }
        Pending::Clear => {
            mixer.observe_steering_position(now, NEUTRAL_POSITION);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logicontrol_common::ManualClock;
    use logicontrol_engine::RangeLockState;
    use std::sync::atomic::AtomicU64;

    fn mailbox() -> (Arc<SteeringMailbox>, ManualClock, Arc<AtomicU64>) {
        let clock = ManualClock::new(Micros(1_000_000));
        let mailbox = Arc::new(SteeringMailbox::new(Arc::new(clock.clone())));
        let wakes = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&wakes);
        assert!(mailbox.set_waker(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })));
        (mailbox, clock, wakes)
    }

    #[test]
    fn latest_value_wins_and_take_empties() {
        let (mailbox, _, _) = mailbox();
        let input = SteeringInput::new(Arc::clone(&mailbox));
        assert_eq!(mailbox.take(), None);
        input.publish(5_000);
        input.publish(6_000);
        assert_eq!(mailbox.take(), Some(Pending::Sample(6_000)));
        assert_eq!(mailbox.take(), None);
        input.publish(0);
        assert_eq!(mailbox.take(), Some(Pending::Sample(0)));
        input.publish(MAXIMUM_RAW_STEERING_POSITION);
        assert_eq!(
            mailbox.take(),
            Some(Pending::Sample(MAXIMUM_RAW_STEERING_POSITION))
        );
    }

    #[test]
    fn out_of_range_samples_are_discarded() {
        let (mailbox, _, wakes) = mailbox();
        let input = SteeringInput::new(Arc::clone(&mailbox));
        input.publish(-1);
        input.publish(MAXIMUM_RAW_STEERING_POSITION + 1);
        input.publish(i32::MIN);
        input.publish(i32::MAX);
        assert_eq!(mailbox.take(), None);
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn clear_and_publish_supersede_each_other() {
        let (mailbox, _, wakes) = mailbox();
        let input = SteeringInput::new(Arc::clone(&mailbox));
        input.publish(5_000);
        input.clear();
        assert_eq!(mailbox.take(), Some(Pending::Clear));
        input.clear();
        input.publish(7_000);
        assert_eq!(mailbox.take(), Some(Pending::Sample(7_000)));
        assert_eq!(wakes.load(Ordering::SeqCst), 2, "every clear wakes");
    }

    #[test]
    fn wakes_only_in_engage_zones_and_at_most_once_per_interval() {
        let (mailbox, clock, wakes) = mailbox();
        let input = SteeringInput::new(Arc::clone(&mailbox));
        for raw in [
            RANGE_LOCK_ENGAGE_LOW + 1,
            NEUTRAL_POSITION,
            RANGE_LOCK_ENGAGE_HIGH - 1,
        ] {
            input.publish(raw);
        }
        assert_eq!(wakes.load(Ordering::SeqCst), 0);

        input.publish(RANGE_LOCK_ENGAGE_HIGH);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        for _ in 0..1_000 {
            input.publish(RANGE_LOCK_ENGAGE_HIGH + 10);
            input.publish(RANGE_LOCK_ENGAGE_LOW);
        }
        assert_eq!(wakes.load(Ordering::SeqCst), 1);

        clock.advance(Micros(STEERING_WAKE_INTERVAL.0 - 1));
        input.publish(RANGE_LOCK_ENGAGE_LOW);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        clock.advance(Micros(1));
        input.publish(RANGE_LOCK_ENGAGE_LOW);
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn neutral_position_releases_both_ends() {
        let mut coordinator = Coordinator::default();
        coordinator
            .set_runtime_settings(
                Micros(0),
                logicontrol_protocol::RuntimeSettings {
                    range_degrees: 540,
                    ..logicontrol_protocol::RuntimeSettings::DEFAULT
                },
            )
            .unwrap();
        coordinator.set_range_lock_enabled(Micros(0), true);
        for (raw, state) in [
            (0, RangeLockState::LowEndEngaged),
            (
                MAXIMUM_RAW_STEERING_POSITION,
                RangeLockState::HighEndEngaged,
            ),
        ] {
            deliver(&mut coordinator, Micros(0), Pending::Sample(raw));
            assert_eq!(coordinator.range_lock_state(), state);
            assert!(!deliver(&mut coordinator, Micros(0), Pending::Clear));
            assert_eq!(coordinator.range_lock_state(), RangeLockState::Released);
        }
    }
}
