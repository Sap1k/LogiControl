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
//! While `Bound`, one `std::thread` sends `Heartbeat` whenever no other request
//! was sent for [`PipeBackendConfig::heartbeat_interval`]. It is spawned by the
//! first successful bind (never at DLL load or in `create()`), shares the
//! connection with the calling thread through one mutex (so exactly one
//! request is in flight at a time and request IDs stay strictly increasing),
//! and never touches the COM driver's lock. A failed heartbeat drops the
//! connection exactly like a failed call; the next DirectInput call sees
//! `is_connected() == false` and reconnects.
//!
//! Stopping it (on `close`, on any disconnect, and in `Drop`) drops the stop
//! channel's sender, which wakes the thread at once unless it is inside a
//! request (bounded by the 250 ms request deadline), waits for the thread to
//! report that its body has finished, and then joins it. See
//! [`Heartbeat::stop`] for why the join is preceded by a bounded wait.
//!
//! # Unload safety
//!
//! `DllCanUnloadNow` returns `S_OK` only when no COM object is alive. An
//! effect-driver object decrements that count in its `Drop`, after
//! `DriverCore::shutdown` has closed and dropped this backend, and closing
//! joins the heartbeat thread. A joined thread has terminated, so no code of
//! this DLL can run on it once `DllCanUnloadNow` can report `S_OK`.

use crate::backend::{BackendFactory, ProviderBackend};
use crate::guard;
use logicontrol_common::{Clock, Micros};
use logicontrol_ipc::{
    ClientConnection, ConnectError, InstanceName, NameError, PipeName, ProtocolFault, RequestError,
    Response,
};
use logicontrol_protocol::ipc::frame::HeaderError;
use logicontrol_protocol::ipc::hello::{BUILD_ID_LEN, HelloRequest, pack_version};
use logicontrol_protocol::ipc::limits::{
    CONNECT_NEGATIVE_CACHE_MS, CONNECT_WAIT_MS, HEARTBEAT_MS, PROVIDER_REQUEST_DEADLINE_MS,
};
use logicontrol_protocol::ipc::provider::{
    EffectRequest, ProviderRequest, ProviderResponse, StartEffectRequest,
};
use logicontrol_protocol::ipc::{Arch, PROTOCOL_MINOR, ResultCode, Role};
use logicontrol_protocol::model::{
    EffectDefinition, EffectPlaybackState, EffectUpdateMask, ProviderDeviceCommand,
    ProviderDeviceState,
};
use logicontrol_protocol::validate::MAXIMUM_EFFECTS_PER_SESSION;
use std::fmt;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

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
/// Shortest heartbeat wait, so a clock that does not move cannot spin the thread.
const HEARTBEAT_MIN_WAIT: Duration = Duration::from_millis(1);
/// The heartbeat thread only waits and sends empty frames.
const HEARTBEAT_STACK_BYTES: usize = 64 * 1024;

const fn parse_u8(text: &str) -> u8 {
    match u8::from_str_radix(text, 10) {
        Ok(value) => value,
        Err(_) => 0,
    }
}

const fn parse_u16(text: &str) -> u16 {
    match u16::from_str_radix(text, 10) {
        Ok(value) => value,
        Err(_) => 0,
    }
}

/// This crate's version in Hello form (`major << 24 | minor << 16 | patch`).
pub const CLIENT_VERSION: u32 = pack_version(
    parse_u8(env!("CARGO_PKG_VERSION_MAJOR")),
    parse_u8(env!("CARGO_PKG_VERSION_MINOR")),
    parse_u16(env!("CARGO_PKG_VERSION_PATCH")),
);

const fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

const fn parse_build_id(text: Option<&str>) -> [u8; BUILD_ID_LEN] {
    let Some(text) = text else {
        return [0; BUILD_ID_LEN];
    };
    let bytes = text.as_bytes();
    if bytes.len() != 2 * BUILD_ID_LEN {
        return [0; BUILD_ID_LEN];
    }
    let mut out = [0u8; BUILD_ID_LEN];
    let mut index = 0;
    while index < BUILD_ID_LEN {
        match (hex_digit(bytes[2 * index]), hex_digit(bytes[2 * index + 1])) {
            (Some(high), Some(low)) => out[index] = (high << 4) | low,
            _ => return [0; BUILD_ID_LEN],
        }
        index += 1;
    }
    out
}

/// The git commit sent in Hello: the 40 hex digits of `LOGICONTROL_BUILD_ID`
/// at compile time, or zeros ("unknown") when it is not set or malformed.
pub const BUILD_ID: [u8; BUILD_ID_LEN] = parse_build_id(option_env!("LOGICONTROL_BUILD_ID"));

