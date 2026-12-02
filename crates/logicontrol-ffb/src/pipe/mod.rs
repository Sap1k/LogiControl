// SPDX-License-Identifier: GPL-3.0-or-later

//! The real [`ProviderBackend`]: an IPC v2 client on the broker's provider
//! pipe (`docs/ipc-v2.md`), built on [`logicontrol_ipc::ClientConnection`].
//!
//! # States
//!
//! ```text
//!            connect_and_bind ok                 transport error, timeout,
//!   Idle ───────────────────────────► Bound ──── protocol fault, heartbeat
//!    ▲  │                              │  ▲      failure (reaped on the next
//!    │  │ connect/bind failed          │  │      call) ──► Idle
//!    │  ▼                              │  │
//!   Backoff { retry_at } ──────────────┘  │  close(): Goodbye ──► Idle
//!    (calls before retry_at fail with     │
//!     SessionLost without any I/O)        │
//!                                         │
//!   Incompatible  ◄── VersionMismatch (Hello, any reply, or a response header
//!   (terminal)        of another major) or a pipe not owned by this user
//! ```
//!
//! "Connecting" is not a stored state: it happens synchronously inside
//! [`ProviderBackend::connect_and_bind`] (at most a 50 ms pipe wait plus two
//! 250 ms exchanges) and ends in `Bound`, `Backoff` or `Incompatible`.
//!
//! # Heartbeat
//!
//! While `Bound`, one thread sends `Heartbeat` whenever no other request was
//! sent for [`PipeBackendConfig::heartbeat_interval`]. It is spawned by the
//! first successful bind (never at DLL load or in `create()`), shares the
//! connection with the calling thread through one mutex (so exactly one
//! request is in flight at a time and request IDs stay strictly increasing),
//! and never touches the COM driver's lock. A failed heartbeat drops the
//! connection exactly like a failed call; the next DirectInput call sees
//! `is_connected() == false` and reconnects.
//!
//! The thread is a [`logicontrol_common::Worker`]. Stopping it (on `close`,
//! on any disconnect, and in `Drop`) cancels it, which wakes it at once
//! unless it is inside a request (bounded by the request deadline), waits at
//! most twice the request deadline for its body to finish, and then joins
//! it. A thread that does not finish in time is detached and the session's
//! connection is not touched again; see `Heartbeat::stop` for why the join
//! is preceded by a bounded wait.
//!
//! # Unload safety
//!
//! `DllCanUnloadNow` returns `S_OK` only when no COM object is alive. An
//! effect-driver object decrements that count in its `Drop`, after
//! `DriverCore::shutdown` has closed and dropped this backend, and closing
//! joins the heartbeat thread. A joined thread has terminated, so no code of
//! this DLL can run on it once `DllCanUnloadNow` can report `S_OK`. (The
//! detached case only arises when the thread was terminated by process exit
//! or is stuck far beyond its request deadline.)
//!
//! # Modules
//!
//! - `config`: [`Endpoint`], [`PipeBackendConfig`], [`PipeBackendFactory`]
//!   and the Hello this provider sends.
//! - `channel`: the connection one session shares with its heartbeat.
//! - `heartbeat`: the heartbeat thread.
//! - `effects`: the game's effect handles and their broker handles.

mod channel;
mod config;
mod effects;
mod heartbeat;

pub use config::{Endpoint, PipeBackendConfig, PipeBackendFactory, hello_request};

