// SPDX-License-Identifier: GPL-3.0-or-later

//! The runtime's view of the output stage (port of `IForceFeedbackOutputSink`).

use crate::telemetry::OutputTelemetry;
use logicontrol_engine::{ConditionChange, ConditionSlotChange};
use logicontrol_protocol::{
    ClassicWheelProtocol, FirmwareSlot, FirmwareSlotOperation, LogitechCommand,
};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Identifies one output sink for the lifetime of the process. Never zero for a
/// sink created with [`OutputId::next`].
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
pub struct OutputId(pub u64);

impl OutputId {
    /// A fresh, process-unique identifier.
    pub fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

impl fmt::Display for OutputId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "output#{}", self.0)
    }
}

/// Position of an ordered report in a sink's FIFO. Tickets increase by one per
/// ordered publication; ticket `n` is written only after every ticket `< n`.
/// `BarrierTicket(0)` is "nothing to wait for".
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug, Default)]
pub struct BarrierTicket(pub u64);

/// Why waiting for an ordered report did not succeed.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub enum FlushError {
    /// The output stage faulted before the report was written; it never will be.
    Faulted,
    /// The output stage was shut down before the report was written.
    Closed,
    /// The report was still queued or in flight when the timeout elapsed.
    Timeout,
}

impl fmt::Display for FlushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Faulted => f.write_str("the output stage faulted before the report was written"),
            Self::Closed => {
                f.write_str("the output stage was closed before the report was written")
            }
            Self::Timeout => f.write_str("the report was not written before the timeout"),
        }
    }
}

impl std::error::Error for FlushError {}

/// Called (from any thread) when a sink becomes faulted.
pub type FaultWaker = Arc<dyn Fn() + Send + Sync>;

/// Where the runtime publishes its output.
///
/// Every method is called on the 500 Hz runtime thread and must be cheap,
/// non-blocking and allocation-free in steady state. Ordering contract:
///
/// - [`publish_software_force`](Self::publish_software_force) is *coalescing*:
///   only the latest value matters and older unwritten values may be dropped.
/// - [`publish_condition_change`](Self::publish_condition_change) and
///   [`publish_barrier`](Self::publish_barrier) are *ordered*: one FIFO, never
///   reordered relative to each other and never silently dropped (a sink that
///   cannot accept one must fault instead).
/// - A StopAll (`F3`) or slot-0 stop (`13`) barrier discards every software
///   force published before it: none of those may be written after it.
pub trait OutputSink: Send + Sync {
    /// This sink's identity (reported in [`crate::RuntimeEvent::OutputFaulted`]).
    fn id(&self) -> OutputId;

    /// Publishes the software-mixed force for firmware slot 0, `-10_000..=10_000`
    /// (implementations clamp again).
    fn publish_software_force(&self, force: i32);

    /// Publishes a firmware condition-slot change (ordered).
    fn publish_condition_change(&self, change: &ConditionSlotChange);

    /// Publishes an ordered command and returns its ticket.
    fn publish_barrier(&self, command: LogitechCommand) -> BarrierTicket;

    /// Blocks until the ordered report `ticket` has been written, the sink
    /// faults or closes, or `timeout` elapses. Must not be called on the runtime thread.
    fn wait_for_barrier(&self, ticket: BarrierTicket, timeout: Duration) -> Result<(), FlushError>;

    /// True once the sink has faulted; it accepts nothing afterwards.
    ///
    /// Contract the runtime relies on: this is already true when any other
    /// sign of the fault becomes observable (the fault waker running, or
    /// [`wait_for_barrier`](Self::wait_for_barrier) returning
    /// [`FlushError::Faulted`]). The runtime checks it after its fault waker
    /// woke it; reading false there would miss the fault while idle.
    fn is_faulted(&self) -> bool;

    /// Installs (or with `None` removes) the callback run when the sink faults.
    /// Called if the sink is already faulted. Used by the runtime to wake its
    /// thread; there is one slot per sink. Installation must not race with a
    /// concurrent fault: either the fault runs the new waker or this call does
    /// (running it twice is allowed; wakers are idempotent).
    fn set_fault_waker(&self, waker: Option<FaultWaker>) {
        let _ = waker;
    }

    /// The sink's counters, if it keeps any.
    fn telemetry(&self) -> Option<OutputTelemetry> {
        None
    }
}

/// Encodes a condition-slot change for `protocol` (legacy
/// `CoalescingHidOutputPump.PublishConditionChange`).
///
/// The change's zero-based `slot` maps to firmware slot `slot + 1`. A slot
/// outside `0..3` fails safe as a StopAll instead of throwing as the legacy
/// code did.
pub fn encode_condition_change(
    protocol: &ClassicWheelProtocol,
    change: &ConditionSlotChange,
) -> LogitechCommand {
    let firmware = change
        .slot
        .checked_add(1)
        .and_then(FirmwareSlot::new)
        .filter(|slot| *slot != FirmwareSlot::CONSTANT);
    let Some(slot) = firmware else {
        return protocol.stop_all();
    };
    match &change.change {
        ConditionChange::Start(parameters) => {
            protocol.condition(slot, FirmwareSlotOperation::Start, parameters)
        }
        ConditionChange::Update(parameters) => {
            protocol.condition(slot, FirmwareSlotOperation::Update, parameters)
        }
        ConditionChange::Stop => protocol.slot_stop(slot),
    }
}

