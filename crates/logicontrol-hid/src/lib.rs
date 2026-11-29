// SPDX-License-Identifier: GPL-3.0-or-later

//! HID device access for LogiControl through Microsoft's inbox HID stack.
//!
//! - [`api`]: the frozen trait contract.
//! - [`guard`]: the `LOGICONTROL_FORBID_HID` hardware guard every real entry point checks first.
//! - [`calibration`]: the steering calibration tracker and its blocking wait loop.
//! - [`report`]: output report framing.
//! - [`input`]: pure input-report parsing on top of HIDP capability descriptions.
//! - [`devprop`]: pure decoding of devnode property buffers.
//! - [`error`]: the Win32 error to [`HidError`] mapping.
//! - `win32` (feature `win32`): the real implementation. Only the broker binary enables it.
//! - `testing` (feature `testing`): scripted fakes for tests.

pub mod api;
pub mod calibration;
pub mod devprop;
pub mod error;
pub mod guard;
pub mod input;
pub mod report;

#[cfg(feature = "testing")]
pub mod testing;

#[cfg(all(feature = "win32", windows))]
pub mod win32;

pub use api::*;
