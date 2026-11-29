// SPDX-License-Identifier: GPL-3.0-or-later

use super::lock;
use super::synthetic::synthetic_report;
use crate::api::{
    HidDeviceInfo, HidError, HidInputReader, HidInputReport, HidInputStream, HidInputValue,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// One scripted step of a [`FakeInputReader`] stream.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum InputEvent {
    /// `next_report` returns `Ok(Some(report))`.
    Report(HidInputReport),
    /// `next_report` returns `Err(error)`.
    Error(HidError),
    /// `next_report` returns `Ok(None)` (no report within the timeout).
    Silence,
}

/// Builds an input report from `(usage_page, usage, raw, logical_min, logical_max)` tuples.
///
/// `sampled_at` is `UNIX_EPOCH + sequence` milliseconds so that scripted
/// reports are deterministic.
pub fn input_report(
    sequence: u64,
    values: &[(u16, u16, i32, i32, i32)],
    pressed_buttons: &[u16],
) -> HidInputReport {
    HidInputReport {
        sequence,
        sampled_at: SystemTime::UNIX_EPOCH + Duration::from_millis(sequence),
        values: values
            .iter()
            .map(
                |&(usage_page, usage, raw_value, logical_minimum, logical_maximum)| HidInputValue {
                    usage_page,
                    usage,
                    raw_value,
                    logical_minimum,
                    logical_maximum,
                },
            )
            .collect(),
        pressed_buttons: pressed_buttons.to_vec(),
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Debug)]
enum Mode {
    Scripted,
    Synthetic { pacing: Duration },
}

/// A scriptable [`HidInputReader`].
///
/// In scripted mode every stream pops events from one shared queue; an empty
/// queue yields `Ok(None)` immediately (no real-time wait), so tests on fake
/// time never block. In synthetic mode each stream produces the legacy
/// `SyntheticHidInputReader` sequence (see [`synthetic_report`]), paced by
/// real time.
///
/// ```
/// use logicontrol_hid::testing::{FakeInputReader, devices, input_report};
/// use logicontrol_hid::{HidError, HidInputReader};
/// use logicontrol_protocol::WheelModel;
/// use std::time::Duration;
///
/// let reader = FakeInputReader::new();
/// reader.push_report(input_report(1, &[(0x01, 0x30, 8192, 0, 16383)], &[1]));
/// reader.push_error(HidError::NotConnected);
/// let mut stream = reader.open(&devices::native(WheelModel::DrivingForceGT, "w")).unwrap();
/// assert_eq!(stream.next_report(Duration::ZERO).unwrap().unwrap().pressed_buttons, vec![1]);
/// assert_eq!(stream.next_report(Duration::ZERO), Err(HidError::NotConnected));
/// assert_eq!(stream.next_report(Duration::ZERO), Ok(None));
/// ```
#[derive(Clone, Debug)]
pub struct FakeInputReader {
    inner: Arc<InputInner>,
}

#[derive(Debug)]
struct InputInner {
    mode: Mode,
    state: Mutex<InputState>,
    live_streams: AtomicUsize,
}

#[derive(Default, Debug)]
struct InputState {
    events: VecDeque<InputEvent>,
    open_errors: VecDeque<HidError>,
    opens: u32,
    devices: Vec<HidDeviceInfo>,
}

impl Default for FakeInputReader {
    fn default() -> Self {
        Self::with_mode(Mode::Scripted)
    }
}

impl FakeInputReader {
    fn with_mode(mode: Mode) -> Self {
        Self {
            inner: Arc::new(InputInner {
                mode,
                state: Mutex::default(),
                live_streams: AtomicUsize::new(0),
            }),
        }
    }

    /// A scripted reader with an empty queue.
    pub fn new() -> Self {
        Self::default()
    }

    /// A reader whose streams generate the legacy synthetic wheel input,
    /// emitting at most one report per `pacing` of real time (legacy: 33 ms;
    /// `Duration::ZERO` emits on every call).
    pub fn synthetic(pacing: Duration) -> Self {
        Self::with_mode(Mode::Synthetic { pacing })
    }

    /// Queues one event (scripted mode).
    pub fn push(&self, event: InputEvent) {
        lock(&self.inner.state).events.push_back(event);
    }

    /// Queues one report (scripted mode).
    pub fn push_report(&self, report: HidInputReport) {
        self.push(InputEvent::Report(report));
    }

    /// Queues several reports (scripted mode).
    pub fn push_reports(&self, reports: impl IntoIterator<Item = HidInputReport>) {
        let mut state = lock(&self.inner.state);
        state
            .events
            .extend(reports.into_iter().map(InputEvent::Report));
    }

    /// Queues one error (scripted mode).
    pub fn push_error(&self, error: HidError) {
        self.push(InputEvent::Error(error));
    }

    /// Queues one `Ok(None)` (scripted mode).
    pub fn push_silence(&self) {
        self.push(InputEvent::Silence);
    }

    /// Number of queued events not yet consumed.
    pub fn pending(&self) -> usize {
        lock(&self.inner.state).events.len()
    }

    /// Makes the next `open` fail with `error`.
    pub fn fail_next_open(&self, error: HidError) {
        lock(&self.inner.state).open_errors.push_back(error);
    }

    /// Number of `open` calls, including failed ones.
    pub fn open_count(&self) -> u32 {
        lock(&self.inner.state).opens
    }

    /// The device passed to each `open` call, in order.
    pub fn devices_opened(&self) -> Vec<HidDeviceInfo> {
        lock(&self.inner.state).devices.clone()
    }

