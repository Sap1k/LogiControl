// SPDX-License-Identifier: GPL-3.0-or-later

use super::gate::Gate;
use super::lock;
use crate::api::{HidCalibrationMonitor, HidDeviceInfo, HidError, SteeringCalibrationObservation};
use logicontrol_common::CancelToken;
use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The observation the legacy test monitors returned: 4 samples over a full 14-bit sweep.
pub const DEFAULT_OBSERVATION: SteeringCalibrationObservation = SteeringCalibrationObservation {
    sample_count: 4,
    minimum: 0,
    maximum: 16_383,
    last: 8_192,
};

/// What one `wait_for_completion` call does.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum CalibrationBehavior {
    /// Return this observation immediately.
    Succeed(SteeringCalibrationObservation),
    /// Return this error immediately (use [`HidError::Timeout`] for "wheel power absent").
    Fail(HidError),
    /// Block until [`FakeCalibrationMonitor::release`] (then succeed with
    /// [`DEFAULT_OBSERVATION`]) or until the caller's cancel token fires
    /// ([`HidError::Cancelled`]). The call's timeout is ignored so that tests
    /// never depend on real time.
    Block,
}

/// A scriptable [`HidCalibrationMonitor`].
///
/// Each call takes the next scripted behaviour, or the default behaviour when
/// the script is empty. Calls, devices and timeouts are recorded.
///
/// ```
/// use logicontrol_common::CancelToken;
/// use logicontrol_hid::testing::{DEFAULT_OBSERVATION, FakeCalibrationMonitor, devices};
/// use logicontrol_hid::{HidCalibrationMonitor, HidError};
/// use logicontrol_protocol::WheelModel;
/// use std::time::Duration;
///
/// let device = devices::compatibility(WheelModel::DrivingForceGT, "w");
/// let monitor = FakeCalibrationMonitor::timeout_then_success();
/// let cancel = CancelToken::new();
/// let wait = |m: &FakeCalibrationMonitor| m.wait_for_completion(&device, Duration::from_secs(30), &cancel);
/// assert_eq!(wait(&monitor), Err(HidError::Timeout));
/// assert_eq!(wait(&monitor), Ok(DEFAULT_OBSERVATION));
/// assert_eq!(monitor.call_count(), 2);
/// ```
#[derive(Clone)]
pub struct FakeCalibrationMonitor {
    inner: Arc<CalibrationInner>,
}

struct CalibrationInner {
    state: Mutex<CalibrationState>,
    gate: Gate,
}

type SuccessHook = Arc<dyn Fn() + Send + Sync>;

struct CalibrationState {
    script: VecDeque<CalibrationBehavior>,
    default: CalibrationBehavior,
    calls: u32,
    devices: Vec<HidDeviceInfo>,
    timeouts: Vec<Duration>,
    on_success: Option<SuccessHook>,
}

impl fmt::Debug for FakeCalibrationMonitor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = lock(&self.inner.state);
        f.debug_struct("FakeCalibrationMonitor")
            .field("script", &state.script)
            .field("default", &state.default)
            .field("calls", &state.calls)
            .finish_non_exhaustive()
    }
}

impl Default for FakeCalibrationMonitor {
    fn default() -> Self {
        Self::with_default(CalibrationBehavior::Succeed(DEFAULT_OBSERVATION))
    }
}

impl FakeCalibrationMonitor {
    /// A monitor whose calls behave like `default` unless scripted otherwise.
    pub fn with_default(default: CalibrationBehavior) -> Self {
        Self {
            inner: Arc::new(CalibrationInner {
                state: Mutex::new(CalibrationState {
                    script: VecDeque::new(),
                    default,
                    calls: 0,
                    devices: Vec::new(),
                    timeouts: Vec::new(),
                    on_success: None,
                }),
                gate: Gate::new(),
            }),
        }
    }

    /// Every call succeeds immediately with [`DEFAULT_OBSERVATION`] (legacy `CapturingCalibrationMonitor`).
    pub fn succeeding() -> Self {
        Self::default()
    }

    /// Every call fails immediately with `error`.
    pub fn failing(error: HidError) -> Self {
        Self::with_default(CalibrationBehavior::Fail(error))
    }

    /// The first call fails with [`HidError::Timeout`], later calls succeed
    /// (legacy `TimeoutThenSuccessCalibrationMonitor`).
    pub fn timeout_then_success() -> Self {
        let monitor = Self::succeeding();
        monitor.push(CalibrationBehavior::Fail(HidError::Timeout));
        monitor
    }

    /// Every call blocks until released or cancelled (legacy `BlockingCalibrationMonitor`).
    pub fn blocking() -> Self {
        Self::with_default(CalibrationBehavior::Block)
    }

    /// Queues the behaviour of a future call.
    pub fn push(&self, behavior: CalibrationBehavior) {
        lock(&self.inner.state).script.push_back(behavior);
    }

    /// Replaces the behaviour used when the script is empty.
    pub fn set_default(&self, behavior: CalibrationBehavior) {
        lock(&self.inner.state).default = behavior;
    }

    /// Runs `hook` on the calling thread just before every successful return.
    pub fn set_on_success(&self, hook: impl Fn() + Send + Sync + 'static) {
        lock(&self.inner.state).on_success = Some(Arc::new(hook));
    }

