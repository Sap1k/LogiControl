// SPDX-License-Identifier: GPL-3.0-or-later

//! The real HID implementation on Microsoft's inbox HID stack (feature `win32`).
//!
//! Only the broker binary enables this module. It is verified by compilation,
//! clippy and review only: no test in this workspace executes it against a
//! device, and every entry point first calls
//! [`check_hardware_access`](crate::guard::check_hardware_access), so with
//! `LOGICONTROL_FORBID_HID=1` it returns [`HidError::Forbidden`](crate::HidError::Forbidden)
//! before touching any device API.
//!
//! | Type | Implements |
//! |---|---|
//! | [`Win32HidEnumerator`] | [`HidEnumerator`](crate::HidEnumerator): SetupAPI and CfgMgr enumeration |
//! | [`Win32HidTransportFactory`] / [`Win32HidTransport`] | [`HidTransportFactory`](crate::HidTransportFactory): output reports |
//! | [`Win32HidInputReader`] / [`Win32HidInputStream`] | [`HidInputReader`](crate::HidInputReader): overlapped input reads |
//! | [`Win32HidCalibrationMonitor`] | [`HidCalibrationMonitor`](crate::HidCalibrationMonitor): the power-on calibration wait |
//! | [`Win32HidNotificationSource`] | [`HidNotificationSource`](crate::HidNotificationSource): `CM_Register_Notification` |
//!
//! Every handle and allocation is owned by an RAII type in `handles`.

mod calibration;
mod enumerate;
mod handles;
mod hidp;
mod input;
mod notify;
mod transport;

pub use calibration::Win32HidCalibrationMonitor;
pub use enumerate::Win32HidEnumerator;
pub use input::{Win32HidInputReader, Win32HidInputStream};
pub use notify::Win32HidNotificationSource;
pub use transport::{Win32HidTransport, Win32HidTransportFactory};