use crate::backend::ProviderBackend;
use channel::{ChannelState, Failure, Shared};
use effects::{EffectMap, HandleAllocator};
use heartbeat::Heartbeat;
use logicontrol_common::{Micros, lock};
use logicontrol_ipc::{ClientConnection, ConnectError, NameError, PipeName, ProtocolFault};
use logicontrol_protocol::ipc::frame::HeaderError;
use logicontrol_protocol::ipc::limits::{
    CONNECT_NEGATIVE_CACHE_MS, CONNECT_WAIT_MS, HEARTBEAT_MS, PROVIDER_REQUEST_DEADLINE_MS,
};
use logicontrol_protocol::ipc::provider::{
    EffectRequest, ProviderRequest, ProviderResponse, StartEffectRequest,
};
use logicontrol_protocol::ipc::{ResultCode, StartFlags};
use logicontrol_protocol::model::{
    EffectDefinition, EffectPlaybackState, EffectUpdateMask, ProviderDeviceCommand,
    ProviderDeviceState,
};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// Deadline of one provider request (IPC v2: 250 ms).
pub const REQUEST_DEADLINE: Duration = Duration::from_millis(PROVIDER_REQUEST_DEADLINE_MS as u64);
/// How long a connect waits for a free pipe instance (IPC v2: 50 ms). A
/// missing pipe fails at once.
pub const CONNECT_WAIT: Duration = Duration::from_millis(CONNECT_WAIT_MS as u64);
/// How long a failed connect is remembered (IPC v2: 1 s).
pub const NEGATIVE_CACHE: Micros = Micros::from_millis(CONNECT_NEGATIVE_CACHE_MS as i64);
/// Heartbeat interval while bound (IPC v2: 100 ms; the broker's lease is 350 ms).
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(HEARTBEAT_MS as u64);
/// Deadline of the best-effort Goodbye sent by `close()`.
pub const GOODBYE_DEADLINE: Duration = Duration::from_millis(50);
/// Name of the heartbeat thread (visible in debuggers and to the loader test).
pub const HEARTBEAT_THREAD_NAME: &str = "logicontrol-ffb-heartbeat";

/// Why a backend stopped talking to the broker for good.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Incompatibility {
    /// The broker speaks another protocol major version. Every call returns
    /// `VersionMismatch` (`DIERR_INPUTLOST`).
    VersionMismatch,
    /// The pipe is owned by another account (squatted). Every call returns
    /// `SessionLost` (`DIERR_INPUTLOST`).
    ServerNotOwnedByUser,
}

impl Incompatibility {
    /// The result every call returns in this state.
    pub const fn result(self) -> ResultCode {
        match self {
            Self::VersionMismatch => ResultCode::VersionMismatch,
            Self::ServerNotOwnedByUser => ResultCode::SessionLost,
        }
    }
}

/// A snapshot of a backend's connection state, for tests and diagnostics.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum LinkState {
    /// Not connected; the next call connects.
    Disconnected,
    /// A connect failed; calls fail with `SessionLost` without I/O until
    /// `retry_at` on the backend's clock.
    BackingOff { retry_at: Micros },
    /// Hello and BindDevice succeeded and the connection has not failed.
    Connected,
    /// Terminal: see [`Incompatibility`].
    Incompatible(Incompatibility),
}

/// One bound broker session.
struct Session {
    shared: Arc<Shared>,
    heartbeat: Option<Heartbeat>,
    /// The effects downloaded on this connection. A new session starts
    /// empty, so every game handle from an earlier one is unknown.
    effects: EffectMap,
}

impl Session {
    fn is_open(&self) -> bool {
        self.shared.is_open()
    }

    /// Stops the heartbeat, sends Goodbye if `goodbye` and the connection is
    /// still open, and drops the connection. Returns whether the broker
    /// reported another major version on this connection.
    fn end(mut self, goodbye: bool) -> bool {
        let stopped = self.heartbeat.as_mut().is_none_or(Heartbeat::stop);
        let incompatible = self.shared.state() == ChannelState::Incompatible;
        if !stopped {
            // The detached heartbeat may own the channel mutex forever.
            return incompatible;
        }
        let connection = {
            let mut channel = lock(&self.shared.channel);
            let connection = channel.connection.take();
            self.shared
                .disconnect_locked(&mut channel, ChannelState::Closed);
            connection
        };
        if let Some(connection) = connection
            && goodbye
        {
            connection.close(GOODBYE_DEADLINE);
        }
        incompatible
    }
}

enum Link {
    Idle,
    Backoff { retry_at: Micros },
    Bound(Session),
    Incompatible(Incompatibility),
}

