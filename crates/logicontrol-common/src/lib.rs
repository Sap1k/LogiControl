// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared primitives for the LogiControl workspace: the microsecond timeline
//! ([`Micros`]) and its clocks, cancellation ([`CancelToken`]) and background
//! threads ([`Worker`]), poison-tolerant locking, diagnostics sinks, and the
//! identifiers that cross crate boundaries.
//!
//! Every other crate depends on this one. It opens no files, devices or
//! handles; the only operating-system services it uses are std's threads,
//! synchronization primitives and monotonic clock.

#![forbid(unsafe_code)]

mod worker;

use std::any::Any;
use std::fmt;
use std::num::NonZeroU64;
use std::ops::{Add, AddAssign, Sub, SubAssign};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, LockResult, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

pub use worker::{StopOutcome, Worker, WorkerBody};

/// Locks `mutex`, recovering the guard if a panicking thread poisoned it.
///
/// Every lock in the workspace protects state that stays consistent across a
/// panic (or is reset by its owner), so poisoning carries no information.
pub fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    ignore_poison(mutex.lock())
}

/// Unwraps any std lock result (`Mutex::lock`, `RwLock::read`/`write`,
/// `Condvar::wait`/`wait_timeout`/`wait_while`, ...), recovering the value
/// if the lock was poisoned. See [`lock`].
pub fn ignore_poison<T>(result: LockResult<T>) -> T {
    result.unwrap_or_else(PoisonError::into_inner)
}

/// The message of a panic payload as caught by `catch_unwind` or returned by
/// `JoinHandle::join`: the `&str` or `String` passed to `panic!`, otherwise
/// `"non-string panic payload"`.
pub fn panic_text(payload: &(dyn Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

/// A point on (or a span of) the broker's monotonic timeline, in microseconds.
///
/// Pure code never reads a clock. It receives `now: Micros` from its caller so
/// that tests can drive time deterministically.
///
/// `+` and `-` (and `+=`, `-=`) saturate at the `i64` bounds; use
/// [`Micros::checked_add`] where overflow must be detected.
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug, Default)]
pub struct Micros(pub i64);

impl Micros {
    /// Zero microseconds: the start of a clock's timeline, or an empty span.
    pub const ZERO: Micros = Micros(0);
    /// The largest representable time; "never" as a deadline.
    pub const MAX: Micros = Micros(i64::MAX);

    /// `milliseconds` × 1000. Overflows (panics in const evaluation) beyond
    /// about ±292 000 years.
    pub const fn from_millis(milliseconds: i64) -> Micros {
        Micros(milliseconds * 1_000)
    }

    /// `seconds` × 1 000 000. Overflows (panics in const evaluation) beyond
    /// about ±292 000 years.
    pub const fn from_secs(seconds: i64) -> Micros {
        Micros(seconds * 1_000_000)
    }

    /// The raw microsecond count.
    pub const fn as_micros(self) -> i64 {
        self.0
    }

    /// `self + span`; `None` on `i64` overflow.
    pub fn checked_add(self, span: Micros) -> Option<Micros> {
        self.0.checked_add(span.0).map(Micros)
    }

    /// `self + span`, saturating at the `i64` bounds.
    pub fn saturating_add(self, span: Micros) -> Micros {
        Micros(self.0.saturating_add(span.0))
    }

    /// `self - earlier`, saturating at the `i64` bounds.
    pub fn saturating_since(self, earlier: Micros) -> Micros {
        Micros(self.0.saturating_sub(earlier.0))
    }

    /// Converts a non-negative span to a [`Duration`]; negative spans become zero.
    pub fn to_duration(self) -> Duration {
        Duration::from_micros(self.0.max(0) as u64)
    }

    /// Converts a [`Duration`] to a span, saturating at `i64::MAX` microseconds.
    pub fn from_duration(duration: Duration) -> Micros {
        Micros(i64::try_from(duration.as_micros()).unwrap_or(i64::MAX))
    }
}

/// Saturating at the `i64` bounds, like [`Micros::saturating_add`].
impl Add for Micros {
    type Output = Micros;

    fn add(self, span: Micros) -> Micros {
        self.saturating_add(span)
    }
}

/// Saturating at the `i64` bounds, like [`Micros::saturating_since`].
impl Sub for Micros {
    type Output = Micros;

    fn sub(self, earlier: Micros) -> Micros {
        self.saturating_since(earlier)
    }
}

/// Saturating at the `i64` bounds, like [`Micros::saturating_add`].
impl AddAssign for Micros {
    fn add_assign(&mut self, span: Micros) {
        *self = *self + span;
    }
}

/// Saturating at the `i64` bounds, like [`Micros::saturating_since`].
impl SubAssign for Micros {
    fn sub_assign(&mut self, span: Micros) {
        *self = *self - span;
    }
}

impl fmt::Display for Micros {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}us", self.0)
    }
}

