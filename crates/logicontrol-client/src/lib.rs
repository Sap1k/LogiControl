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
    BUILD_ID_ENV_VAR, DEFAULT_CONNECT_WAIT, DEFAULT_REQUEST_DEADLINE, GOODBYE_DEADLINE,
    PipeControlClient, SHORT_REQUEST_DEADLINE, client_build_id, client_version, control_hello,
    control_pipe_exists, parse_build_id,
};