    /// Number of streams currently open (not yet dropped).
    pub fn live_streams(&self) -> usize {
        self.inner.live_streams.load(Ordering::SeqCst)
    }

    /// Opens the concrete fake stream.
    pub fn open_fake(&self, device: &HidDeviceInfo) -> Result<FakeInputStream, HidError> {
        {
            let mut state = lock(&self.inner.state);
            state.opens += 1;
            state.devices.push(device.clone());
            if let Some(error) = state.open_errors.pop_front() {
                return Err(error);
            }
        }
        self.inner.live_streams.fetch_add(1, Ordering::SeqCst);
        Ok(FakeInputStream {
            inner: Arc::clone(&self.inner),
            sequence: 0,
            last_emitted: None,
        })
    }
}

impl HidInputReader for FakeInputReader {
    fn open(&self, device: &HidDeviceInfo) -> Result<Box<dyn HidInputStream>, HidError> {
        Ok(Box::new(self.open_fake(device)?))
    }
}

/// A stream opened by [`FakeInputReader`].
#[derive(Debug)]
pub struct FakeInputStream {
    inner: Arc<InputInner>,
    sequence: u64,
    last_emitted: Option<Instant>,
}

impl FakeInputStream {
    fn next_synthetic(&mut self, pacing: Duration, timeout: Duration) -> Option<HidInputReport> {
        if let Some(last) = self.last_emitted {
            let due = last + pacing;
            let now = Instant::now();
            if now < due {
                std::thread::sleep((due - now).min(timeout));
                if Instant::now() < due {
                    return None;
                }
            }
        }
        self.last_emitted = Some(Instant::now());
        self.sequence += 1;
        Some(synthetic_report(self.sequence, SystemTime::now()))
    }
}

impl HidInputStream for FakeInputStream {
    fn next_report(&mut self, timeout: Duration) -> Result<Option<HidInputReport>, HidError> {
        match self.inner.mode {
            Mode::Synthetic { pacing } => Ok(self.next_synthetic(pacing, timeout)),
            Mode::Scripted => match lock(&self.inner.state).events.pop_front() {
                Some(InputEvent::Report(report)) => Ok(Some(report)),
                Some(InputEvent::Error(error)) => Err(error),
                Some(InputEvent::Silence) | None => Ok(None),
            },
        }
    }
}

impl Drop for FakeInputStream {
    fn drop(&mut self) {
        self.inner.live_streams.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::devices;
    use logicontrol_protocol::WheelModel;

    fn device() -> HidDeviceInfo {
        devices::native(WheelModel::DrivingForceGT, "w")
    }

    #[test]
    fn scripted_events_are_shared_and_ordered() {
        let reader = FakeInputReader::new();
        reader.push_reports([input_report(1, &[], &[]), input_report(2, &[], &[3])]);
        reader.push_silence();
        reader.push_report(input_report(3, &[], &[]));
        assert_eq!(reader.pending(), 4);
        let mut a = reader.open(&device()).unwrap();
        let mut b = reader.open(&device()).unwrap();
        assert_eq!(a.next_report(Duration::ZERO).unwrap().unwrap().sequence, 1);
        assert_eq!(b.next_report(Duration::ZERO).unwrap().unwrap().sequence, 2);
        assert_eq!(a.next_report(Duration::ZERO), Ok(None));
        assert_eq!(a.next_report(Duration::ZERO).unwrap().unwrap().sequence, 3);
        assert_eq!(b.next_report(Duration::ZERO), Ok(None));
        assert_eq!(reader.live_streams(), 2);
        drop(a);
        assert_eq!(reader.live_streams(), 1);
    }

    #[test]
    fn open_errors_are_injected_and_opens_recorded() {
        let reader = FakeInputReader::new();
        reader.fail_next_open(HidError::AccessDenied);
        assert!(matches!(
            reader.open(&device()),
            Err(HidError::AccessDenied)
        ));
        assert!(reader.open(&device()).is_ok());
        assert_eq!(reader.open_count(), 2);
        assert_eq!(reader.devices_opened().len(), 2);
    }

    #[test]
    fn input_report_builder_is_deterministic() {
        let report = input_report(5, &[(0x01, 0x31, 200, 0, 255)], &[2, 4]);
        assert_eq!(
            report.sampled_at,
            SystemTime::UNIX_EPOCH + Duration::from_millis(5)
        );
        assert_eq!(report.values[0].usage, 0x31);
        assert_eq!(report.values[0].logical_maximum, 255);
        assert_eq!(report.pressed_buttons, vec![2, 4]);
    }

    #[test]
    fn synthetic_streams_count_from_one_without_pacing() {
        let reader = FakeInputReader::synthetic(Duration::ZERO);
        let mut stream = reader.open(&device()).unwrap();
        for expected in 1..=3 {
            let report = stream.next_report(Duration::ZERO).unwrap().unwrap();
            assert_eq!(report.sequence, expected);
            assert_eq!(
                report.values,
                synthetic_report(expected, report.sampled_at).values
            );
        }
    }

    #[test]
    fn synthetic_pacing_returns_none_when_not_due() {
        let reader = FakeInputReader::synthetic(Duration::from_secs(3600));
        let mut stream = reader.open(&device()).unwrap();
        assert!(stream.next_report(Duration::ZERO).unwrap().is_some());
        assert_eq!(stream.next_report(Duration::ZERO), Ok(None));
    }
}