/// The IPC v2 provider-pipe client behind one COM driver object. See the
/// module documentation for its states and the heartbeat.
///
/// # Effect handles
///
/// The handle the game holds is this backend's own, never the broker's: a
/// counter issues 1, 2, 3, ... for the lifetime of the backend (one COM
/// object), and each session maps the handles issued on it to the broker's
/// handles, translating on every call.
///
/// A reconnect opens a new broker session, which owns none of the earlier
/// effects and numbers its handles independently, so the map starts empty.
/// Every handle from an earlier session is then unknown: operations naming
/// it fail with `NotFound` (`DIERR_NOTDOWNLOADED`) without anything being
/// sent, and because game handles never repeat, a stale handle can never
/// alias an effect downloaded later, whatever numbers the broker reuses.
///
/// An update (`UpsertEffect` with a non-zero handle) of an unknown handle is
/// `NotFound` as well, never a silent re-create: in the DirectInput driver
/// contract a non-zero `*pdwEffect` names an effect the driver already
/// holds, the legacy provider forwarded it to a broker that answered
/// `NotFound` for unknown handles, and DirectInput itself downloads again
/// with a zero handle after an unload.
pub struct PipeBackend {
    config: PipeBackendConfig,
    pipe: Option<PipeName>,
    link: Link,
    handles: HandleAllocator,
}

impl fmt::Debug for PipeBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipeBackend")
            .field("config", &self.config)
            .field("state", &self.state())
            .finish()
    }
}

impl PipeBackend {
    /// A disconnected backend. Performs no I/O and starts no thread.
    pub fn new(config: PipeBackendConfig) -> Self {
        Self {
            config,
            pipe: None,
            link: Link::Idle,
            handles: HandleAllocator::new(),
        }
    }

    /// The current state (a dropped connection shows as `Disconnected` or
    /// `Incompatible` only after the next call has reaped it).
    pub fn state(&self) -> LinkState {
        match &self.link {
            Link::Idle => LinkState::Disconnected,
            Link::Backoff { retry_at } => LinkState::BackingOff {
                retry_at: *retry_at,
            },
            Link::Bound(session) => match session.shared.state() {
                ChannelState::Open => LinkState::Connected,
                ChannelState::Closed => LinkState::Disconnected,
                ChannelState::Incompatible => {
                    LinkState::Incompatible(Incompatibility::VersionMismatch)
                }
            },
            Link::Incompatible(kind) => LinkState::Incompatible(*kind),
        }
    }

    fn now(&self) -> Micros {
        self.config.clock.now()
    }

    /// Ends a session whose connection has failed, joining its heartbeat.
    fn reap(&mut self) {
        if matches!(&self.link, Link::Bound(session) if !session.is_open()) {
            let Link::Bound(session) = std::mem::replace(&mut self.link, Link::Idle) else {
                return;
            };
            if session.end(false) {
                self.link = Link::Incompatible(Incompatibility::VersionMismatch);
            }
        }
    }

    fn back_off(&mut self, code: ResultCode) -> ResultCode {
        self.link = Link::Backoff {
            retry_at: self.now().saturating_add(NEGATIVE_CACHE),
        };
        code
    }

    fn incompatible(&mut self, kind: Incompatibility) -> ResultCode {
        self.link = Link::Incompatible(kind);
        kind.result()
    }

    fn pipe_name(&mut self) -> Result<PipeName, NameError> {
        if let Some(name) = &self.pipe {
            return Ok(name.clone());
        }
        let name = self.config.endpoint.resolve()?;
        self.pipe = Some(name.clone());
        Ok(name)
    }

