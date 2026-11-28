// SPDX-License-Identifier: GPL-3.0-or-later

//! HID device access for LogiControl through Microsoft's inbox HID stack.
//!
//! - [`api`]: the frozen trait contract.
//! - `win32` (feature `win32`): the real implementation. Only the broker binary enables it.
//! - `testing` (feature `testing`): scripted fakes for tests.

pub mod api;

pub use api::*;
