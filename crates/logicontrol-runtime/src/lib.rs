// SPDX-License-Identifier: GPL-3.0-or-later

//! The 500 Hz effect runtime: a sans-IO tick core, its thread driver, and the coalescing HID output pump.
//!
//! - [`RuntimeCore`]: one legacy loop iteration per [`RuntimeCore::step`], on
//!   explicit time. All output policy (range, autocenter, Emergency Stop,
//!   StopAll barriers) lives here.
//! - [`start`] / [`RuntimeHandle`]: the dedicated runtime thread. Other threads
//!   touch the mixer only through [`RuntimeHandle::invoke`].
//! - [`OutputSink`]: what the runtime publishes to; [`HidOutputPump`] is the
//!   production sink over a [`logicontrol_hid::HidTransport`].
//! - [`Win32TickTimer`]: the production tick timer, over
//!   `logicontrol_common::MonotonicClock`; tests use `ManualClock` and
//!   [`ManualTimer`].
//!
//! # Protocol for the device and service layers
//!
//! Attach: open the transport, initialise the wheel, create a
//! [`HidOutputPump`], then [`RuntimeHandle::attach_output`] with the wheel's
//! protocol. When that returns, the range and autocenter barriers are queued
//! on the pump; publish the final autocenter barrier with
//! [`HidOutputPump::publish_barrier_and_wait`] if the wheel must be confirmed ready.
//!
//! Detach: `invoke(|c, _| c.device_removed())`, then
//! [`RuntimeHandle::detach_output`], then wait for the returned StopAll ticket
//! and drop the pump.
//!
//! Steering (soft stop): the wheel's input reader calls
//! [`SteeringInput::publish`] on a handle from [`RuntimeHandle::steering_input`]
//! for every input report and [`SteeringInput::clear`] when it stops or the
//! device detaches.
//!
//! Faults: watch [`RuntimeHandle::events`]. [`RuntimeEvent::OutputFaulted`]
//! means the runtime already detached the faulted output and stopped the
//! mixer; run device-removal handling and drop the pump. After
//! [`RuntimeEvent::RuntimeFaulted`] every call fails with
//! [`RuntimeError::Faulted`]; the device layer still owns its pump and should
//! drop it (which writes a final StopAll).

mod core;
mod driver;
mod events;
mod platform;
mod pump;
mod sink;
mod steering;
pub mod telemetry;
#[cfg(feature = "testing")]
pub mod testing;
mod timer;

pub use crate::core::{
    AttachError, CORE_EVENT_CAPACITY, Command, Completion, DEADLINE_GUARD, DetachedOutput,
    FREQUENCY_HZ, PERIOD, RuntimeCore, StepKind, StepReport,
};
pub use crate::driver::{
    DEFAULT_SHUTDOWN_FLUSH_TIMEOUT, DrainOutcome, FAIL_SAFE_FLUSH_TIMEOUT, RUNTIME_THREAD_NAME,
    RuntimeError, RuntimeHandle, RuntimeOptions, ShutdownOutcome, start, start_default,
};
pub use crate::events::{DEFAULT_EVENT_CAPACITY, EventReceiver, RuntimeEvent};
pub use crate::platform::Win32TickTimer;
pub use crate::pump::{
    DEFAULT_QUEUE_CAPACITY, DEFAULT_WRITE_TIMEOUT, HidOutputPump, MAX_FORCE, MAX_QUEUE_CAPACITY,
    MAX_WRITE_TIMEOUT, OutputFault, OutputFaultReason, PumpOptions, PumpStartError,
    WRITER_THREAD_NAME,
};
pub use crate::sink::{
    BarrierTicket, FaultWaker, FlushError, NullSink, OutputId, OutputSink, encode_condition_change,
    is_slot_zero_reset,
};
pub use crate::steering::{STEERING_WAKE_INTERVAL, SteeringInput};
pub use crate::telemetry::{OutputTelemetry, RuntimeTelemetry};
#[cfg(feature = "testing")]
pub use crate::testing::{ManualTimer, ManualTimerControl};
pub use crate::timer::{TickTimer, TimerWaker, WaitOutcome};
