// SPDX-License-Identifier: GPL-3.0-or-later

//! Timing options of the device lifecycle (port of `BrokerDeviceManagerOptions`).

use logicontrol_common::Micros;

/// Every delay and timeout the device lifecycle uses, in microseconds of the
/// broker's monotonic clock.
///
/// All values must be non-negative. [`DeviceOptions::sanitized`] clamps
/// negative values to zero and is applied by every constructor that takes options.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct DeviceOptions {
    /// Delay between a device-change notification (or a handled output fault)
    /// and the rescan it causes. Legacy default 200 ms.
    pub rescan_debounce: Micros,
    /// How long to wait for the native presentation after a mode switch.
    /// Legacy default 10 s.
    pub native_mode_timeout: Micros,
    /// Interval between enumerations while waiting for the native presentation.
    /// The legacy manager reused the rescan debounce (200 ms) for this.
    pub native_mode_poll_interval: Micros,
    /// Timeout handed to the calibration monitor for the power-on sweep.
    /// Legacy default 15 s.
    pub calibration_timeout: Micros,
    /// Delay between finding the native presentation and opening it. Legacy default 250 ms.
    pub native_mode_settle_delay: Micros,
    /// Bound for every attach/detach hand-off: initialisation writes, the
    /// ready barrier, the StopAll barrier on detach. Legacy default 1 s.
    pub output_ready_timeout: Micros,
    /// Delay before calibrating again after the calibration timed out
    /// (wheel power absent). Legacy default 1 s; at least 1 ms is used.
    pub power_retry_delay: Micros,
    /// How long [`DeviceManagerHandle::select`](crate::DeviceManagerHandle::select)
    /// waits for the selection's transition to finish. Not a legacy option
    /// (the legacy call had no timeout). Default 60 s.
    pub select_timeout: Micros,
}

impl DeviceOptions {
    /// The legacy defaults.
    pub const DEFAULT: Self = Self {
        rescan_debounce: Micros::from_millis(200),
        native_mode_timeout: Micros::from_secs(10),
        native_mode_poll_interval: Micros::from_millis(200),
        calibration_timeout: Micros::from_secs(15),
        native_mode_settle_delay: Micros::from_millis(250),
        output_ready_timeout: Micros::from_secs(1),
        power_retry_delay: Micros::from_secs(1),
        select_timeout: Micros::from_secs(60),
    };

    /// Negative spans clamped to zero.
    pub fn sanitized(self) -> Self {
        let clamp = |value: Micros| Micros(value.0.max(0));
        Self {
            rescan_debounce: clamp(self.rescan_debounce),
            native_mode_timeout: clamp(self.native_mode_timeout),
            native_mode_poll_interval: clamp(self.native_mode_poll_interval),
            calibration_timeout: clamp(self.calibration_timeout),
            native_mode_settle_delay: clamp(self.native_mode_settle_delay),
            output_ready_timeout: clamp(self.output_ready_timeout),
            power_retry_delay: clamp(self.power_retry_delay),
            select_timeout: clamp(self.select_timeout),
        }
    }
}

impl Default for DeviceOptions {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_legacy_values() {
        let options = DeviceOptions::default();
        assert_eq!(options.rescan_debounce, Micros(200_000));
        assert_eq!(options.native_mode_timeout, Micros(10_000_000));
        assert_eq!(options.native_mode_poll_interval, Micros(200_000));
        assert_eq!(options.calibration_timeout, Micros(15_000_000));
        assert_eq!(options.native_mode_settle_delay, Micros(250_000));
        assert_eq!(options.output_ready_timeout, Micros(1_000_000));
        assert_eq!(options.power_retry_delay, Micros(1_000_000));
    }

    #[test]
    fn negative_values_are_clamped() {
        let options = DeviceOptions {
            rescan_debounce: Micros(-1),
            ..DeviceOptions::DEFAULT
        }
        .sanitized();
        assert_eq!(options.rescan_debounce, Micros::ZERO);
    }
}