/// The Hello this provider sends: role provider, this build's architecture,
/// protocol 2.0, [`CLIENT_VERSION`] and [`BUILD_ID`].
pub const fn hello_request() -> HelloRequest {
    HelloRequest::new(
        Role::Provider,
        Arch::current(),
        PROTOCOL_MINOR,
        CLIENT_VERSION,
        BUILD_ID,
    )
}

/// The production monotonic clock: microseconds since the clock was created,
/// from [`std::time::Instant`].
#[derive(Copy, Clone, Debug)]
pub struct MonotonicClock {
    origin: Instant,
}

impl MonotonicClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for MonotonicClock {
    fn now(&self) -> Micros {
        Micros::from_duration(self.origin.elapsed())
    }
}

/// Which provider pipe to use.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Endpoint {
    /// The current user's provider pipe, in the test instance named by
    /// `LOGICONTROL_IPC_INSTANCE` if that is set. An invalid value is an error
    /// (the connect fails), never a fallback to the production pipe.
    Environment,
    /// The current user's provider pipe in this test instance.
    Instance(InstanceName),
}

impl Endpoint {
    fn resolve(&self) -> Result<PipeName, NameError> {
        match self {
            Self::Environment => PipeName::from_env(Role::Provider),
            Self::Instance(instance) => PipeName::for_current_user(Role::Provider, Some(instance)),
        }
    }
}

/// Everything a [`PipeBackend`] needs from outside.
#[derive(Clone)]
pub struct PipeBackendConfig {
    pub endpoint: Endpoint,
    /// Monotonic time for the negative cache and the heartbeat's idle check.
    pub clock: Arc<dyn Clock>,
    /// A heartbeat is sent when no request was sent for this long (real time
    /// for the wait, `clock` time for the idle check).
    pub heartbeat_interval: Duration,
    /// Deadline of the Hello exchange and of every request
    /// ([`REQUEST_DEADLINE`] in production). Stopping the heartbeat waits at
    /// most twice this long.
    pub request_deadline: Duration,
}

impl PipeBackendConfig {
    /// What the DLL uses: [`Endpoint::Environment`], a [`MonotonicClock`],
    /// [`HEARTBEAT_INTERVAL`] and [`REQUEST_DEADLINE`].
    pub fn production() -> Self {
        Self {
            endpoint: Endpoint::Environment,
            clock: Arc::new(MonotonicClock::new()),
            heartbeat_interval: HEARTBEAT_INTERVAL,
            request_deadline: REQUEST_DEADLINE,
        }
    }
}

impl fmt::Debug for PipeBackendConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipeBackendConfig")
            .field("endpoint", &self.endpoint)
            .field("heartbeat_interval", &self.heartbeat_interval)
            .field("request_deadline", &self.request_deadline)
            .finish_non_exhaustive()
    }
}

/// Creates one [`PipeBackend`] per COM driver object. Creating does nothing
/// but clone the configuration.
#[derive(Clone, Debug)]
pub struct PipeBackendFactory {
    config: PipeBackendConfig,
}

impl PipeBackendFactory {
    pub fn new(config: PipeBackendConfig) -> Self {
        Self { config }
    }
}

impl BackendFactory for PipeBackendFactory {
    fn create(&self) -> Box<dyn ProviderBackend> {
        Box::new(PipeBackend::new(self.config.clone()))
    }
}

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

/// How one exchange failed.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum Failure {
    /// The broker answered with a non-`Ok` status; the connection stays open.
    Refused(ResultCode),
    /// The connection is gone (transport error, timeout, protocol fault).
    Lost(ResultCode),
    /// The broker speaks another major version; the connection is gone.
    Incompatible,
}

/// The connection and the time of the last request, behind one mutex shared
/// by the calling thread and the heartbeat thread.
struct Channel {
    connection: Option<ClientConnection>,
    last_request: Micros,
}

struct Shared {
    channel: Mutex<Channel>,
    /// False once the connection was dropped. Read by `is_connected` without
    /// waiting for a request in flight.
    open: AtomicBool,
    /// Set (before `open` is cleared) when a reply showed another major version.
    incompatible: AtomicBool,
    /// Deadline of every request on this connection.
    deadline: Duration,
}

impl Shared {
    fn new(connection: ClientConnection, now: Micros, deadline: Duration) -> Self {
        Self {
            channel: Mutex::new(Channel {
                connection: Some(connection),
                last_request: now,
            }),
            open: AtomicBool::new(true),
            incompatible: AtomicBool::new(false),
            deadline,
        }
    }

