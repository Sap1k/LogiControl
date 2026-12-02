// SPDX-License-Identifier: GPL-3.0-or-later

//! Pure force-feedback effect engine and session coordinator.
//!
//! No I/O, no clock, no threads: callers pass `now` and collect outputs.
//!
//! - [`EffectEngine`]: one provider session's effects.
//! - [`Coordinator`]: provider sessions, wheel ownership, leases, Emergency Stop,
//!   the force test and the range lock; implements [`Mixer`] for the 500 Hz
//!   runtime.
//!
//! Every fallible operation returns [`ResultCode`](logicontrol_protocol::ipc::ResultCode).
//! The render path (`render`, `pop_condition_change`, `take_stop_all_barrier`)
//! never allocates.

#![forbid(unsafe_code)]

mod api;
mod condition_queue;
mod coordinator;
mod engine;
mod range_lock;
mod sine_table;
mod timeline;

pub use api::{ConditionChange, ConditionSlotChange, CoordinatorEvent, Mixer, MixerSnapshot};
pub use coordinator::{Coordinator, FixedSettingsPolicy, GlobalStatus, SettingsPolicy, merge};
pub use engine::{CONDITION_SLOT_COUNT, EffectEngine};
pub use range_lock::{
    MAXIMUM_RAW_STEERING_POSITION, RANGE_LOCK_ENGAGE_HIGH, RANGE_LOCK_ENGAGE_LOW,
    RANGE_LOCK_RELEASE_HIGH, RANGE_LOCK_RELEASE_LOW, RangeLockState,
};