/// True for the barriers that reset firmware slot 0: those whose command byte
/// is `protocol`'s StopAll (`F3`) or slot-0 stop (`13`) (legacy
/// `IsSlotZeroReset`, which also compared the command byte only).
pub fn is_slot_zero_reset(protocol: &ClassicWheelProtocol, command: &LogitechCommand) -> bool {
    let byte = command.0[0];
    byte == protocol.stop_all().0[0] || byte == protocol.slot_stop(FirmwareSlot::CONSTANT).0[0]
}

/// A sink that discards everything (legacy `NullForceFeedbackOutputSink`).
/// Every ticket counts as written immediately.
#[derive(Debug)]
pub struct NullSink {
    id: OutputId,
}

impl NullSink {
    pub fn new() -> Self {
        Self {
            id: OutputId::next(),
        }
    }
}

impl Default for NullSink {
    fn default() -> Self {
        Self::new()
    }
}

impl OutputSink for NullSink {
    fn id(&self) -> OutputId {
        self.id
    }

    fn publish_software_force(&self, _force: i32) {}

    fn publish_condition_change(&self, _change: &ConditionSlotChange) {}

    fn publish_barrier(&self, _command: LogitechCommand) -> BarrierTicket {
        BarrierTicket(0)
    }

    fn wait_for_barrier(
        &self,
        _ticket: BarrierTicket,
        _timeout: Duration,
    ) -> Result<(), FlushError> {
        Ok(())
    }

    fn is_faulted(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logicontrol_protocol::catalog::definition;
    use logicontrol_protocol::{ConditionKind, ConditionParameters, WheelModel};

    fn spring() -> ConditionParameters {
        ConditionParameters {
            kind: ConditionKind::Spring,
            offset: 0,
            positive_coefficient: 5_000,
            negative_coefficient: -5_000,
            positive_saturation: 10_000,
            negative_saturation: 10_000,
            dead_band: 0,
        }
    }

    #[test]
    fn condition_changes_map_to_firmware_slots_and_fail_safe() {
        let protocol = ClassicWheelProtocol::new(definition(WheelModel::DrivingForceGT));
        let change = |change, slot| ConditionSlotChange {
            change,
            slot,
            handle: 1,
        };
        let slot1 = FirmwareSlot::new(1).unwrap();
        assert_eq!(
            encode_condition_change(&protocol, &change(ConditionChange::Start(spring()), 0)),
            protocol.condition(slot1, FirmwareSlotOperation::Start, &spring())
        );
        assert_eq!(
            encode_condition_change(&protocol, &change(ConditionChange::Update(spring()), 2)).0[0],
            0x8C
        );
        assert_eq!(
            encode_condition_change(&protocol, &change(ConditionChange::Stop, 1)).0[0],
            0x43
        );
        assert_eq!(
            encode_condition_change(&protocol, &change(ConditionChange::Start(spring()), 3)),
            protocol.stop_all()
        );
        assert_eq!(
            encode_condition_change(&protocol, &change(ConditionChange::Stop, u8::MAX)),
            protocol.stop_all()
        );
    }

    #[test]
    fn slot_zero_resets_are_stop_all_and_slot_zero_stop() {
        let protocol = ClassicWheelProtocol::new(definition(WheelModel::G27));
        assert!(is_slot_zero_reset(&protocol, &protocol.stop_all()));
        assert!(is_slot_zero_reset(
            &protocol,
            &protocol.slot_stop(FirmwareSlot::CONSTANT)
        ));
        assert!(!is_slot_zero_reset(
            &protocol,
            &protocol.slot_stop(FirmwareSlot::new(1).unwrap())
        ));
        assert!(!is_slot_zero_reset(
            &protocol,
            &protocol.disable_autocenter()
        ));
        // The command byte alone decides, as in the legacy pump.
        assert_eq!(protocol.stop_all().0[0], 0xF3);
        assert_eq!(protocol.slot_stop(FirmwareSlot::CONSTANT).0[0], 0x13);
        assert!(is_slot_zero_reset(
            &protocol,
            &LogitechCommand([0xF3, 1, 2, 3, 4, 5, 6])
        ));
    }

    #[test]
    fn null_sink_ids_are_unique_and_waits_succeed() {
        let a = NullSink::new();
        let b = NullSink::default();
        assert_ne!(a.id(), b.id());
        let ticket = a.publish_barrier(LogitechCommand([0xF3, 0, 0, 0, 0, 0, 0]));
        assert_eq!(a.wait_for_barrier(ticket, Duration::ZERO), Ok(()));
        assert!(!a.is_faulted());
    }
}
