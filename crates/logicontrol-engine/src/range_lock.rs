// SPDX-License-Identifier: GPL-3.0-or-later

//! The range lock (soft stop): an end stop at either end of the steering
//! range, driven by the raw steering position with hysteresis. Shared by the
//! standalone engine and the coordinator.

/// Lowest raw steering position (on the `0..=16_383` axis) that engages the left range lock.
pub const RANGE_LOCK_ENGAGE_LOW: i32 = 256;
/// Raw position at or above which an engaged left range lock releases.
pub const RANGE_LOCK_RELEASE_LOW: i32 = 1_024;
/// Raw position at or above which the right range lock engages.
pub const RANGE_LOCK_ENGAGE_HIGH: i32 = 16_127;
/// Raw position at or below which an engaged right range lock releases.
pub const RANGE_LOCK_RELEASE_HIGH: i32 = 15_359;
/// Largest raw steering position.
pub const MAXIMUM_RAW_STEERING_POSITION: i32 = 16_383;

/// Engagement of the range lock (soft stop), which follows the raw steering
/// position with hysteresis (see the `RANGE_LOCK_*` constants).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
pub enum RangeLockState {
    /// No end stop is engaged; no boundary force.
    #[default]
    Released,
    /// The low raw end (wheel turned fully left) is engaged:
    /// `+boundary_force` pushes the wheel back to the right.
    LowEndEngaged,
    /// The high raw end (wheel turned fully right) is engaged:
    /// `-boundary_force` pushes the wheel back to the left.
    HighEndEngaged,
}

impl RangeLockState {
    /// The state after observing `raw_position` (`0..=16_383`) with the
    /// wheel's `range_degrees`. Shared by the engine and the coordinator.
    /// A range of 900 degrees or more never engages.
    pub(crate) fn next(self, range_degrees: i32, raw_position: i32) -> Self {
        if range_degrees >= 900 {
            return Self::Released;
        }

        match self {
            Self::Released if raw_position <= RANGE_LOCK_ENGAGE_LOW => Self::LowEndEngaged,
            Self::Released if raw_position >= RANGE_LOCK_ENGAGE_HIGH => Self::HighEndEngaged,
            Self::LowEndEngaged if raw_position >= RANGE_LOCK_RELEASE_LOW => Self::Released,
            Self::HighEndEngaged if raw_position <= RANGE_LOCK_RELEASE_HIGH => Self::Released,
            state => state,
        }
    }

    /// The end-stop force for this state, `-10_000..=10_000`; `None` while
    /// released. Shared by the engine and the coordinator.
    ///
    /// The force always pushes the wheel back towards centre. The steering
    /// axis increases to the right and a positive force turns the wheel to
    /// the right, so the low raw end produces `+boundary_force` and the high
    /// raw end `-boundary_force`, clamped to ±10 000. The legacy code had the
    /// opposite sign, which only opposed rotation under its reversed
    /// constant-force encoding (hardware observation, 2026-11-29).
    pub(crate) fn boundary_force(self, boundary_force: i32) -> Option<i32> {
        match self {
            Self::Released => None,
            Self::LowEndEngaged => Some(boundary_force.clamp(-10_000, 10_000)),
            Self::HighEndEngaged => Some(boundary_force.saturating_neg().clamp(-10_000, 10_000)),
        }
    }
}
