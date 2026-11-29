// SPDX-License-Identifier: GPL-3.0-or-later

//! The broker's monotonic clock (port of `QpcMonotonicClock`).

use logicontrol_common::{Clock, Micros};
use std::fmt;
use std::sync::atomic::{AtomicI64, Ordering};

/// Why a performance-counter reading could not be scaled to microseconds.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum ScaleError {
    /// The counter value was negative.
    NegativeTimestamp,
    /// The counter frequency was zero or negative.
    InvalidFrequency,
    /// The result does not fit in an `i64` of microseconds.
    Overflow,
}

impl fmt::Display for ScaleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NegativeTimestamp => f.write_str("the performance counter value is negative"),
            Self::InvalidFrequency => {
                f.write_str("the performance counter frequency is not positive")
            }
            Self::Overflow => f.write_str("the scaled counter value overflows i64 microseconds"),
        }
    }
}

impl std::error::Error for ScaleError {}

/// Scales a performance-counter `timestamp` (ticks) at `frequency` (ticks per
/// second) to microseconds without the intermediate overflow of
/// `timestamp * 1_000_000`.
///
/// Splits the value into whole seconds and a remainder exactly as the legacy
/// clock does: `seconds * 1_000_000 + remainder * 1_000_000 / frequency`, with
/// checked arithmetic (the legacy code used `checked`, which threw).
pub fn scale_timestamp_to_micros(timestamp: i64, frequency: i64) -> Result<i64, ScaleError> {
    if timestamp < 0 {
        return Err(ScaleError::NegativeTimestamp);
    }
    if frequency <= 0 {
        return Err(ScaleError::InvalidFrequency);
    }
    let seconds = timestamp / frequency;
    let remainder = timestamp % frequency;
    let whole = seconds.checked_mul(1_000_000).ok_or(ScaleError::Overflow)?;
    let fraction = remainder
        .checked_mul(1_000_000)
        .ok_or(ScaleError::Overflow)?
        / frequency;
    whole.checked_add(fraction).ok_or(ScaleError::Overflow)
}

/// The performance counter could not be used.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct ClockUnavailable(pub String);

impl fmt::Display for ClockUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the high-resolution performance counter is unavailable: {}",
            self.0
        )
    }
}

impl std::error::Error for ClockUnavailable {}

/// [`Clock`] over `QueryPerformanceCounter`, in microseconds since boot.
///
/// Never goes backwards: a failed or out-of-range reading (which Windows
/// documents as impossible since XP) repeats the previous value.
#[derive(Debug)]
pub struct QpcClock {
    frequency: i64,
    last: AtomicI64,
}

impl QpcClock {
    /// Reads the counter frequency once. Fails when it is not positive.
    pub fn new() -> Result<Self, ClockUnavailable> {
        let frequency = crate::platform::qpc_frequency()
            .ok_or_else(|| ClockUnavailable("QueryPerformanceFrequency failed".to_owned()))?;
        if frequency <= 0 {
            return Err(ClockUnavailable(format!(
                "QueryPerformanceFrequency returned {frequency}"
            )));
        }
        Ok(Self {
            frequency,
            last: AtomicI64::new(0),
        })
    }

    /// Counter ticks per second.
    pub fn frequency(&self) -> i64 {
        self.frequency
    }
}

impl Clock for QpcClock {
    fn now(&self) -> Micros {
        let reading = crate::platform::qpc_counter()
            .and_then(|ticks| scale_timestamp_to_micros(ticks, self.frequency).ok());
        match reading {
            Some(value) => {
                let previous = self.last.fetch_max(value, Ordering::Relaxed);
                Micros(previous.max(value))
            }
            None => Micros(self.last.load(Ordering::Relaxed)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ported from QpcMonotonicClockTests.ScalingRemainsCorrectAcrossFormerMultiplicationOverflowBoundary.
    #[test]
    fn scaling_remains_correct_across_former_multiplication_overflow_boundary() {
        const FREQUENCY: i64 = 10_000_000;
        let boundary = i64::MAX / 1_000_000;
        let timestamps = [boundary - 1, boundary, boundary + 1, boundary + FREQUENCY];
        let mut previous = -1;
        for timestamp in timestamps {
            let actual = scale_timestamp_to_micros(timestamp, FREQUENCY).unwrap();
            let expected = (i128::from(timestamp) * 1_000_000 / i128::from(FREQUENCY)) as i64;
            assert_eq!(actual, expected);
            assert!(actual >= previous);
            previous = actual;
        }
    }

    // Ported from QpcMonotonicClockTests.ScalingRejectsInvalidCounterInputs.
    #[test]
    fn scaling_rejects_invalid_counter_inputs() {
        assert_eq!(
            scale_timestamp_to_micros(-1, 10_000_000),
            Err(ScaleError::NegativeTimestamp)
        );
        assert_eq!(
            scale_timestamp_to_micros(1, 0),
            Err(ScaleError::InvalidFrequency)
        );
        assert_eq!(
            scale_timestamp_to_micros(i64::MAX, 1),
            Err(ScaleError::Overflow)
        );
    }

    #[test]
    fn qpc_clock_is_monotonic() {
        let clock = QpcClock::new().unwrap();
        assert!(clock.frequency() > 0);
        let mut previous = clock.now();
        for _ in 0..1_000 {
            let now = clock.now();
            assert!(now >= previous);
            previous = now;
        }
    }
}
