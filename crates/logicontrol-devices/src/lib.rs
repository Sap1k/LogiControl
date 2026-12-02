// SPDX-License-Identifier: GPL-3.0-or-later

//! Device lifecycle as a sans-IO state machine plus a thin thread driver. Depends on neither the runtime nor the store.
//!
//! - [`DeviceMachine`] decides which physical wheel is used, switches it from
//!   its compatibility presentation to its native one, and handles attach,
//!   removal, faults and recovery. It takes `now` and events and returns actions.
//! - [`DeviceManagerHandle`] runs the machine on its own threads with the
//!   real HID traits and is what the service uses.
//! - `InlineDriver` (feature `testing`) runs the machine on the caller's
//!   thread on manual time, for deterministic tests.
//! - [`OutputLink`] and [`WheelConfigResolver`] are the consumer-defined
//!   traits the service implements.
//!
//! Safety rules enforced here: a model is only identified through the
//! catalog's revision matchers, so an unknown `C294` revision never becomes a
//! candidate and is never opened; mode switches use only
//! `HidTransport::set_output_report` with reports framed to the exact output
//! report length; a mode switch is never sent twice for one attempt; at most
//! one HID operation is in flight; the old wheel is detached (StopAll last)
//! before another is attached.

#![forbid(unsafe_code)]

pub mod correlation;
mod driver;
mod executor;
#[cfg(feature = "testing")]
mod inline;
pub mod link;
pub mod machine;
pub mod options;
mod router;
pub mod snapshot;

pub use driver::{DeviceManagerConfig, DeviceManagerHandle, SelectError};
pub use executor::{HidBackend, ready_barrier};
#[cfg(feature = "testing")]
pub use inline::InlineDriver;
pub use link::{
    AttachId, DetachRequest, LinkAttachment, LinkError, OutputLink, OutputState,
    WheelConfigResolution, WheelConfigResolver, WheelIdentityRequest,
};
pub use machine::{
    DeviceAction, DeviceEvent, DeviceMachine, OpId, OperationError, ReplyId, ReplyOutcome,
    SelectResult, SettingsOrigin, SwitchReport, TimerId,
};
pub use options::DeviceOptions;
pub use snapshot::{DeviceSnapshot, DeviceStatus, WheelCandidate};
