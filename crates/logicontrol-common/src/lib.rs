// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared primitives for the LogiControl workspace.
//!
//! This crate is a frozen contract: every other crate depends on it. Items may
//! be added, but existing signatures must not change without the workspace
//! owner agreeing, because parallel work packages build against them.
//!
//! Nothing here performs I/O or touches the operating system.

#![forbid(unsafe_code)]

use std::fmt;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// A point on (or a span of) the broker's monotonic timeline, in microseconds.
///
/// Pure code never reads a clock. It receives `now: Micros` from its caller so
/// that tests can drive time deterministically.
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug, Default)]
pub struct Micros(pub i64);

impl Micros {
    pub const ZERO: Micros = Micros(0);
    pub const MAX: Micros = Micros(i64::MAX);

    pub const fn from_millis(milliseconds: i64) -> Micros {
        Micros(milliseconds * 1_000)
    }

    pub const fn from_secs(seconds: i64) -> Micros {
        Micros(seconds * 1_000_000)
    }

    pub const fn as_micros(self) -> i64 {
        self.0
    }

    pub fn checked_add(self, span: Micros) -> Option<Micros> {
        self.0.checked_add(span.0).map(Micros)
    }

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

impl fmt::Display for Micros {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}us", self.0)
    }
}

/// A monotonic clock. Only I/O drivers hold one; pure cores take `now` as a parameter.
pub trait Clock: Send + Sync {
    fn now(&self) -> Micros;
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
        let mut cancelled = self.0.cancelled.lock().unwrap_or_else(|e| e.into_inner());
        *cancelled = true;
        self.0.changed.notify_all();
    }

    pub fn is_cancelled(&self) -> bool {
        *self.0.cancelled.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Blocks for up to `timeout`. Returns `true` if the token is cancelled
    /// (before or during the wait) and `false` if the timeout elapsed first.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let cancelled = self.0.cancelled.lock().unwrap_or_else(|e| e.into_inner());
        let (cancelled, _) = self
            .0
            .changed
            .wait_timeout_while(cancelled, timeout, |cancelled| !*cancelled)
            .unwrap_or_else(|e| e.into_inner());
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

impl Severity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Severity::Trace => "Trace",
            Severity::Info => "Info",
            Severity::Warning => "Warning",
            Severity::Error => "Error",
        }
    }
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
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl DiagnosticSink for MemoryDiagnostics {
    fn record(&self, severity: Severity, area: &'static str, message: String) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(RecordedDiagnostic {
                severity,
                area,
                message,
            });
    }
}

/// Identifies one pipe connection for the lifetime of the broker process. Never zero.
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
pub struct SessionId(pub u64);

/// Identifies one physical wheel for the lifetime of the broker process.
///
/// Zero means "automatic selection" in requests and "not connected" in listings.
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(transparent))]
pub struct DeviceId(pub u64);

impl DeviceId {
    pub const AUTOMATIC: DeviceId = DeviceId(0);

    pub const fn is_automatic(self) -> bool {
        self.0 == 0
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
