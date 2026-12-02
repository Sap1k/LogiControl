// SPDX-License-Identifier: GPL-3.0-or-later

//! Timing options of the device lifecycle (port of `BrokerDeviceManagerOptions`).

use std::time::Duration;

/// Every delay and timeout the device lifecycle uses, as spans of the
/// broker's monotonic clock. Spans are non-negative by type.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct DeviceOptions {
    /// Delay between a device-change notification (or a handled output fault)
    /// and the rescan it causes. Legacy default 200 ms.
    pub rescan_debounce: Duration,
    /// How long to wait for the native presentation after a mode switch.
    /// Legacy default 10 s.
    pub native_mode_timeout: Duration,
    /// Interval between enumerations while waiting for the native presentation.
    /// The legacy manager reused the rescan debounce (200 ms) for this.
    pub native_mode_poll_interval: Duration,
    /// Timeout handed to the calibration monitor for the power-on sweep.
    /// Legacy default 15 s.
    pub calibration_timeout: Duration,
    /// Delay between finding the native presentation and opening it. Legacy default 250 ms.
    pub native_mode_settle_delay: Duration,
    /// Bound for every attach/detach hand-off: initialisation writes, the
    /// ready barrier, the StopAll barrier on detach. Legacy default 1 s.
    pub output_ready_timeout: Duration,
    /// Delay before calibrating again after the calibration timed out
    /// (wheel power absent). Legacy default 1 s; at least 1 ms is used.
    pub power_retry_delay: Duration,
    /// How long [`DeviceManagerHandle::select`](crate::DeviceManagerHandle::select)
    /// waits for the selection's transition to finish. Not a legacy option
    /// (the legacy call had no timeout). Default 60 s.
    pub select_timeout: Duration,
}

impl DeviceOptions {
    /// The legacy defaults.
    pub const DEFAULT: Self = Self {
        rescan_debounce: Duration::from_millis(200),
        native_mode_timeout: Duration::from_secs(10),
        native_mode_poll_interval: Duration::from_millis(200),
        calibration_timeout: Duration::from_secs(15),
        native_mode_settle_delay: Duration::from_millis(250),
        output_ready_timeout: Duration::from_secs(1),
        power_retry_delay: Duration::from_secs(1),
        select_timeout: Duration::from_secs(60),
    };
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
        assert_eq!(options.rescan_debounce, Duration::from_millis(200));
        assert_eq!(options.native_mode_timeout, Duration::from_secs(10));
        assert_eq!(
            options.native_mode_poll_interval,
            Duration::from_millis(200)
        );
        assert_eq!(options.calibration_timeout, Duration::from_secs(15));
        assert_eq!(options.native_mode_settle_delay, Duration::from_millis(250));
        assert_eq!(options.output_ready_timeout, Duration::from_secs(1));
        assert_eq!(options.power_retry_delay, Duration::from_secs(1));
    }
}