    /// Poison-tolerant: a caught panic must not wedge the connection.
    fn lock(&self) -> MutexGuard<'_, Channel> {
        self.channel.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_open(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }

    /// Drops the connection (closing the pipe without Goodbye).
    fn disconnect_locked(&self, channel: &mut Channel, incompatible: bool) {
        if incompatible {
            self.incompatible.store(true, Ordering::SeqCst);
        }
        channel.connection = None;
        self.open.store(false, Ordering::SeqCst);
    }

    /// Encodes `request`, exchanges it and decodes the reply.
    fn request(
        &self,
        clock: &dyn Clock,
        request: &ProviderRequest,
    ) -> Result<ProviderResponse, Failure> {
        // Shape errors are caught before anything is sent; the driver's own
        // checks make them unreachable in practice.
        let (opcode, payload) = request
            .encode()
            .map_err(|_| Failure::Refused(ResultCode::InvalidArgument))?;
        let mut channel = self.lock();
        self.exchange_locked(&mut channel, clock, opcode, &payload)
    }

    /// One request/response on the locked channel. Any failure other than a
    /// broker refusal drops the connection.
    fn exchange_locked(
        &self,
        channel: &mut Channel,
        clock: &dyn Clock,
        opcode: u16,
        payload: &[u8],
    ) -> Result<ProviderResponse, Failure> {
        let now = clock.now();
        let Some(connection) = channel.connection.as_mut() else {
            return Err(Failure::Lost(ResultCode::SessionLost));
        };
        let result = connection.request(opcode, payload, self.deadline);
        channel.last_request = now;
        let failure = match result {
            Ok(Response {
                status: ResultCode::Ok,
                payload,
            }) => match ProviderResponse::decode(opcode, &payload) {
                Ok(response) => return Ok(response),
                // Wrong length, reserved bytes, an unknown device-state bit...
                Err(_) => Failure::Lost(ResultCode::SessionLost),
            },
            Ok(Response {
                status: ResultCode::VersionMismatch,
                ..
            }) => Failure::Incompatible,
            Ok(Response { status, .. }) => return Err(Failure::Refused(status)),
            // Nothing was sent and the connection is intact.
            Err(RequestError::PayloadTooLarge { .. }) => {
                return Err(Failure::Refused(ResultCode::InvalidArgument));
            }
            Err(RequestError::Protocol(ProtocolFault::Header(HeaderError::MajorMismatch {
                ..
            }))) => Failure::Incompatible,
            Err(RequestError::Timeout) => Failure::Lost(ResultCode::Timeout),
            Err(_) => Failure::Lost(ResultCode::SessionLost),
        };
        self.disconnect_locked(channel, failure == Failure::Incompatible);
        Err(failure)
    }
}

/// The heartbeat thread and the two channels that stop it and report its end.
struct Heartbeat {
    /// Dropping this wakes the thread and tells it to exit.
    stop: Option<mpsc::Sender<()>>,
    /// Disconnected when the thread's body has finished.
    done: mpsc::Receiver<()>,
    /// How long [`Self::stop`] waits for that: one request deadline (the
    /// thread may be inside a heartbeat) plus the same again for cancelling
    /// the request and scheduling.
    stop_wait: Duration,
    thread: Option<JoinHandle<()>>,
}

impl Heartbeat {
    fn start(
        shared: Arc<Shared>,
        clock: Arc<dyn Clock>,
        interval: Duration,
    ) -> std::io::Result<Self> {
        let stop_wait = shared.deadline.saturating_mul(2);
        let (stop, stop_signal) = mpsc::channel::<()>();
        let (done_signal, done) = mpsc::channel::<()>();
        let thread = std::thread::Builder::new()
            .name(HEARTBEAT_THREAD_NAME.to_owned())
            .stack_size(HEARTBEAT_STACK_BYTES)
            .spawn(move || {
                // Locals drop in reverse order: `done_signal` last, after
                // every other value this thread owns.
                let done_signal = done_signal;
                let shared = shared;
                let clock = clock;
                // No panic may unwind out of a thread of an in-process COM
                // server; a panicking heartbeat drops the connection instead
                // of leaving it open unattended.
                let finished = guard::value(false, || {
                    heartbeat_loop(&shared, &*clock, interval, &stop_signal);
                    true
                });
                if !finished {
                    let mut channel = shared.lock();
                    shared.disconnect_locked(&mut channel, false);
                }
                drop(stop_signal);
                drop(clock);
                drop(shared);
                drop(done_signal);
            })?;
        Ok(Self {
            stop: Some(stop),
            done,
            stop_wait,
            thread: Some(thread),
        })
    }

