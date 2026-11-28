// SPDX-License-Identifier: GPL-3.0-or-later

//! Scripted, inspectable HID fakes for tests in this and other crates, and for
//! the broker's `--fake-hid` mode.
//!
//! Every fake is a cheap `Clone` handle onto shared state: keep one clone in
//! the test to script and inspect, and hand another (usually boxed or in an
//! `Arc`) to the code under test. All fakes are `Send + Sync` and never touch
//! a real device. None of them sleeps on real time unless a test asks for it
//! explicitly (write delays, synthetic input pacing).
//!
//! | Fake | Trait | Highlights |
//! |---|---|---|
//! | [`FakeEnumerator`] | [`HidEnumerator`](crate::HidEnumerator) | mutable list, scripted results, error injection, blocking calls, call count |
//! | [`FakeNotificationSource`] | [`HidNotificationSource`](crate::HidNotificationSource) | `trigger()` sends `RescanRequired`; subscribe errors; disconnect |
//! | [`FakeTransportFactory`] / [`FakeTransport`] | [`HidTransportFactory`](crate::HidTransportFactory) / [`HidTransport`](crate::HidTransport) | one ordered [`OutputLog`] for every report and path; per-path [`FakeTransportControl`] with per-call errors, gates, delays, cancel/drop counters |
//! | [`FakeCalibrationMonitor`] | [`HidCalibrationMonitor`](crate::HidCalibrationMonitor) | succeed, fail, timeout-then-succeed, block until released |
//! | [`FakeInputReader`] | [`HidInputReader`](crate::HidInputReader) | scripted reports or the legacy synthetic generator |
//! | [`FakeHid`] | all of the above | a bundle; [`FakeHid::synthetic_wheel`] is the legacy `--fake-hid` setup |
//!
//! Device builders for every supported wheel live in [`devices`].

mod calibration;
pub mod devices;
mod enumerator;
mod gate;
mod input;
mod notifications;
mod synthetic;
mod transport;

pub use calibration::{CalibrationBehavior, DEFAULT_OBSERVATION, FakeCalibrationMonitor};
pub use devices::HidDeviceBuilder;
pub use enumerator::FakeEnumerator;
pub use gate::Gate;
pub use input::{FakeInputReader, FakeInputStream, InputEvent, input_report};
pub use notifications::FakeNotificationSource;
pub use synthetic::{
    FakeHid, SYNTHETIC_PACING, SYNTHETIC_WHEEL_CONFIGURATION_ID, synthetic_report,
    synthetic_wheel_device,
};
pub use transport::{
    FakeTransport, FakeTransportControl, FakeTransportFactory, FakeTransportInfo, GateMode,
    OutputLog, OutputPath, OutputRecord,
};

use std::sync::{Mutex, MutexGuard};

/// Locks a mutex, ignoring poisoning (a panicking test thread must not
/// cascade into unrelated assertions).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Case-insensitive key for device paths (the legacy fakes compared paths
/// with `OrdinalIgnoreCase`, as Windows does).
fn path_key(path: &str) -> String {
    path.to_lowercase()
}
