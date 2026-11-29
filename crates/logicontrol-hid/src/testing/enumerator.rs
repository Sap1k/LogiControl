// SPDX-License-Identifier: GPL-3.0-or-later

use super::gate::Gate;
use super::{lock, path_key};
use crate::api::{HidDeviceInfo, HidEnumerator, HidError};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// A scriptable [`HidEnumerator`].
///
/// Each call to `enumerate` first takes the next scripted result (pushed with
/// [`push_result`](Self::push_result), [`push_devices`](Self::push_devices) or
/// [`fail_next`](Self::fail_next)); when the script is empty it returns the
/// current device list. A call can be held at a [`Gate`] with
/// [`block_call`](Self::block_call); its result is computed after the gate
/// opens, so a test can change the device list while the call is blocked.
///
/// ```
/// use logicontrol_hid::testing::{FakeEnumerator, devices};
/// use logicontrol_hid::{HidEnumerator, HidError};
/// use logicontrol_protocol::WheelModel;
///
/// let compat = devices::compatibility(WheelModel::DrivingForceGT, "w");
/// let native = devices::native(WheelModel::DrivingForceGT, "w");
/// // Legacy `SequenceEnumerator`: each call advances, the last list repeats.
/// let fake = FakeEnumerator::with_sequence(vec![vec![compat.clone()], vec![], vec![native.clone()]]);
/// assert_eq!(fake.enumerate(), Ok(vec![compat]));
/// assert_eq!(fake.enumerate(), Ok(vec![]));
/// assert_eq!(fake.enumerate(), Ok(vec![native.clone()]));
/// // Scripted results queue behind earlier ones and then fall back to the list.
/// fake.fail_next(HidError::Io(5));
/// assert_eq!(fake.enumerate(), Err(HidError::Io(5)));
/// assert_eq!(fake.enumerate(), Ok(vec![native]));
/// assert_eq!(fake.call_count(), 5);
/// ```
#[derive(Clone, Default, Debug)]
pub struct FakeEnumerator {
    inner: Arc<Mutex<EnumeratorState>>,
}

#[derive(Default, Debug)]
struct EnumeratorState {
    devices: Vec<HidDeviceInfo>,
    script: VecDeque<Result<Vec<HidDeviceInfo>, HidError>>,
    gates: Vec<(u64, Gate)>,
    calls: u64,
}

impl FakeEnumerator {
    /// An enumerator that reports no devices.
    pub fn new() -> Self {
        Self::default()
    }

    /// An enumerator that reports `devices` on every call.
    pub fn with_devices(devices: Vec<HidDeviceInfo>) -> Self {
        let fake = Self::new();
        fake.set_devices(devices);
        fake
    }

    /// Returns each list once, in order, then repeats the last one (legacy
    /// `SequenceEnumerator`). An empty sequence reports no devices.
    pub fn with_sequence(mut lists: Vec<Vec<HidDeviceInfo>>) -> Self {
        let fake = Self::new();
        if let Some(last) = lists.pop() {
            for list in lists {
                fake.push_devices(list);
            }
            fake.set_devices(last);
        }
        fake
    }

    /// Replaces the device list returned once the script is exhausted.
    pub fn set_devices(&self, devices: Vec<HidDeviceInfo>) {
        lock(&self.inner).devices = devices;
    }

    /// Appends a device to the list.
    pub fn add_device(&self, device: HidDeviceInfo) {
        lock(&self.inner).devices.push(device);
    }

    /// Removes every device whose path matches `path` (case-insensitive).
    /// Returns `true` if any was removed.
    pub fn remove_device(&self, path: &str) -> bool {
        let key = path_key(path);
        let mut state = lock(&self.inner);
        let before = state.devices.len();
        state.devices.retain(|device| path_key(&device.path) != key);
        state.devices.len() != before
    }

    /// The current device list.
    pub fn devices(&self) -> Vec<HidDeviceInfo> {
        lock(&self.inner).devices.clone()
    }

