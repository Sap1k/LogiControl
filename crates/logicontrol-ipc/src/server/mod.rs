// SPDX-License-Identifier: GPL-3.0-or-later

//! Server side: the secure listener and one accepted connection.
//!
//! - `listener`: [`Listener`], the per-role pipe sizing and the accept state
//!   machine over one listening pipe instance.
//! - `cancel`: the pipe handle shared with [`ConnectionCanceller`].
//! - `connection`: [`ServerConnection`], bounded frame I/O and the client
//!   process lookup.
//! - `error`: why binding, accepting, reading or writing failed.

mod cancel;
mod connection;
mod error;
mod listener;

pub use cancel::ConnectionCanceller;
pub(crate) use connection::DEFAULT_IO_TIMEOUT;
pub use connection::{Frame, ServerConnection};
pub use error::{AcceptError, BindError, ReadError, Violation, WriteError};
pub use listener::Listener;
