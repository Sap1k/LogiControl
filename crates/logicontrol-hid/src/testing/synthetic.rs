// SPDX-License-Identifier: GPL-3.0-or-later

use super::calibration::FakeCalibrationMonitor;
use super::devices::{PID_DRIVING_FORCE_GT, REVISION_DRIVING_FORCE_GT};
use super::enumerator::FakeEnumerator;
use super::input::FakeInputReader;
use super::notifications::FakeNotificationSource;
use super::transport::FakeTransportFactory;
use crate::api::{DriverInfo, HidDeviceInfo, HidInputReport, HidInputValue};
use logicontrol_protocol::catalog::LOGITECH_VENDOR_ID;
use std::time::{Duration, SystemTime};
use uuid::Uuid;

/// The legacy synthetic reader waited 33 ms between reports.
pub const SYNTHETIC_PACING: Duration = Duration::from_millis(33);

/// The configuration ID the legacy broker gave its fake wheel
/// (`BrokerControlService.FakeWheelId`).
pub const SYNTHETIC_WHEEL_CONFIGURATION_ID: Uuid =
    Uuid::from_u128(0x4322029f_bbeb_48df_9757_9cb1d9bfd0ad);

/// The device the legacy broker presented in `--fake-hid` mode:
/// path and instance ID `fake-hid`, `046D:C29A` revision `1326` (a DFGT in
/// native mode), Generic Desktop / Joystick, reports 9/8/0, no devnode details.
pub fn synthetic_wheel_device() -> HidDeviceInfo {
    HidDeviceInfo {
        path: "fake-hid".to_owned(),
        instance_id: "fake-hid".to_owned(),
        vendor_id: LOGITECH_VENDOR_ID,
        product_id: PID_DRIVING_FORCE_GT,
        version: REVISION_DRIVING_FORCE_GT,
        usage_page: 0x01,
        usage: 0x04,
        input_report_len: 9,
        output_report_len: 8,
        feature_report_len: 0,
        container_id: None,
        location_paths: Vec::new(),
        parent_instance_id: None,
        bus_reported_description: None,
        driver: DriverInfo::default(),
    }
}

/// Report number `sequence` (1-based) of the legacy `SyntheticHidInputReader`.
///
/// Steering (`0x30`, 0..=16383), accelerator (`0x31`, 0..=255) and brake
/// (`0x32`, 0..=255) follow slow sine/cosine waves with phase
/// `(sequence - 1) / 60`; button 1 is held for the first 20 of every 120
/// reports. Rounding is to nearest-even, like .NET `Math.Round`.
pub fn synthetic_report(sequence: u64, sampled_at: SystemTime) -> HidInputReport {
    let phase = sequence.saturating_sub(1) as f64 / 60.0;
    let steering = ((phase.sin() + 1.0) * 8191.5).round_ties_even() as i32;
    let accelerator = (((phase * 0.7).sin() + 1.0) * 127.5).round_ties_even() as i32;
    let brake = (((phase * 0.5).cos() + 1.0) * 127.5).round_ties_even() as i32;
    let value = |usage, raw_value, logical_maximum| HidInputValue {
        usage_page: 0x01,
        usage,
        raw_value,
        logical_minimum: 0,
        logical_maximum,
    };
    HidInputReport {
        sequence,
        sampled_at,
        values: vec![
            value(0x30, steering, 16_383),
            value(0x31, accelerator, 255),
            value(0x32, brake, 255),
        ],
        pressed_buttons: if sequence % 120 < 20 {
            vec![1]
        } else {
            Vec::new()
        },
    }
}

/// A complete set of fakes for one test or one `--fake-hid` broker.
///
/// ```
/// use logicontrol_hid::testing::{FakeHid, synthetic_wheel_device};
/// use logicontrol_hid::{HidEnumerator, HidInputReader};
/// use std::time::Duration;
///
/// let hid = FakeHid::synthetic_wheel();
/// assert_eq!(hid.enumerator.enumerate().unwrap(), vec![synthetic_wheel_device()]);
/// let mut stream = hid.input.open(&synthetic_wheel_device()).unwrap();
/// assert!(stream.next_report(Duration::from_secs(1)).unwrap().is_some());
/// ```
#[derive(Clone, Debug, Default)]
pub struct FakeHid {
    pub enumerator: FakeEnumerator,
    pub notifications: FakeNotificationSource,
    pub transports: FakeTransportFactory,
    pub calibration: FakeCalibrationMonitor,
    pub input: FakeInputReader,
}

impl FakeHid {
    /// No devices, succeeding calibration, scripted (empty) input.
    pub fn new() -> Self {
        Self::default()
    }

    /// What the legacy broker presented with `--fake-hid`: one native DFGT
    /// ([`synthetic_wheel_device`]) and the synthetic input generator paced at
    /// [`SYNTHETIC_PACING`]. Output goes to the fake transports' log.
    pub fn synthetic_wheel() -> Self {
        Self {
            enumerator: FakeEnumerator::with_devices(vec![synthetic_wheel_device()]),
            input: FakeInputReader::synthetic(SYNTHETIC_PACING),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_report_matches_legacy_values() {
        let at = SystemTime::UNIX_EPOCH;
        // Report 1: phase 0 -> sin 0, cos 1.
        let first = synthetic_report(1, at);
        let raw: Vec<i32> = first.values.iter().map(|v| v.raw_value).collect();
        // (0 + 1) * 8191.5 = 8191.5 -> ties-to-even 8192; 127.5 -> 128; 255.
        assert_eq!(raw, vec![8192, 128, 255]);
        assert_eq!(first.pressed_buttons, vec![1]);

        // Report 61: phase 1.
        let r = synthetic_report(61, at);
        let expected_steering = ((1f64.sin() + 1.0) * 8191.5).round_ties_even() as i32;
        assert_eq!(r.values[0].raw_value, expected_steering);
        assert_eq!(r.values[0].raw_value, 15_084);
        assert!(r.pressed_buttons.is_empty());
    }

    #[test]
    fn synthetic_buttons_follow_the_120_report_cycle() {
        let at = SystemTime::UNIX_EPOCH;
        assert_eq!(synthetic_report(19, at).pressed_buttons, vec![1]);
        assert!(synthetic_report(20, at).pressed_buttons.is_empty());
        assert!(synthetic_report(119, at).pressed_buttons.is_empty());
        assert_eq!(synthetic_report(120, at).pressed_buttons, vec![1]);
        assert_eq!(synthetic_report(139, at).pressed_buttons, vec![1]);
        assert!(synthetic_report(140, at).pressed_buttons.is_empty());
    }

    #[test]
    fn synthetic_values_stay_within_logical_bounds() {
        for sequence in 1..2_000 {
            for value in synthetic_report(sequence, SystemTime::UNIX_EPOCH).values {
                assert!(value.raw_value >= value.logical_minimum);
                assert!(value.raw_value <= value.logical_maximum);
            }
        }
    }

    #[test]
    fn synthetic_device_matches_legacy_fake_hid() {
        let device = synthetic_wheel_device();
        assert_eq!(device.path, "fake-hid");
        assert_eq!(
            (device.vendor_id, device.product_id, device.version),
            (0x046D, 0xC29A, 0x1326)
        );
        assert_eq!(
            (
                device.input_report_len,
                device.output_report_len,
                device.feature_report_len
            ),
            (9, 8, 0)
        );
        assert!(device.is_joystick());
    }
}