/// A monotonic clock. Only I/O drivers hold one; pure cores take `now` as a parameter.
pub trait Clock: Send + Sync {
    /// The current time on this clock's timeline. Never decreases.
    fn now(&self) -> Micros;
}

/// The production clock: microseconds since the clock was created, read from
/// std's monotonic [`Instant`]. Starts at [`Micros::ZERO`].
#[derive(Copy, Clone, Debug)]
pub struct MonotonicClock {
    origin: Instant,
}

impl MonotonicClock {
    /// A clock whose zero is now.
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for MonotonicClock {
    fn now(&self) -> Micros {
        Micros::from_duration(self.origin.elapsed())
    }
}

/// A clock that only moves when told to. Intended for tests in any crate.
#[derive(Clone, Debug, Default)]
pub struct ManualClock(Arc<AtomicI64>);

impl ManualClock {
    pub fn new(start: Micros) -> Self {
        Self(Arc::new(AtomicI64::new(start.0)))
    }

    pub fn set(&self, now: Micros) {
        self.0.store(now.0, Ordering::SeqCst);
    }

    /// Advances the clock and returns the new time.
    pub fn advance(&self, span: Micros) -> Micros {
        Micros(self.0.fetch_add(span.0, Ordering::SeqCst) + span.0)
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Micros {
        Micros(self.0.load(Ordering::SeqCst))
    }
}

/// A cloneable, level-triggered cancellation flag that blocked threads can wait on.
#[derive(Clone, Default)]
pub struct CancelToken(Arc<CancelInner>);

#[derive(Default)]
struct CancelInner {
    cancelled: Mutex<bool>,
    changed: Condvar,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancels the token. Idempotent. Wakes every waiter.
    pub fn cancel(&self) {
        let mut cancelled = lock(&self.0.cancelled);
        *cancelled = true;
        self.0.changed.notify_all();
    }

    /// Whether [`Self::cancel`] has been called on this token or a clone.
    pub fn is_cancelled(&self) -> bool {
        *lock(&self.0.cancelled)
    }

    /// Blocks for up to `timeout`. Returns `true` if the token is cancelled
    /// (before or during the wait) and `false` if the timeout elapsed first.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let cancelled = lock(&self.0.cancelled);
        let (cancelled, _) = ignore_poison(self.0.changed.wait_timeout_while(
            cancelled,
            timeout,
            |cancelled| !*cancelled,
        ));
        *cancelled
    }
}

impl fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

/// Severity of a diagnostic event.
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "camelCase"))]
pub enum Severity {
    Trace,
    Info,
    Warning,
    Error,
}

/// Receives diagnostic events. Implementations must be cheap and must never block
/// on the 500 Hz runtime thread for I/O.
pub trait DiagnosticSink: Send + Sync {
    fn record(&self, severity: Severity, area: &'static str, message: String);
}

/// Discards every event.
#[derive(Copy, Clone, Debug, Default)]
pub struct NullDiagnostics;

impl DiagnosticSink for NullDiagnostics {
    fn record(&self, _severity: Severity, _area: &'static str, _message: String) {}
}

/// One event captured by [`MemoryDiagnostics`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedDiagnostic {
    pub severity: Severity,
    pub area: &'static str,
    pub message: String,
}

/// Keeps every event in memory. Intended for tests in any crate.
#[derive(Clone, Debug, Default)]
pub struct MemoryDiagnostics(Arc<Mutex<Vec<RecordedDiagnostic>>>);

impl MemoryDiagnostics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn entries(&self) -> Vec<RecordedDiagnostic> {
        lock(&self.0).clone()
    }
}

impl DiagnosticSink for MemoryDiagnostics {
    fn record(&self, severity: Severity, area: &'static str, message: String) {
        lock(&self.0).push(RecordedDiagnostic {
            severity,
            area,
            message,
        });
    }
}

/// Identifies one pipe connection for the lifetime of the broker process.
///
/// Never zero: raw numbers enter through [`SessionId::new`], which refuses 0.
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
pub struct SessionId(NonZeroU64);

impl SessionId {
    /// The session with this number; `None` for 0.
    pub const fn new(id: u64) -> Option<SessionId> {
        match NonZeroU64::new(id) {
            Some(id) => Some(SessionId(id)),
            None => None,
        }
    }