    /// Queues one result for a future call.
    pub fn push_result(&self, result: Result<Vec<HidDeviceInfo>, HidError>) {
        lock(&self.inner).script.push_back(result);
    }

    /// Queues one successful result for a future call.
    pub fn push_devices(&self, devices: Vec<HidDeviceInfo>) {
        self.push_result(Ok(devices));
    }

    /// Queues one failure for a future call.
    pub fn fail_next(&self, error: HidError) {
        self.push_result(Err(error));
    }

    /// Number of scripted results not yet consumed.
    pub fn pending_results(&self) -> usize {
        lock(&self.inner).script.len()
    }

    /// Holds the `call`-th call (1-based, counting every call so far) at the
    /// returned gate until the test releases it.
    pub fn block_call(&self, call: u64) -> Gate {
        let gate = Gate::new();
        lock(&self.inner).gates.push((call, gate.clone()));
        gate
    }

    /// Number of `enumerate` calls so far (including blocked and failed ones).
    pub fn call_count(&self) -> u64 {
        lock(&self.inner).calls
    }
}

impl HidEnumerator for FakeEnumerator {
    fn enumerate(&self) -> Result<Vec<HidDeviceInfo>, HidError> {
        let gate = {
            let mut state = lock(&self.inner);
            state.calls += 1;
            let call = state.calls;
            state
                .gates
                .iter()
                .find(|(n, _)| *n == call)
                .map(|(_, gate)| gate.clone())
        };
        if let Some(gate) = gate {
            gate.pass(&|| false);
        }
        let mut state = lock(&self.inner);
        match state.script.pop_front() {
            Some(result) => result,
            None => Ok(state.devices.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::devices;
    use logicontrol_protocol::WheelModel;
    use std::time::Duration;

    #[test]
    fn mutable_list_and_call_count() {
        let fake = FakeEnumerator::new();
        assert_eq!(fake.enumerate(), Ok(vec![]));
        let device = devices::native(WheelModel::G25, "x");
        fake.add_device(device.clone());
        assert_eq!(fake.enumerate(), Ok(vec![device.clone()]));
        assert!(fake.remove_device(&device.path.to_uppercase()));
        assert!(!fake.remove_device(&device.path));
        assert_eq!(fake.enumerate(), Ok(vec![]));
        assert_eq!(fake.call_count(), 3);
    }

    #[test]
    fn scripted_results_take_precedence_and_errors_are_injected() {
        let a = devices::native(WheelModel::G27, "a");
        let fake = FakeEnumerator::with_devices(vec![a.clone()]);
        fake.push_devices(vec![]);
        fake.fail_next(HidError::Forbidden);
        assert_eq!(fake.pending_results(), 2);
        assert_eq!(fake.enumerate(), Ok(vec![]));
        assert_eq!(fake.enumerate(), Err(HidError::Forbidden));
        assert_eq!(fake.enumerate(), Ok(vec![a]));
        assert_eq!(fake.pending_results(), 0);
    }

    #[test]
    fn blocked_call_returns_the_list_current_at_release() {
        let a = devices::compatibility(WheelModel::DrivingForceGT, "a");
        let b = devices::native(WheelModel::DrivingForceGT, "a");
        let fake = FakeEnumerator::with_devices(vec![a.clone()]);
        let gate = fake.block_call(2);
        assert_eq!(fake.enumerate(), Ok(vec![a]));

        let worker = fake.clone();
        let thread = std::thread::spawn(move || worker.enumerate());
        assert!(gate.wait_entered(Duration::from_secs(10)));
        fake.set_devices(vec![b.clone()]);
        gate.release();
        assert_eq!(thread.join().unwrap(), Ok(vec![b]));
        assert_eq!(fake.call_count(), 2);
    }

    #[test]
    fn empty_sequence_reports_nothing() {
        let fake = FakeEnumerator::with_sequence(vec![]);
        assert_eq!(fake.enumerate(), Ok(vec![]));
    }
}