    /// Stops the thread and joins it. Returns `false` if the thread did not
    /// finish within `stop_wait`; it is then detached and the
    /// shared connection must not be locked again.
    ///
    /// Why not a bare `join`: when a process exits, Windows terminates every
    /// other thread before running `DLL_PROCESS_DETACH`, so a heartbeat thread
    /// can be gone without having run its epilogue, possibly while holding
    /// the channel mutex. If something then releases the driver during
    /// teardown, a bare `JoinHandle::join` would return (the thread handle is
    /// signalled) but std would panic because the thread never stored its
    /// result, and locking the channel afterwards could hang forever. Waiting
    /// for the "body finished" signal first, with a bound, keeps both paths
    /// finite. In normal operation (final `Release` on a game thread, not
    /// under the loader lock) the signal arrives within one request deadline
    /// and the join that follows returns as soon as the thread has exited.
    fn stop(&mut self) -> bool {
        drop(self.stop.take());
        let Some(thread) = self.thread.take() else {
            return true;
        };
        match self.done.recv_timeout(self.stop_wait) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                // The body has returned; only the thread's own exit remains.
                let _ = thread.join();
                true
            }
            Err(RecvTimeoutError::Timeout) => {
                // Terminated by process exit, or stuck far beyond its request
                // deadline. Detach rather than hang.
                drop(thread);
                false
            }
        }
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The heartbeat thread's body. Returns when stopped or when the connection
/// is gone.
fn heartbeat_loop(
    shared: &Shared,
    clock: &dyn Clock,
    interval: Duration,
    stop: &mpsc::Receiver<()>,
) {
    let interval_micros = Micros::from_duration(interval);
    loop {
        let wait = {
            let channel = shared.lock();
            if channel.connection.is_none() {
                return;
            }
            let idle = clock.now().saturating_since(channel.last_request);
            interval
                .saturating_sub(idle.to_duration())
                .max(HEARTBEAT_MIN_WAIT)
        };
        match stop.recv_timeout(wait) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
        }
        let mut channel = shared.lock();
        if channel.connection.is_none() {
            return;
        }
        // Every valid request renews the broker's lease: skip the heartbeat
        // when the calling thread sent something recently.
        if clock.now().saturating_since(channel.last_request) < interval_micros {
            continue;
        }
        match shared.exchange_locked(
            &mut channel,
            clock,
            ProviderRequest::Heartbeat.opcode(),
            &[],
        ) {
            Ok(_) => {}
            Err(Failure::Refused(_)) => {
                // A refused heartbeat means the broker no longer accepts this
                // session; treat it like a lost connection.
                shared.disconnect_locked(&mut channel, false);
                return;
            }
            Err(Failure::Lost(_) | Failure::Incompatible) => return,
        }
    }
}

/// Issues the effect handles the game sees: 1, 2, 3, ... for the lifetime
/// of one backend (one COM object), never 0 and never repeated.
#[derive(Debug)]
struct HandleAllocator {
    /// The next handle to issue; `None` once all `u32::MAX` handles are used.
    next: Option<NonZeroU32>,
}

impl HandleAllocator {
    const fn new() -> Self {
        Self {
            next: Some(NonZeroU32::MIN),
        }
    }

    fn is_exhausted(&self) -> bool {
        self.next.is_none()
    }

    fn issue(&mut self) -> Option<NonZeroU32> {
        let handle = self.next?;
        self.next = handle.checked_add(1);
        Some(handle)
    }
}

/// The effects of one broker session: the game's handle and the broker's
/// handle for each, at most [`MAXIMUM_EFFECTS_PER_SESSION`] entries.
#[derive(Debug, Default)]
struct EffectMap {
    entries: Vec<(NonZeroU32, u32)>,
}

impl EffectMap {
    fn broker_handle(&self, game: u32) -> Option<u32> {
        self.entries
            .iter()
            .find(|(g, _)| g.get() == game)
            .map(|&(_, broker)| broker)
    }

    fn is_full(&self) -> bool {
        self.entries.len() >= MAXIMUM_EFFECTS_PER_SESSION
    }

    /// Records a new effect. A broker handle already mapped (which a correct
    /// broker never returns twice) loses its old game handle, so one broker
    /// effect is never reachable through two game handles.
    fn insert(&mut self, game: NonZeroU32, broker: u32) {
        self.entries.retain(|&(_, b)| b != broker);
        self.entries.push((game, broker));
    }

