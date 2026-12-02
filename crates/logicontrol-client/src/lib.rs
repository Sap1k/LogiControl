// SPDX-License-Identifier: GPL-3.0-or-later

//! Typed control-plane client for the LogiControl broker.
//!
//! - [`api`]: the frozen [`ControlApi`] trait and [`ClientError`].
//! - [`pipe`]: [`PipeControlClient`], the named-pipe implementation, and the
//!   helpers the UI and CLI need ([`control_pipe_exists`], [`control_hello`]).

pub mod api;
pub mod pipe;

pub use api::*;
pub use pipe::{
    DEFAULT_CONNECT_WAIT, DEFAULT_REQUEST_DEADLINE, GOODBYE_DEADLINE, PipeControlClient,
    SHORT_REQUEST_DEADLINE, control_hello, control_pipe_exists,
};
