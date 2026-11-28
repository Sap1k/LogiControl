// SPDX-License-Identifier: GPL-3.0-or-later

//! Frozen HID contract.
//!
//! Every call is blocking and bounded by a timeout or a [`CancelToken`]. The
//! broker's I/O drivers call these from dedicated threads; pure state machines
//! never do. Items may be added here, but existing signatures must not change.

use logicontrol_common::CancelToken;
use std::fmt;
use std::sync::mpsc::Sender;
use std::time::{Duration, SystemTime};
use uuid::Uuid;

/// Driver details shown in the UI's technical-details panel.
#[derive(Clone, Eq, PartialEq, Hash, Debug, Default)]
pub struct DriverInfo {
    pub service: Option<String>,
    pub provider: Option<String>,
    pub inf_path: Option<String>,
}

/// A read-only description of one HID device interface.
///
/// A USB PID describes the wheel's current presentation mode, not its model;
/// `version` (`HIDD_ATTRIBUTES.VersionNumber`, USB `bcdDevice`) is required to
/// identify a model.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct HidDeviceInfo {
    /// Device interface path, as passed to `CreateFileW`.
    pub path: String,
    pub instance_id: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub version: u16,
    pub usage_page: u16,
    pub usage: u16,
    /// `HIDP_CAPS.InputReportByteLength`.
    pub input_report_len: u16,
    /// `HIDP_CAPS.OutputReportByteLength`. Output reports must be exactly this long.
    pub output_report_len: u16,
    /// `HIDP_CAPS.FeatureReportByteLength`.
    pub feature_report_len: u16,
    pub container_id: Option<Uuid>,
    pub location_paths: Vec<String>,
    pub parent_instance_id: Option<String>,
    pub bus_reported_description: Option<String>,
    pub driver: DriverInfo,
}

impl HidDeviceInfo {
    /// Generic Desktop / Joystick.
    pub fn is_joystick(&self) -> bool {
        self.usage_page == 0x01 && self.usage == 0x04
    }
}

/// A device-tree change. Sources do not distinguish arrival from removal:
/// consumers rescan and compare.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum HidDeviceChange {
    RescanRequired,
}

/// Failure of a HID operation.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub enum HidError {
    /// The device is gone (`ERROR_DEVICE_NOT_CONNECTED` and friends).
    NotConnected,
    AccessDenied,
    Timeout,
    Cancelled,
    /// Real hardware access was refused because `LOGICONTROL_FORBID_HID` is set.
    Forbidden,
    /// The report length does not match the device's report length.
    InvalidReportLength {
        expected: usize,
        actual: usize,
    },
    /// The device's descriptor or data did not have the expected shape.
    InvalidData(String),
    /// Any other Win32 error code.
    Io(u32),
}

impl fmt::Display for HidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConnected => f.write_str("the device is not connected"),
            Self::AccessDenied => f.write_str("access to the device was denied"),
            Self::Timeout => f.write_str("the HID operation timed out"),
            Self::Cancelled => f.write_str("the HID operation was cancelled"),
            Self::Forbidden => f.write_str("hardware access is forbidden in this process"),
            Self::InvalidReportLength { expected, actual } => write!(
                f,
                "the report is {actual} bytes but the device requires {expected}"
            ),
            Self::InvalidData(detail) => write!(f, "unexpected HID data: {detail}"),
            Self::Io(code) => write!(f, "Win32 error {code}"),
        }
    }
}

impl std::error::Error for HidError {}

/// Lists present HID device interfaces without opening them for I/O.
pub trait HidEnumerator: Send + Sync {
    fn enumerate(&self) -> Result<Vec<HidDeviceInfo>, HidError>;
}

/// Reports device-tree changes.
pub trait HidNotificationSource: Send + Sync {
    /// Sends [`HidDeviceChange`] values to `sender` until the returned guard is dropped.
    fn subscribe(&self, sender: Sender<HidDeviceChange>) -> Result<Box<dyn Send>, HidError>;
}

/// An open output handle to one device.
///
/// The two output paths are deliberately separate so that a caller cannot
/// accidentally change the transfer type used for mode switching.
pub trait HidTransport: Send {
    fn device(&self) -> &HidDeviceInfo;

    /// Sends a report with `HidD_SetOutputReport` (a control transfer).
    /// Used only for mode switching. `report.len()` must equal `output_report_len`.
    fn set_output_report(&mut self, report: &[u8]) -> Result<(), HidError>;

    /// Sends a report with an overlapped `WriteFile` (the interrupt OUT pipe).
    /// Used for all force-feedback output. `report.len()` must equal `output_report_len`.
    fn write_output_report(&mut self, report: &[u8], timeout: Duration) -> Result<(), HidError>;

    /// Returns a handle that cancels in-flight I/O on this transport from another thread.
    fn canceller(&self) -> Box<dyn Fn() + Send + Sync>;
}

pub trait HidTransportFactory: Send + Sync {
    fn open_for_output(&self, device: &HidDeviceInfo) -> Result<Box<dyn HidTransport>, HidError>;
}

/// What the steering axis did while a wheel ran its power-on calibration.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
pub struct SteeringCalibrationObservation {
    pub sample_count: u32,
    pub minimum: u32,
    pub maximum: u32,
    pub last: u32,
}

/// Watches a compatibility-mode wheel until its power-on calibration has finished.
pub trait HidCalibrationMonitor: Send + Sync {
    /// Blocks until calibration completes, `timeout` elapses ([`HidError::Timeout`])
    /// or `cancel` fires ([`HidError::Cancelled`]).
    fn wait_for_completion(
        &self,
        device: &HidDeviceInfo,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<SteeringCalibrationObservation, HidError>;
}

/// One parsed value from an input report.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct HidInputValue {
    pub usage_page: u16,
    pub usage: u16,
    pub raw_value: i32,
    pub logical_minimum: i32,
    pub logical_maximum: i32,
}

/// One parsed input report.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct HidInputReport {
    pub sequence: u64,
    pub sampled_at: SystemTime,
    /// At most 32 values.
    pub values: Vec<HidInputValue>,
    /// One-based button numbers, at most 128.
    pub pressed_buttons: Vec<u16>,
}

pub trait HidInputReader: Send + Sync {
    fn open(&self, device: &HidDeviceInfo) -> Result<Box<dyn HidInputStream>, HidError>;
}

pub trait HidInputStream: Send {
    /// Waits up to `timeout` for the next report. `Ok(None)` means no report arrived in time.
    fn next_report(&mut self, timeout: Duration) -> Result<Option<HidInputReport>, HidError>;
}
