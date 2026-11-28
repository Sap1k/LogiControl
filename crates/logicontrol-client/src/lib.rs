// SPDX-License-Identifier: GPL-3.0-or-later

//! Typed control-plane client for the LogiControl broker.
//!
//! - [`api`]: the frozen [`ControlApi`] trait and [`ClientError`].
//! - The named-pipe implementation is added next to it.

pub mod api;

pub use api::*;
