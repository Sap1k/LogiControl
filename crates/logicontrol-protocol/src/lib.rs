// SPDX-License-Identifier: GPL-3.0-or-later

//! OS- and UI-independent LogiControl definitions.
//!
//! Frozen contract modules (written in Wave 0, extend-only afterwards):
//! - [`model`]: effect definitions, runtime settings, wheel and device enums.
//! - [`validate`]: trust-boundary validation shared by the provider DLL and the broker.
//! - [`ipc`]: IPC v2 constants, opcodes, result codes and error kinds.
//! - [`control`] (feature `control`): JSON control-plane records.
//!
//! Everything in this crate is deterministic and free of I/O.

#![forbid(unsafe_code)]

pub mod ipc;
pub mod model;
pub mod validate;

#[cfg(feature = "control")]
pub mod control;

pub use model::*;
