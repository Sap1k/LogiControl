// SPDX-License-Identifier: GPL-3.0-or-later

//! Test helpers for this and other crates: a recording [`OutputSink`].
//! (The manual timer lives in [`crate::timer`].)

use crate::sink::{BarrierTicket, FaultWaker, FlushError, OutputId, OutputSink};
use logicontrol_engine::ConditionSlotChange;
use logicontrol_protocol::LogitechCommand;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// One publication seen by a [`RecordingSink`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum SinkRecord {
    Force(i32),
    Condition(ConditionSlotChange),
    Barrier(LogitechCommand),
}

/// Records every publication in order. Barrier waits succeed immediately
/// unless the sink has been faulted with [`set_faulted`](Self::set_faulted).
#[derive(Debug)]
pub struct RecordingSink {
    id: OutputId,
    records: Mutex<Vec<SinkRecord>>,
    faulted: AtomicBool,
    waker: Mutex<Option<FaultWakerDebug>>,
    tickets: Mutex<u64>,
}

struct FaultWakerDebug(FaultWaker);

impl std::fmt::Debug for FaultWakerDebug {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FaultWaker")
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl RecordingSink {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            id: OutputId::next(),
            records: Mutex::new(Vec::new()),
            faulted: AtomicBool::new(false),
            waker: Mutex::new(None),
            tickets: Mutex::new(0),
        })
    }

    /// Every publication, in order.
    pub fn records(&self) -> Vec<SinkRecord> {
        lock(&self.records).clone()
    }

    /// Removes and returns every publication.
    pub fn take(&self) -> Vec<SinkRecord> {
        std::mem::take(&mut *lock(&self.records))
    }

    /// The barrier commands only, in order.
    pub fn barriers(&self) -> Vec<LogitechCommand> {
        lock(&self.records)
            .iter()
            .filter_map(|record| match record {
                SinkRecord::Barrier(command) => Some(*command),
                _ => None,
            })
            .collect()
    }

    /// The published forces only, in order.
    pub fn forces(&self) -> Vec<i32> {
        lock(&self.records)
            .iter()
            .filter_map(|record| match record {
                SinkRecord::Force(force) => Some(*force),
                _ => None,
            })
            .collect()
    }

    /// Marks the sink faulted and runs its fault waker.
    pub fn set_faulted(&self) {
        self.faulted.store(true, Ordering::SeqCst);
        let waker = lock(&self.waker).as_ref().map(|w| Arc::clone(&w.0));
        if let Some(waker) = waker {
            waker();
        }
    }

    /// True while a fault waker is installed.
    pub fn has_fault_waker(&self) -> bool {
        lock(&self.waker).is_some()
    }
}

impl OutputSink for RecordingSink {
    fn id(&self) -> OutputId {
        self.id
    }

    fn publish_software_force(&self, force: i32) {
        lock(&self.records).push(SinkRecord::Force(force));
    }

    fn publish_condition_change(&self, change: &ConditionSlotChange) {
        lock(&self.records).push(SinkRecord::Condition(*change));
    }

    fn publish_barrier(&self, command: LogitechCommand) -> BarrierTicket {
        lock(&self.records).push(SinkRecord::Barrier(command));
        let mut tickets = lock(&self.tickets);
        *tickets += 1;
        BarrierTicket(*tickets)
    }

    fn wait_for_barrier(
        &self,
        _ticket: BarrierTicket,
        _timeout: Duration,
    ) -> Result<(), FlushError> {
        if self.is_faulted() {
            Err(FlushError::Faulted)
        } else {
            Ok(())
        }
    }

    fn is_faulted(&self) -> bool {
        self.faulted.load(Ordering::SeqCst)
    }

    fn set_fault_waker(&self, waker: Option<FaultWaker>) {
        // Install, then check, under the waker lock (see `set_faulted`), so a
        // concurrent fault cannot be missed.
        let call_now = {
            let mut slot = lock(&self.waker);
            *slot = waker.clone().map(FaultWakerDebug);
            waker.filter(|_| self.is_faulted())
        };
        if let Some(waker) = call_now {
            waker();
        }
    }
}
