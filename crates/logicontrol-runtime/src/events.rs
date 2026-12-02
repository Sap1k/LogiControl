// SPDX-License-Identifier: GPL-3.0-or-later

//! Events the runtime reports to its host, and the bounded queue that carries them.

use crate::sink::OutputId;
use logicontrol_common::{ignore_poison, lock};
use logicontrol_engine::CoordinatorEvent;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Something the host must know about. Produced on the runtime thread.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum RuntimeEvent {
    /// The mixer decided something the host must act on.
    Coordinator(CoordinatorEvent),
    /// The attached output sink faulted. The runtime has already detached it,
    /// called [`logicontrol_engine::Mixer::stop_all`] and stopped publishing to
    /// it. The host should run its device-removal handling (for example
    /// `Coordinator::device_removed` through `invoke`) and drop the sink.
    OutputFaulted { output: OutputId },
    /// The mixer asked for a steering range the attached wheel's protocol
    /// cannot encode. Nothing was sent; the range is not retried until it changes.
    UnsupportedRange { degrees: i32 },
    /// The runtime thread could not join the MMCSS "Games" task (reported
    /// once). It keeps running at its normal elevated priority.
    PriorityUnavailable { detail: String },
    /// The runtime thread failed internally (a panic). It attempted a StopAll
    /// through the attached sink and has stopped; every later call fails with
    /// [`crate::RuntimeError::Faulted`].
    RuntimeFaulted { reason: String },
    /// The runtime thread stopped after a normal shutdown.
    Stopped,
}

impl RuntimeEvent {
    /// Fault and lifecycle events are never dropped by the queue.
    pub fn is_critical(&self) -> bool {
        matches!(
            self,
            Self::OutputFaulted { .. } | Self::RuntimeFaulted { .. } | Self::Stopped
        )
    }
}

/// Default capacity of the host event queue.
pub const DEFAULT_EVENT_CAPACITY: usize = 1_024;

/// A bounded multi-producer queue of [`RuntimeEvent`]s.
///
/// Overflow policy: the runtime never blocks on a slow consumer. When the
/// queue is full, the oldest *non-critical* event is discarded and counted
/// ([`EventReceiver::dropped`]). Critical events ([`RuntimeEvent::is_critical`])
/// are never discarded; they are rare (at most one per attached sink plus one
/// per runtime), so the queue can exceed its capacity only by that many.
#[derive(Debug)]
pub(crate) struct EventQueue {
    events: Mutex<VecDeque<RuntimeEvent>>,
    changed: Condvar,
    capacity: usize,
    dropped: AtomicU64,
}

/// Appends `event` to `events`, keeping at most `capacity` events unless the
/// overflow is critical: when full, the oldest non-critical event is
/// discarded; if every queued event is critical, a non-critical `event` is
/// discarded instead and a critical one is appended anyway. Returns whether
/// an event was discarded.
pub(crate) fn push_bounded(
    events: &mut VecDeque<RuntimeEvent>,
    capacity: usize,
    event: RuntimeEvent,
) -> bool {
    if events.len() >= capacity {
        if let Some(index) = events.iter().position(|e| !e.is_critical()) {
            events.remove(index);
            events.push_back(event);
            return true;
        }
        if !event.is_critical() {
            return true;
        }
    }
    events.push_back(event);
    false
}

impl EventQueue {
    pub(crate) fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            events: Mutex::new(VecDeque::with_capacity(capacity + 8)),
            changed: Condvar::new(),
            capacity,
            dropped: AtomicU64::new(0),
        }
    }

    pub(crate) fn push(&self, event: RuntimeEvent) {
        let mut events = lock(&self.events);
        if push_bounded(&mut events, self.capacity, event) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.changed.notify_all();
    }

    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// The host's end of the runtime's event queue. Clones share one queue: an
/// event is received by exactly one of them, so use a single consumer.
#[derive(Clone, Debug)]
pub struct EventReceiver {
    queue: Arc<EventQueue>,
}

impl EventReceiver {
    pub(crate) fn new(queue: Arc<EventQueue>) -> Self {
        Self { queue }
    }

    /// The oldest pending event, without blocking.
    pub fn try_recv(&self) -> Option<RuntimeEvent> {
        lock(&self.queue.events).pop_front()
    }

    /// Waits up to `timeout` for an event.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<RuntimeEvent> {
        let events = lock(&self.queue.events);
        let (mut events, _) = ignore_poison(self.queue.changed.wait_timeout_while(
            events,
            timeout,
            |events| events.is_empty(),
        ));
        events.pop_front()
    }

    /// Waits up to `timeout` for the first event that satisfies `predicate`,
    /// discarding the events before it. Returns `None` on timeout.
    pub fn recv_matching(
        &self,
        timeout: Duration,
        mut predicate: impl FnMut(&RuntimeEvent) -> bool,
    ) -> Option<RuntimeEvent> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let event = self.recv_timeout(remaining)?;
            if predicate(&event) {
                return Some(event);
            }
        }
    }

    /// Removes and returns every pending event.
    pub fn drain(&self) -> Vec<RuntimeEvent> {
        lock(&self.queue.events).drain(..).collect()
    }

    /// Events discarded so far because the queue was full.
    pub fn dropped(&self) -> u64 {
        self.queue.dropped()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(degrees: i32) -> RuntimeEvent {
        RuntimeEvent::UnsupportedRange { degrees }
    }

    #[test]
    fn full_queue_drops_oldest_non_critical_event() {
        let queue = Arc::new(EventQueue::new(3));
        let receiver = EventReceiver::new(Arc::clone(&queue));
        queue.push(RuntimeEvent::OutputFaulted {
            output: OutputId(7),
        });
        queue.push(range(1));
        queue.push(range(2));
        queue.push(range(3));
        assert_eq!(receiver.dropped(), 1);
        assert_eq!(
            receiver.drain(),
            vec![
                RuntimeEvent::OutputFaulted {
                    output: OutputId(7)
                },
                range(2),
                range(3)
            ]
        );
    }

    #[test]
    fn critical_events_are_never_dropped() {
        let queue = Arc::new(EventQueue::new(1));
        let receiver = EventReceiver::new(Arc::clone(&queue));
        queue.push(RuntimeEvent::Stopped);
        queue.push(range(1));
        queue.push(RuntimeEvent::RuntimeFaulted { reason: "x".into() });
        assert_eq!(receiver.dropped(), 1);
        assert_eq!(receiver.try_recv(), Some(RuntimeEvent::Stopped));
        assert_eq!(
            receiver.recv_timeout(Duration::ZERO),
            Some(RuntimeEvent::RuntimeFaulted { reason: "x".into() })
        );
        assert_eq!(receiver.try_recv(), None);
    }
}