    /// The session number; never 0.
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl From<NonZeroU64> for SessionId {
    fn from(id: NonZeroU64) -> Self {
        SessionId(id)
    }
}

impl From<SessionId> for NonZeroU64 {
    fn from(id: SessionId) -> Self {
        id.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Identifies one physical wheel for the lifetime of the broker process.
///
/// Never zero. Where no wheel is meant ("automatic selection", "not
/// connected"), the type is `Option<DeviceId>`. In JSON it is the number;
/// `0` does not deserialize.
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct DeviceId(NonZeroU64);

impl DeviceId {
    /// The wheel with this number; `None` for 0.
    pub const fn new(id: u64) -> Option<DeviceId> {
        match NonZeroU64::new(id) {
            Some(id) => Some(DeviceId(id)),
            None => None,
        }
    }

    /// The wheel number; never 0.
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl From<NonZeroU64> for DeviceId {
    fn from(id: NonZeroU64) -> Self {
        DeviceId(id)
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Persistent identifier of a saved wheel configuration (survives restarts and re-plugs).
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct ConfigurationId(pub uuid::Uuid);

impl fmt::Display for ConfigurationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn micros_arithmetic_saturates_and_checks() {
        assert_eq!(Micros::from_millis(350), Micros(350_000));
        assert_eq!(Micros(5).saturating_since(Micros(7)), Micros(-2));
        assert_eq!(Micros::MAX.checked_add(Micros(1)), None);
        assert_eq!(Micros::MAX.saturating_add(Micros(1)), Micros::MAX);
        assert_eq!(Micros(-5).to_duration(), Duration::ZERO);
        assert_eq!(
            Micros::from_duration(Duration::from_millis(2)),
            Micros(2_000)
        );
    }

    #[test]
    fn micros_operators_saturate() {
        assert_eq!(Micros(5) + Micros(7), Micros(12));
        assert_eq!(Micros(5) - Micros(7), Micros(-2));
        assert_eq!(Micros::MAX + Micros(1), Micros::MAX);
        assert_eq!(Micros(i64::MIN) - Micros(1), Micros(i64::MIN));
        let mut t = Micros(10);
        t += Micros(5);
        assert_eq!(t, Micros(15));
        t -= Micros(20);
        assert_eq!(t, Micros(-5));
        t = Micros::MAX;
        t += Micros::MAX;
        assert_eq!(t, Micros::MAX);
    }

    #[test]
    fn lock_recovers_a_poisoned_mutex() {
        let mutex = Arc::new(Mutex::new(1));
        let poisoner = Arc::clone(&mutex);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.lock();
            panic!("poison");
        })
        .join();
        assert!(mutex.is_poisoned());
        *lock(&mutex) += 1;
        assert_eq!(*lock(&mutex), 2);
        let condvar = Condvar::new();
        let (guard, timeout) = ignore_poison(condvar.wait_timeout(lock(&mutex), Duration::ZERO));
        assert_eq!(*guard, 2);
        assert!(timeout.timed_out());
    }

    #[test]
    fn panic_text_reads_str_and_string_payloads() {
        let text = |f: fn()| panic_text(&*std::panic::catch_unwind(f).unwrap_err());
        assert_eq!(text(|| panic!("static")), "static");
        assert_eq!(text(|| panic!("formatted {}", 1)), "formatted 1");
        assert_eq!(
            text(|| std::panic::panic_any(5_u8)),
            "non-string panic payload"
        );
    }

    #[test]
    fn monotonic_clock_starts_near_zero_and_never_goes_back() {
        let clock = MonotonicClock::new();
        let first = clock.now();
        let second = clock.now();
        assert!(first >= Micros::ZERO);
        assert!(second >= first);
    }

    #[test]
    fn session_id_refuses_zero() {
        assert_eq!(SessionId::new(0), None);
        let id = SessionId::new(42).unwrap();
        assert_eq!(id.get(), 42);
        assert_eq!(NonZeroU64::from(id).get(), 42);
        assert_eq!(SessionId::from(NonZeroU64::MIN), SessionId::new(1).unwrap());
        assert_eq!(id.to_string(), "42");
    }

    #[test]
    fn device_id_refuses_zero() {
        assert_eq!(DeviceId::new(0), None);
        let id = DeviceId::new(7).unwrap();
        assert_eq!(id.get(), 7);
        assert_eq!(DeviceId::from(NonZeroU64::MIN), DeviceId::new(1).unwrap());
        assert_eq!(id.to_string(), "7");
    }

    #[test]
    fn manual_clock_is_shared_between_clones() {
        let clock = ManualClock::new(Micros(10));
        let other = clock.clone();
        assert_eq!(clock.advance(Micros(5)), Micros(15));
        assert_eq!(other.now(), Micros(15));
        other.set(Micros(1));
        assert_eq!(clock.now(), Micros(1));
    }

    #[test]
    fn cancel_token_wakes_waiters() {
        let token = CancelToken::new();
        assert!(!token.wait_timeout(Duration::from_millis(1)));
        let waiter = token.clone();
        let thread = std::thread::spawn(move || waiter.wait_timeout(Duration::from_secs(30)));
        token.cancel();
        assert!(thread.join().unwrap());
        assert!(token.is_cancelled());
        assert!(token.wait_timeout(Duration::ZERO));
    }

    #[test]
    fn memory_diagnostics_records_in_order() {
        let sink = MemoryDiagnostics::new();
        sink.record(Severity::Info, "test", "one".to_owned());
        sink.record(Severity::Error, "test", "two".to_owned());
        let entries = sink.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].severity, Severity::Error);
        assert!(Severity::Warning < Severity::Error);
    }
}