    /// Points `game` at `broker` (after an update answered with another handle).
    fn remap(&mut self, game: u32, broker: u32) {
        self.entries
            .retain(|&(g, b)| g.get() == game || b != broker);
        if let Some(entry) = self.entries.iter_mut().find(|(g, _)| g.get() == game) {
            entry.1 = broker;
        }
    }

    fn remove(&mut self, game: u32) {
        self.entries.retain(|&(g, _)| g.get() != game);
    }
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
        let incompatible = self.shared.incompatible.load(Ordering::SeqCst);
        if !stopped {
            // The detached heartbeat may own the channel mutex forever.
            return incompatible;
        }
        let connection = {
            let mut channel = self.shared.lock();
            let connection = channel.connection.take();
            self.shared.disconnect_locked(&mut channel, false);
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
            Link::Bound(session) if session.is_open() => LinkState::Connected,
            Link::Bound(session) => {
                if session.shared.incompatible.load(Ordering::SeqCst) {
                    LinkState::Incompatible(Incompatibility::VersionMismatch)
                } else {
                    LinkState::Disconnected
                }
            }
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
                let mut channel = shared.lock();
                shared.disconnect_locked(&mut channel, false);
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

    fn start_effect(&mut self, handle: u32, iterations: u32, flags: u32) -> Result<(), ResultCode> {
        let broker = self.broker_handle(handle)?;
        self.call_unit(&ProviderRequest::StartEffect(StartEffectRequest {
            handle: broker,
            iterations,
            flags,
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

// The connection moves between the calling thread and the heartbeat thread.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Shared>();
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_id_parsing_accepts_only_40_hex_digits() {
        assert_eq!(parse_build_id(None), [0; BUILD_ID_LEN]);
        assert_eq!(parse_build_id(Some("abc")), [0; BUILD_ID_LEN]);
        let text = "00112233445566778899AABBCCDDEEFFa0b1c2d3";
        let parsed = parse_build_id(Some(text));
        assert_eq!(parsed[0], 0x00);
        assert_eq!(parsed[1], 0x11);
        assert_eq!(parsed[15], 0xFF);
        assert_eq!(parsed[19], 0xD3);
        assert_eq!(
            parse_build_id(Some("g0112233445566778899aabbccddeeffa0b1c2d3")),
            [0; BUILD_ID_LEN]
        );
    }

    #[test]
    fn client_version_is_the_crate_version() {
        let expected = pack_version(
            env!("CARGO_PKG_VERSION_MAJOR").parse().unwrap(),
            env!("CARGO_PKG_VERSION_MINOR").parse().unwrap(),
            env!("CARGO_PKG_VERSION_PATCH").parse().unwrap(),
        );
        assert_eq!(CLIENT_VERSION, expected);
        let hello = hello_request();
        assert_eq!(hello.role(), Some(Role::Provider));
        assert_eq!(hello.arch(), Some(Arch::current()));
        assert_eq!(hello.client_version, CLIENT_VERSION);
    }

    #[test]
    fn game_handles_start_at_one_and_never_repeat() {
        let mut handles = HandleAllocator::new();
        assert_eq!(handles.issue().map(NonZeroU32::get), Some(1));
        assert_eq!(handles.issue().map(NonZeroU32::get), Some(2));
        handles.next = NonZeroU32::new(u32::MAX);
        assert_eq!(handles.issue().map(NonZeroU32::get), Some(u32::MAX));
        assert!(handles.is_exhausted());
        assert_eq!(handles.issue(), None, "no wrap to 0 or 1");
    }

    #[test]
    fn the_effect_map_is_bounded_and_one_to_one() {
        let game = |n| NonZeroU32::new(n).unwrap();
        let mut map = EffectMap::default();
        for n in 1..=MAXIMUM_EFFECTS_PER_SESSION as u32 {
            assert!(!map.is_full());
            map.insert(game(n), 100 + n);
        }
        assert!(map.is_full());
        assert_eq!(map.broker_handle(3), Some(103));
        map.remove(3);
        assert_eq!(map.broker_handle(3), None);
        assert!(!map.is_full());
        // A broker handle mapped twice keeps only the newest game handle.
        map.insert(game(40), 101);
        assert_eq!(map.broker_handle(1), None);
        assert_eq!(map.broker_handle(40), Some(101));
        map.remap(40, 102);
        assert_eq!(map.broker_handle(40), Some(102));
        assert_eq!(map.broker_handle(2), None);
        assert_eq!(map.broker_handle(0), None);
    }

    #[test]
    fn creating_a_backend_does_nothing() {
        let backend = PipeBackendFactory::new(PipeBackendConfig::production()).create();
        assert!(!backend.is_connected());
    }
}
