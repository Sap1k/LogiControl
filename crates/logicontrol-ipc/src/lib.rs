// SPDX-License-Identifier: GPL-3.0-or-later

//! IPC v2 transport: frame I/O over current-user-only named pipes. See `docs/ipc-v2.md`.
//!
//! Blocking and thread-based; no async runtime.
//!
//! - [`PipeName`] / [`InstanceName`]: `\\.\pipe\LogiControl.v2.{UserSID}[.{instance}].{role}`.
//! - Server: [`Listener::bind_first`] (single-instance guard, explicit DACL,
//!   remote clients rejected), [`Listener::accept`], [`ServerConnection`]
//!   (bounded frame reads with receiver rules 1 to 5 answered automatically),
//!   and [`ServerSession`], the uniform handler skeleton (Hello first within
//!   the deadline, three protocol errors then close).
//! - Client: [`ClientConnection`], safe inside a game process: no threads, no
//!   global state, every wait bounded, poisoned after any failure.
//! - Feature `testing`: [`testing::ScriptedServer`], [`testing::RawClient`] and
//!   [`testing::unique_instance`] for tests in this and other crates.
//!
//! # Server handler loop
//!
//! ```no_run
//! use logicontrol_common::CancelToken;
//! use logicontrol_ipc::{HelloAccept, Listener, PipeName, ServerSession, SessionConfig};
//! use logicontrol_protocol::ipc::{Role, opcode};
//! use std::num::NonZeroU64;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let name = PipeName::from_env(Role::Control)?;
//! let mut listener = Listener::bind_first(&name)?; // BindError::AlreadyRunning -> exit 3
//! let shutdown = CancelToken::new();
//! while let Ok(connection) = listener.accept(&shutdown) {
//!     // Keep `connection.canceller()` to stop this handler on shutdown.
//!     std::thread::spawn(move || {
//!         let mut session = ServerSession::new(connection, SessionConfig::default());
//!         let admitted = session.handshake(|_hello| {
//!             Ok(HelloAccept {
//!                 session_id: NonZeroU64::MIN,
//!                 broker_version: 0,
//!                 capabilities: 0,
//!             })
//!         });
//!         if admitted.is_err() {
//!             return; // already answered; dropping closes
//!         }
//!         while let Ok(request) = session.next_request() {
//!             let goodbye = request.header.opcode == opcode::GOODBYE;
//!             // Decode (rule 6 -> session.reply_malformed), dispatch, then:
//!             if session.reply(&request.header, &[]).is_err() || goodbye {
//!                 break;
//!             }
//!         }
//!         // Session ended: release everything this session owned.
//!     });
//! }
//! # Ok(())
//! # }
//! ```

mod client;
mod io;
mod name;
mod security;
mod server;
mod session;
mod sid;
mod win;

#[cfg(feature = "testing")]
pub mod testing;

pub use client::{
    ClientConnection, ConnectError, ProtocolFault, RequestError, Response, default_hello_deadline,
    pipe_exists,
};
pub use name::{INSTANCE_ENV_VAR, InstanceName, NameError, PIPE_BASE_NAME, PipeName};
pub use security::{AceReport, SecurityReport, pipe_sddl};
pub use server::{
    ACCEPT_POLL_INTERVAL, AcceptError, BindError, ConnectionCanceller, DEFAULT_IO_TIMEOUT, Frame,
    Listener, ReadError, ServerConnection, Violation, WriteError, buffer_size, max_instances,
    process_image_path,
};
pub use session::{HelloAccept, HelloRefusal, ServerSession, SessionConfig, SessionEnd};
pub use sid::{UserSid, owner_is_current_user};
