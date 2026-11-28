// SPDX-License-Identifier: GPL-3.0-or-later

use super::handles::{OverlappedReader, PreparsedData, open_device};
use super::hidp::{steering_axis, steering_value};
use crate::api::{HidCalibrationMonitor, HidDeviceInfo, HidError, SteeringCalibrationObservation};
use crate::calibration::{
    SteeringCalibrationTracker, SteeringSampleSource, steering_bounds, wait_for_calibration,
};
use crate::guard::check_hardware_access;
use logicontrol_common::{CancelToken, Clock, Micros};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;

/// Watches a compatibility-mode wheel's steering axis until its power-on
/// calibration has finished (port of `WindowsHidCalibrationMonitor`).
///
/// The loop itself is [`wait_for_calibration`]; this type supplies samples
/// from overlapped reads and a monotonic clock.
#[derive(Copy, Clone, Debug, Default)]
pub struct Win32HidCalibrationMonitor;

impl Win32HidCalibrationMonitor {
    /// Creates the monitor. No device is touched until a wait starts.
    pub fn new() -> Self {
        Self
    }
}

struct MonotonicClock(Instant);

impl Clock for MonotonicClock {
    fn now(&self) -> Micros {
        Micros::from_duration(self.0.elapsed())
    }
}

struct SteeringSource<'a> {
    reader: OverlappedReader,
    preparsed: &'a PreparsedData,
    /// The steering axis's link collection, from the descriptor.
    link_collection: u16,
}

impl SteeringSampleSource for SteeringSource<'_> {
    fn next_sample(&mut self, wait: Duration) -> Result<Option<u32>, HidError> {
        match self.reader.read(wait)? {
            None => Ok(None),
            Some(report) => steering_value(self.preparsed, report, self.link_collection).map(Some),
        }
    }
}

impl HidCalibrationMonitor for Win32HidCalibrationMonitor {
    fn wait_for_completion(
        &self,
        device: &HidDeviceInfo,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<SteeringCalibrationObservation, HidError> {
        check_hardware_access()?;
        if device.input_report_len == 0 {
            return Err(HidError::InvalidData(
                "the HID collection has no input report".to_owned(),
            ));
        }
        let file = open_device(&device.path, GENERIC_READ.0, FILE_FLAG_OVERLAPPED)?;
        let preparsed = PreparsedData::from_handle(&file)?;
        let axis = steering_axis(&preparsed)?;
        let (minimum, maximum) = steering_bounds(axis.logical_minimum, axis.logical_maximum)?;
        let mut tracker = SteeringCalibrationTracker::new(minimum, maximum)?;
        // Declared after `preparsed`, so it (and any pending read) is dropped first.
        let mut source = SteeringSource {
            reader: OverlappedReader::new(file, usize::from(device.input_report_len))?,
            preparsed: &preparsed,
            link_collection: axis.link_collection,
        };
        let clock = MonotonicClock(Instant::now());
        wait_for_calibration(&mut source, &mut tracker, &clock, timeout, cancel)
    }
}