    /// Connect, Hello and BindDevice. On failure `self.link` is already updated.
    fn open(&mut self, device_path: &str) -> Result<Session, ResultCode> {
        let bind = ProviderRequest::BindDevice {
            path: device_path.to_owned(),
        };
        if bind.encode().is_err() {
            // The driver never passes such a path; refuse without I/O.
            return Err(ResultCode::InvalidArgument);
        }
        let Ok(name) = self.pipe_name() else {
            return Err(self.back_off(ResultCode::SessionLost));
        };
        let deadline = self.config.request_deadline;
        let connection = match ClientConnection::connect_with_deadline(
            &name,
            &hello_request(),
            CONNECT_WAIT,
            deadline,
        ) {
            Ok((connection, _hello)) => connection,
            Err(ConnectError::VersionMismatch { .. })
            | Err(ConnectError::Protocol(ProtocolFault::Header(HeaderError::MajorMismatch {
                ..
            }))) => return Err(self.incompatible(Incompatibility::VersionMismatch)),
            Err(ConnectError::ServerNotOwnedByUser) => {
                return Err(self.incompatible(Incompatibility::ServerNotOwnedByUser));
            }
            Err(_) => return Err(self.back_off(ResultCode::SessionLost)),
        };
        let shared = Arc::new(Shared::new(connection, self.now(), deadline));
        match shared.request(&*self.config.clock, &bind) {
            Ok(_) => {}
            Err(Failure::Incompatible) => {
                return Err(self.incompatible(Incompatibility::VersionMismatch));
            }
            Err(Failure::Refused(code) | Failure::Lost(code)) => {
                shared.disconnect_locked(&mut lock(&shared.channel), ChannelState::Closed);
                return Err(self.back_off(code));
            }
        }
        // Without a heartbeat thread the session still works; the broker's
        // lease then stops output whenever the game is idle for 350 ms.
        let heartbeat = Heartbeat::start(
            Arc::clone(&shared),
            Arc::clone(&self.config.clock),
            self.config.heartbeat_interval,
        )
        .ok();
        Ok(Session {
            shared,
            heartbeat,
            effects: EffectMap::default(),
        })
    }

    /// The bound session, or the error a call must return when there is none.
    fn session(&mut self) -> Result<&mut Session, ResultCode> {
        self.reap();
        match &mut self.link {
            Link::Bound(session) => Ok(session),
            Link::Incompatible(kind) => Err(kind.result()),
            Link::Idle | Link::Backoff { .. } => Err(ResultCode::SessionLost),
        }
    }

    /// The broker's handle for the game's `handle` in the current session,
    /// or `NotFound` (nothing is sent) when the session does not know it.
    fn broker_handle(&mut self, handle: u32) -> Result<u32, ResultCode> {
        self.session()?
            .effects
            .broker_handle(handle)
            .ok_or(ResultCode::NotFound)
    }

    /// The current session's effects, if it is still bound.
    fn effects(&mut self) -> Option<&mut EffectMap> {
        match &mut self.link {
            Link::Bound(session) => Some(&mut session.effects),
            _ => None,
        }
    }

    /// Sends one request on the bound session.
    fn call(&mut self, request: &ProviderRequest) -> Result<ProviderResponse, ResultCode> {
        let clock = Arc::clone(&self.config.clock);
        let session = self.session()?;
        match session.shared.request(&*clock, request) {
            Ok(response) => Ok(response),
            Err(Failure::Refused(code)) => Err(code),
            Err(Failure::Lost(code)) => {
                self.reap();
                Err(code)
            }
            Err(Failure::Incompatible) => {
                self.reap();
                Err(ResultCode::VersionMismatch)
            }
        }
    }

    fn call_unit(&mut self, request: &ProviderRequest) -> Result<(), ResultCode> {
        self.call(request).map(|_| ())
    }
}

impl ProviderBackend for PipeBackend {
    fn is_connected(&self) -> bool {
        matches!(&self.link, Link::Bound(session) if session.is_open())
    }

    fn connect_and_bind(&mut self, device_path: &str) -> Result<(), ResultCode> {
        self.reap();
        match &self.link {
            Link::Bound(_) => return Ok(()),
            Link::Incompatible(kind) => return Err(kind.result()),
            Link::Backoff { retry_at } if self.now() < *retry_at => {
                return Err(ResultCode::SessionLost);
            }
            Link::Idle | Link::Backoff { .. } => {}
        }
        let session = self.open(device_path)?;
        self.link = Link::Bound(session);
        Ok(())
    }

    fn validate_effect(
        &mut self,
        handle: u32,
        mask: EffectUpdateMask,
        definition: &EffectDefinition,
    ) -> Result<(), ResultCode> {
        let broker = if handle == 0 {
            0
        } else {
            self.broker_handle(handle)?
        };
        let request = EffectRequest::new(broker, mask, definition.clone());
        self.call_unit(&ProviderRequest::ValidateEffect(request))
    }

