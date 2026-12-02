// SPDX-License-Identifier: GPL-3.0-or-later

//! Frozen engine contract: what the 500 Hz runtime needs from a mixer.
//!
//! The engine never reads a clock. Every time-dependent call takes `now`.
//! Items may be added here, but existing signatures must not change.

use logicontrol_common::{Micros, SessionId};
use logicontrol_protocol::{ConditionParameters, FirmwareSlotOperation, RuntimeSettings};

/// What happens to a firmware condition slot.
///
/// The parameters of `Start` and `Update` are already scaled by direction,
/// effect gain, game gain, master gain and the per-class gain; the output
/// stage encodes them without further scaling.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum ConditionChange {
    /// Start the slot with these parameters.
    Start(ConditionParameters),
    /// Replace the parameters of the running slot.
    Update(ConditionParameters),
    /// Stop the slot.
    Stop,
}

impl ConditionChange {
    /// The firmware slot operation this change is sent as.
    pub fn operation(&self) -> FirmwareSlotOperation {
        match self {
            Self::Start(_) => FirmwareSlotOperation::Start,
            Self::Update(_) => FirmwareSlotOperation::Update,
            Self::Stop => FirmwareSlotOperation::Stop,
        }
    }

    /// The parameters of a `Start` or `Update`; `None` for `Stop`.
    pub fn parameters(&self) -> Option<ConditionParameters> {
        match self {
            Self::Start(parameters) | Self::Update(parameters) => Some(*parameters),
            Self::Stop => None,
        }
    }
}

/// A change to one of the wheel's three firmware condition slots (wire slots 1..=3).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct ConditionSlotChange {
    pub change: ConditionChange,
    /// Zero-based condition slot index, `0..3`. The firmware slot is `slot + 1`.
    pub slot: u8,
    /// Handle of the effect that owns the slot.
    pub handle: u32,
}

/// The mixer's output for one tick.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
pub struct MixerSnapshot {
    pub timestamp: Micros,
    /// Sum of all software-mixed effects after gains, clamped to `-10_000..=10_000`.
    /// Sent to firmware slot 0 as a constant force.
    ///
    /// Sign convention: a positive force turns the wheel to the right
    /// (clockwise, towards higher steering-axis values) and a negative force
    /// turns it to the left; established from a hardware observation on
    /// 2026-11-29.
    pub software_force: i32,
    pub active_effect_count: u32,
    /// Bit `n` set means condition slot `n` is occupied.
    pub condition_slot_mask: u8,
    /// Largest unclamped magnitude seen by the engine that produced this snapshot.
    /// For the coordinator this and the two counters below come from the current
    /// owner's engine and are zero while the wheel is unowned, Emergency Stop is
    /// latched, or the force test is running.
    pub unclamped_peak: i64,
    pub clipped_ticks: u64,
    pub rendered_ticks: u64,
}

/// Something the coordinator decided that the host must act on outside the mix loop.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub enum CoordinatorEvent {
    /// The wheel's owner changed. `None` means the wheel is unowned again.
    OwnerChanged {
        session: Option<SessionId>,
        executable_path: Option<String>,
    },
    /// The owner's heartbeat lease expired; its effects were reset.
    LeaseExpired { session: SessionId },
    /// The force test ended for a reason other than an explicit stop request.
    ForceTestEnded,
    /// Emergency Stop latched or was reset.
    EmergencyStopChanged { latched: bool },
    /// The coordinator applied settings chosen by its `SettingsPolicy` while the
    /// wheel's ownership changed (profile on claim, default on release). They are
    /// already in effect; the host may persist them or update the UI.
    ProfileSettingsApplied { settings: RuntimeSettings },
}

/// The interface the 500 Hz runtime drives. Implemented by the session coordinator.
pub trait Mixer: Send {
    /// Advances playback to `now` and returns the software-mixed force.
    fn render(&mut self, now: Micros) -> MixerSnapshot;

    /// Pops the next pending firmware condition change, oldest first.
    fn pop_condition_change(&mut self) -> Option<ConditionSlotChange>;

    /// Returns true once after anything requested a firmware StopAll. The runtime
    /// then publishes the StopAll report as an ordered barrier.
    fn take_stop_all_barrier(&mut self) -> bool;

    /// Stops every effect of every session and requests a StopAll barrier.
    fn stop_all(&mut self);

    fn runtime_settings(&self) -> RuntimeSettings;

    /// True while output must be forced to zero (Emergency Stop latched).
    fn is_output_inhibited(&self) -> bool;

    /// False when nothing needs periodic rendering; the runtime then sleeps until a command arrives.
    fn has_active_effects(&self) -> bool;

    /// Moves pending [`CoordinatorEvent`]s into `out`, oldest first.
    fn drain_events(&mut self, out: &mut Vec<CoordinatorEvent>);

    /// Feeds the wheel's raw steering position observed at `now` to the range
    /// lock (soft stop). `raw_position` is on the `0..=16_383` scale (see
    /// [`MAXIMUM_RAW_STEERING_POSITION`](crate::MAXIMUM_RAW_STEERING_POSITION));
    /// out-of-range values are ignored. The default does nothing. The
    /// coordinator ignores positions while its range lock is disabled (the
    /// default); see `Coordinator::set_range_lock_enabled`.
    fn observe_steering_position(&mut self, now: Micros, raw_position: i32) {
        let _ = (now, raw_position);
    }

    /// The steering position is no longer known (input reader stopped,
    /// device detached): forgets it, releasing an engaged range lock. The
    /// default does nothing.
    fn clear_steering_position(&mut self) {}
}
