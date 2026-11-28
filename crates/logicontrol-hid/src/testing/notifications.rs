// SPDX-License-Identifier: GPL-3.0-or-later

use super::lock;
use crate::api::{HidDeviceChange, HidError, HidNotificationSource};
use std::collections::VecDeque;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

/// A [`HidNotificationSource`] that sends [`HidDeviceChange::RescanRequired`]
/// when the test calls [`trigger`](Self::trigger).
///
/// Dropping the guard returned by `subscribe` unsubscribes, exactly like the
/// real source. [`disconnect_all`](Self::disconnect_all) drops every sender,
/// so receivers observe a disconnected channel (the legacy
/// `CompletableNotifications.Complete()`).
///
/// ```
/// use logicontrol_hid::testing::FakeNotificationSource;
/// use logicontrol_hid::{HidDeviceChange, HidNotificationSource};
///
/// let source = FakeNotificationSource::new();
/// let (sender, receiver) = std::sync::mpsc::channel();
/// let guard = source.subscribe(sender).unwrap();
/// assert_eq!(source.trigger(), 1);
/// assert_eq!(receiver.try_recv(), Ok(HidDeviceChange::RescanRequired));
/// drop(guard);
/// assert_eq!(source.trigger(), 0);
/// ```
#[derive(Clone, Default, Debug)]
pub struct FakeNotificationSource {
    inner: Arc<Mutex<NotificationState>>,
}

#[derive(Default, Debug)]
struct NotificationState {
    subscribers: Vec<(u64, Sender<HidDeviceChange>)>,
    subscribe_errors: VecDeque<HidError>,
    next_id: u64,
    subscribe_calls: u64,
    triggers: u64,
}

impl FakeNotificationSource {
    /// A source with no subscribers.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sends `RescanRequired` to every active subscriber. Returns how many
    /// subscribers received it (disconnected receivers are pruned).
    pub fn trigger(&self) -> usize {
        let mut state = lock(&self.inner);
        state.triggers += 1;
        state
            .subscribers
            .retain(|(_, sender)| sender.send(HidDeviceChange::RescanRequired).is_ok());
        state.subscribers.len()
    }

    /// Makes the next `subscribe` call fail with `error`.
    pub fn fail_next_subscribe(&self, error: HidError) {
        lock(&self.inner).subscribe_errors.push_back(error);
    }

    /// Drops every subscriber's sender without unsubscribing their guards.
    pub fn disconnect_all(&self) {
        lock(&self.inner).subscribers.clear();
    }

    /// Number of subscribers whose guard is alive (and not disconnected).
    pub fn active_subscriptions(&self) -> usize {
        lock(&self.inner).subscribers.len()
    }

    /// Number of `subscribe` calls so far, including failed ones.
    pub fn subscribe_count(&self) -> u64 {
        lock(&self.inner).subscribe_calls
    }

    /// Number of `trigger` calls so far.
    pub fn trigger_count(&self) -> u64 {
        lock(&self.inner).triggers
    }
}

struct FakeSubscription {
    id: u64,
    inner: Arc<Mutex<NotificationState>>,
}

impl Drop for FakeSubscription {
    fn drop(&mut self) {
        lock(&self.inner)
            .subscribers
            .retain(|(id, _)| *id != self.id);
    }
}

impl HidNotificationSource for FakeNotificationSource {
    fn subscribe(&self, sender: Sender<HidDeviceChange>) -> Result<Box<dyn Send>, HidError> {
        let mut state = lock(&self.inner);
        state.subscribe_calls += 1;
        if let Some(error) = state.subscribe_errors.pop_front() {
            return Err(error);
        }
        state.next_id += 1;
        let id = state.next_id;
        state.subscribers.push((id, sender));
        Ok(Box::new(FakeSubscription {
            id,
            inner: Arc::clone(&self.inner),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{TryRecvError, channel};

    #[test]
    fn trigger_reaches_every_subscriber_and_guards_unsubscribe() {
        let source = FakeNotificationSource::new();
        let (a_tx, a_rx) = channel();
        let (b_tx, b_rx) = channel();
        let a = source.subscribe(a_tx).unwrap();
        let _b = source.subscribe(b_tx).unwrap();
        assert_eq!(source.active_subscriptions(), 2);
        assert_eq!(source.trigger(), 2);
        assert_eq!(a_rx.try_recv(), Ok(HidDeviceChange::RescanRequired));
        assert_eq!(b_rx.try_recv(), Ok(HidDeviceChange::RescanRequired));
        drop(a);
        assert_eq!(source.trigger(), 1);
        assert_eq!(a_rx.try_recv(), Err(TryRecvError::Disconnected));
        assert_eq!(b_rx.try_recv(), Ok(HidDeviceChange::RescanRequired));
        assert_eq!(source.trigger_count(), 2);
    }

    #[test]
    fn subscribe_errors_are_injected_once() {
        let source = FakeNotificationSource::new();
        source.fail_next_subscribe(HidError::Forbidden);
        assert!(matches!(
            source.subscribe(channel().0),
            Err(HidError::Forbidden)
        ));
        assert!(source.subscribe(channel().0).is_ok());
        assert_eq!(source.subscribe_count(), 2);
    }

    #[test]
    fn disconnect_all_closes_receivers_and_dropped_receivers_are_pruned() {
        let source = FakeNotificationSource::new();
        let (tx, rx) = channel();
        let _guard = source.subscribe(tx).unwrap();
        source.disconnect_all();
        assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected));

        let (tx, rx) = channel();
        let _guard = source.subscribe(tx).unwrap();
        drop(rx);
        assert_eq!(source.trigger(), 0);
        assert_eq!(source.active_subscriptions(), 0);
    }

    #[test]
    fn source_is_usable_across_threads() {
        let source = FakeNotificationSource::new();
        let (tx, rx) = channel();
        let _guard = source.subscribe(tx).unwrap();
        let remote = source.clone();
        std::thread::spawn(move || remote.trigger()).join().unwrap();
        assert_eq!(rx.recv(), Ok(HidDeviceChange::RescanRequired));
    }
}