    /// Releases every current and future [`CalibrationBehavior::Block`] call.
    pub fn release(&self) {
        self.inner.gate.release();
    }

    /// Waits up to `timeout` (real time) for a call to block.
    pub fn wait_blocked(&self, timeout: Duration) -> bool {
        self.inner.gate.wait_entered(timeout)
    }

    /// Number of calls so far.
    pub fn call_count(&self) -> u32 {
        lock(&self.inner.state).calls
    }

    /// The device passed to each call, in order.
    pub fn devices(&self) -> Vec<HidDeviceInfo> {
        lock(&self.inner.state).devices.clone()
    }

    /// The timeout passed to each call, in order.
    pub fn timeouts(&self) -> Vec<Duration> {
        lock(&self.inner.state).timeouts.clone()
    }
}

impl HidCalibrationMonitor for FakeCalibrationMonitor {
    fn wait_for_completion(
        &self,
        device: &HidDeviceInfo,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<SteeringCalibrationObservation, HidError> {
        let (behavior, hook) = {
            let mut state = lock(&self.inner.state);
            state.calls += 1;
            state.devices.push(device.clone());
            state.timeouts.push(timeout);
            let behavior = state
                .script
                .pop_front()
                .unwrap_or_else(|| state.default.clone());
            (behavior, state.on_success.clone())
        };

        if cancel.is_cancelled() {
            return Err(HidError::Cancelled);
        }
        let observation = match behavior {
            CalibrationBehavior::Succeed(observation) => observation,
            CalibrationBehavior::Fail(error) => return Err(error),
            CalibrationBehavior::Block => {
                if !self.inner.gate.pass(&|| cancel.is_cancelled()) {
                    return Err(HidError::Cancelled);
                }
                DEFAULT_OBSERVATION
            }
        };
        if let Some(hook) = hook {
            hook();
        }
        Ok(observation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::devices;
    use logicontrol_protocol::WheelModel;
    use std::sync::atomic::{AtomicU32, Ordering};

    const LONG: Duration = Duration::from_secs(10);

    fn device() -> HidDeviceInfo {
        devices::compatibility(WheelModel::DrivingForceGT, "w")
    }

    #[test]
    fn succeeding_records_calls() {
        let monitor = FakeCalibrationMonitor::succeeding();
        let result = monitor.wait_for_completion(&device(), LONG, &CancelToken::new());
        assert_eq!(result, Ok(DEFAULT_OBSERVATION));
        assert_eq!(monitor.call_count(), 1);
        assert_eq!(monitor.devices(), vec![device()]);
        assert_eq!(monitor.timeouts(), vec![LONG]);
    }

    #[test]
    fn failing_and_scripted_behaviours() {
        let monitor = FakeCalibrationMonitor::failing(HidError::NotConnected);
        let observation = SteeringCalibrationObservation {
            sample_count: 9,
            minimum: 1,
            maximum: 2,
            last: 3,
        };
        monitor.push(CalibrationBehavior::Succeed(observation));
        let cancel = CancelToken::new();
        assert_eq!(
            monitor.wait_for_completion(&device(), LONG, &cancel),
            Ok(observation)
        );
        assert_eq!(
            monitor.wait_for_completion(&device(), LONG, &cancel),
            Err(HidError::NotConnected)
        );
        monitor.set_default(CalibrationBehavior::Succeed(DEFAULT_OBSERVATION));
        assert!(
            monitor
                .wait_for_completion(&device(), LONG, &cancel)
                .is_ok()
        );
    }

    #[test]
    fn on_success_hook_runs_only_on_success() {
        let monitor = FakeCalibrationMonitor::timeout_then_success();
        let count = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&count);
        monitor.set_on_success(move || {
            seen.fetch_add(1, Ordering::SeqCst);
        });
        let cancel = CancelToken::new();
        let _ = monitor.wait_for_completion(&device(), LONG, &cancel);
        assert_eq!(count.load(Ordering::SeqCst), 0);
        let _ = monitor.wait_for_completion(&device(), LONG, &cancel);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn blocking_waits_for_release() {
        let monitor = FakeCalibrationMonitor::blocking();
        let remote = monitor.clone();
        let thread = std::thread::spawn(move || {
            remote.wait_for_completion(&device(), LONG, &CancelToken::new())
        });
        assert!(monitor.wait_blocked(LONG));
        monitor.release();
        assert_eq!(thread.join().unwrap(), Ok(DEFAULT_OBSERVATION));
    }

    #[test]
    fn blocking_is_cancellable() {
        let monitor = FakeCalibrationMonitor::blocking();
        let cancel = CancelToken::new();
        let remote = monitor.clone();
        let token = cancel.clone();
        let thread =
            std::thread::spawn(move || remote.wait_for_completion(&device(), LONG, &token));
        assert!(monitor.wait_blocked(LONG));
        cancel.cancel();
        assert_eq!(thread.join().unwrap(), Err(HidError::Cancelled));
    }

    #[test]
    fn already_cancelled_token_returns_cancelled() {
        let monitor = FakeCalibrationMonitor::succeeding();
        let cancel = CancelToken::new();
        cancel.cancel();
        assert_eq!(
            monitor.wait_for_completion(&device(), LONG, &cancel),
            Err(HidError::Cancelled)
        );
        assert_eq!(monitor.call_count(), 1);
    }
}