    fn upsert_effect(
        &mut self,
        handle: u32,
        mask: EffectUpdateMask,
        definition: &EffectDefinition,
    ) -> Result<u32, ResultCode> {
        if handle != 0 {
            // Update of an effect this session holds.
            let broker = self.broker_handle(handle)?;
            let request = EffectRequest::new(broker, mask, definition.clone());
            let response = self.call(&ProviderRequest::UpsertEffect(request))?;
            let ProviderResponse::UpsertEffect { handle: assigned } = response else {
                return Err(ResultCode::InternalError);
            };
            if assigned == 0 {
                return Err(ResultCode::InternalError);
            }
            if assigned != broker
                && let Some(effects) = self.effects()
            {
                effects.remap(handle, assigned);
            }
            return Ok(handle);
        }
        // Create. Refuse before sending when no game handle could be issued
        // for the result, so the broker is never left with an unreachable effect.
        if self.session()?.effects.is_full() || self.handles.is_exhausted() {
            return Err(ResultCode::DeviceFull);
        }
        let request = EffectRequest::new(0, mask, definition.clone());
        let response = self.call(&ProviderRequest::UpsertEffect(request))?;
        let ProviderResponse::UpsertEffect { handle: broker } = response else {
            return Err(ResultCode::InternalError);
        };
        if broker == 0 {
            return Err(ResultCode::InternalError);
        }
        let Some(game) = self.handles.issue() else {
            return Err(ResultCode::DeviceFull);
        };
        // `call` succeeded, so the session is still bound.
        let Some(effects) = self.effects() else {
            return Err(ResultCode::SessionLost);
        };
        effects.insert(game, broker);
        Ok(game.get())
    }

    fn start_effect(
        &mut self,
        handle: u32,
        iterations: u32,
        flags: StartFlags,
    ) -> Result<(), ResultCode> {
        let broker = self.broker_handle(handle)?;
        self.call_unit(&ProviderRequest::StartEffect(StartEffectRequest {
            handle: broker,
            iterations,
            flags: flags.bits(),
        }))
    }

    fn stop_effect(&mut self, handle: u32) -> Result<(), ResultCode> {
        let broker = self.broker_handle(handle)?;
        self.call_unit(&ProviderRequest::StopEffect { handle: broker })
    }

    fn destroy_effect(&mut self, handle: u32) -> Result<(), ResultCode> {
        let broker = self.broker_handle(handle)?;
        let result = self.call_unit(&ProviderRequest::DestroyEffect { handle: broker });
        // Gone from the broker either way (destroyed, or unknown to it).
        if matches!(result, Ok(()) | Err(ResultCode::NotFound))
            && let Some(effects) = self.effects()
        {
            effects.remove(handle);
        }
        result
    }

    fn effect_status(&mut self, handle: u32) -> Result<EffectPlaybackState, ResultCode> {
        let broker = self.broker_handle(handle)?;
        match self.call(&ProviderRequest::QueryEffectStatus { handle: broker })? {
            ProviderResponse::QueryEffectStatus { state } => Ok(state),
            _ => Err(ResultCode::InternalError),
        }
    }

    fn set_gain(&mut self, gain: u32) -> Result<(), ResultCode> {
        self.call_unit(&ProviderRequest::SetGain { gain })
    }

    fn device_command(&mut self, command: ProviderDeviceCommand) -> Result<(), ResultCode> {
        self.call_unit(&ProviderRequest::device_command(command))
    }

    fn device_state(&mut self) -> Result<ProviderDeviceState, ResultCode> {
        match self.call(&ProviderRequest::QueryDeviceState)? {
            ProviderResponse::QueryDeviceState(state) => Ok(state),
            _ => Err(ResultCode::InternalError),
        }
    }

    fn close(&mut self) {
        // The negative cache and an incompatibility survive close().
        if matches!(self.link, Link::Bound(_)) {
            let Link::Bound(session) = std::mem::replace(&mut self.link, Link::Idle) else {
                return;
            };
            if session.end(true) {
                self.link = Link::Incompatible(Incompatibility::VersionMismatch);
            }
        }
    }
}

impl Drop for PipeBackend {
    /// Same as [`ProviderBackend::close`]: the heartbeat is joined before the
    /// backend's memory (and possibly the DLL) goes away.
    fn drop(&mut self) {
        self.close();
    }
}
