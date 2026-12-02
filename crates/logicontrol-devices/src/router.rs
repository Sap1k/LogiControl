// SPDX-License-Identifier: GPL-3.0-or-later

//! What every driver of a [`DeviceMachine`](crate::DeviceMachine) does with
//! the machine's actions: arm and fire timers, apply settings through the
//! output link, and tell the link about readiness before a snapshot that
//! shows it is published. What is left (answers, publication, operations)
//! is the driver's own.

use crate::link::OutputLink;
use crate::machine::{DeviceAction, OpId, ReplyId, ReplyOutcome, TimerId};
use crate::snapshot::DeviceSnapshot;
use logicontrol_common::{DiagnosticSink, Micros, Severity};
use logicontrol_protocol::ipc::ResultCode;
use std::collections::BTreeMap;
use std::sync::Arc;

/// An action the driver itself must carry out.
pub(crate) enum Routed {
    /// Deliver the answer to a request.
    Reply {
        reply: ReplyId,
        outcome: ReplyOutcome,
    },
    /// Publish the machine's snapshot (the link already knows its readiness).
    Publish,
    /// The machine has shut down.
    Exit,
    /// Cancel the operation.
    Cancel(OpId),
    /// Execute the operation action.
    Start(OpId, Box<DeviceAction>),
}

/// The driver-independent part of executing the machine's actions.
pub(crate) struct Router {
    link: Arc<dyn OutputLink>,
    diagnostics: Arc<dyn DiagnosticSink>,
    timers: BTreeMap<TimerId, Micros>,
    /// The readiness last reported to the link.
    last_ready: bool,
}

impl Router {
    pub(crate) fn new(link: Arc<dyn OutputLink>, diagnostics: Arc<dyn DiagnosticSink>) -> Self {
        Self {
            link,
            diagnostics,
            timers: BTreeMap::new(),
            last_ready: false,
        }
    }

    /// Carries out `action` as far as every driver does; `snapshot` is the
    /// machine's current one. Returns what the driver must do itself.
    pub(crate) fn route(
        &mut self,
        action: DeviceAction,
        snapshot: &DeviceSnapshot,
    ) -> Option<Routed> {
        match action {
            DeviceAction::Schedule { timer, at } => {
                self.timers.insert(timer, at);
                None
            }
            DeviceAction::CancelTimer { timer } => {
                self.timers.remove(&timer);
                None
            }
            DeviceAction::CancelOperation { op } => Some(Routed::Cancel(op)),
            DeviceAction::ApplySettings { settings, reply } => {
                let outcome = self.link.apply_settings(&settings).map_err(|error| {
                    self.diagnostics.record(
                        Severity::Warning,
                        "wheel-lifecycle",
                        format!("runtime settings were not applied: {error}"),
                    );
                    ResultCode::Timeout
                });
                Some(Routed::Reply {
                    reply,
                    outcome: ReplyOutcome::Settings(outcome),
                })
            }
            DeviceAction::Reply { reply, outcome } => Some(Routed::Reply { reply, outcome }),
            DeviceAction::Publish => {
                // The link learns about readiness before anyone can observe it
                // in the snapshot (and so before any reply that follows).
                if snapshot.ready != self.last_ready {
                    self.last_ready = snapshot.ready;
                    self.link.device_ready_changed(snapshot.ready);
                }
                Some(Routed::Publish)
            }
            DeviceAction::Exit => Some(Routed::Exit),
            operation => operation
                .operation()
                .map(|op| Routed::Start(op, Box::new(operation))),
        }
    }

    /// The armed timers and their due times.
    #[cfg(feature = "testing")]
    pub(crate) fn timers(&self) -> &BTreeMap<TimerId, Micros> {
        &self.timers
    }

    /// The earliest due time of an armed timer.
    pub(crate) fn next_due(&self) -> Option<Micros> {
        self.timers.values().min().copied()
    }

    /// Disarms and returns the earliest timer due at or before `limit`
    /// (ties in timer order), with its due time.
    pub(crate) fn take_due(&mut self, limit: Micros) -> Option<(TimerId, Micros)> {
        let (timer, at) = self
            .timers
            .iter()
            .filter(|(_, at)| **at <= limit)
            .min_by_key(|(id, at)| (**at, **id))
            .map(|(id, at)| (*id, *at))?;
        self.timers.remove(&timer);
        Some((timer, at))
    }
}
