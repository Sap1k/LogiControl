// SPDX-License-Identifier: GPL-3.0-or-later

//! Pure force-feedback effect engine and session coordinator.
//!
//! No I/O, no clock, no threads: callers pass `now` and collect outputs.

#![forbid(unsafe_code)]

pub mod api;

pub use api::*;
