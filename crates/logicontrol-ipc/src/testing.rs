// SPDX-License-Identifier: GPL-3.0-or-later

//! Test doubles for this and other crates (feature `testing`).
//!
//! - [`unique_instance`]: a fresh instance name per call, so tests never touch
//!   the production pipes and never collide when run in parallel.
//! - [`ScriptedServer`]: an in-process server on real named pipes that answers
//!   each request from a closure or a script and records everything it reads.
//! - [`RawClient`]: a client that writes arbitrary bytes, for testing servers.
//!
//! ```no_run
//! use logicontrol_ipc::testing::{Action, ScriptedServer};
//! use logicontrol_protocol::ipc::{Role, opcode};
//!
//! let server = ScriptedServer::start(Role::Control, |request| match request.header.opcode {
//!     opcode::GET_BROKER_INFO => Action::ok(br#"{"version":"x"}"#.to_vec()),
//!     _ => Action::ok_empty(),
//! })
//! .unwrap();
//! // Point the code under test at server.instance() / server.pipe_name() ...
//! let seen = server.requests(); // Hello included
//! server.stop(); // also done on drop; joins every thread
//! ```

use crate::client::{ConnectError, open_pipe};
use crate::io::{IoFailure, IoState};
use crate::name::{InstanceName, PipeName};
use crate::security::{SecurityReport, inspect};
use crate::server::{AcceptError, ConnectionCanceller, Listener, ServerConnection};
use crate::win::{OwnedHandle, RawHandleExt, io_from_code};
use logicontrol_common::CancelToken;
use logicontrol_protocol::ipc::error_body::ErrorBody;
use logicontrol_protocol::ipc::frame::FrameHeader;
use logicontrol_protocol::ipc::hello::{HelloResponse, pack_version};
use logicontrol_protocol::ipc::limits::{HEARTBEAT_MS, OWNER_LEASE_MS};
use logicontrol_protocol::ipc::{ErrorKind, HEADER_LEN, PROTOCOL_MINOR, ResultCode, Role, opcode};
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long the scripted server allows for writing one reply.
const WRITE_DEADLINE: Duration = Duration::from_secs(5);

/// A new instance name, unique within the machine for practical purposes:
/// `t{pid}-{counter}-{time}` in lowercase hex (at most 26 characters).
pub fn unique_instance() -> InstanceName {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() ^ (d.as_secs() as u32))
        .unwrap_or(0);
    let text = format!("t{:x}-{:x}-{:x}", std::process::id(), count, nanos);
    match InstanceName::new(&text) {
        Ok(name) => name,
        // The format above always matches [a-z0-9-]{1,32}.
        Err(_) => unreachable!("generated instance name is valid"),
    }
}

/// One frame the scripted server received.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct RecordedRequest {
    /// 0-based index of the connection it arrived on, in accept order.
    pub connection: u32,
    pub header: FrameHeader,
    pub payload: Vec<u8>,
}

/// What the scripted server does with one request.
#[derive(Clone, Debug)]
pub enum Action {
    /// A well-formed response: `status`, and `payload` as the response body
    /// (for a non-`Ok` status, an encoded error body; see [`Action::error`]).
    Reply {
        status: ResultCode,
        payload: Vec<u8>,
    },
    /// Writes these bytes as they are (garbage, bad magic, oversize headers...).
    Raw(Vec<u8>),
    /// Waits, then performs the inner action. Cut short by [`ScriptedServer::stop`].
    Delay(Duration, Box<Action>),
    /// Writes half a response header, then closes the connection.
    CloseMidReply,
    /// Closes the connection without replying.
    Close,
    /// Sends nothing and keeps reading (the client's deadline must fire).
    NoReply,
}

impl Action {
    /// `Ok` with `payload`.
    pub fn ok(payload: Vec<u8>) -> Self {
        Self::Reply {
            status: ResultCode::Ok,
            payload,
        }
    }

    /// `Ok` with an empty payload.
    pub fn ok_empty() -> Self {
        Self::ok(Vec::new())
    }

    /// A non-`Ok` status with an encoded error body.
    pub fn error(status: ResultCode, kind: ErrorKind, field: &str, message: &str) -> Self {
        Self::Reply {
            status,
            payload: ErrorBody::new(kind, field, message).encode(),
        }
    }

    /// This action after `delay`.
    pub fn delayed(self, delay: Duration) -> Self {
        Self::Delay(delay, Box::new(self))
    }
}

type Handler = Box<dyn FnMut(&RecordedRequest) -> Action + Send>;

struct Shared {
    requests: Mutex<Vec<RecordedRequest>>,
    changed: Condvar,
    handler: Mutex<Handler>,
    cancellers: Mutex<Vec<ConnectionCanceller>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    accepted: AtomicU32,
    auto_hello: bool,
    hello: HelloResponse,
    role: Role,
}

/// Configures a [`ScriptedServer`].
#[derive(Clone, Debug)]
pub struct ScriptedServerBuilder {
    role: Role,
    instance: Option<InstanceName>,
    auto_hello: bool,
    hello: HelloResponse,
}

impl ScriptedServerBuilder {
    /// Hello requests are passed to the handler instead of being answered automatically.
    pub fn manual_hello(mut self) -> Self {
        self.auto_hello = false;
        self
    }

    /// The response sent to an automatic Hello. The session ID is replaced by
    /// the connection index + 1.
    pub fn hello_response(mut self, response: HelloResponse) -> Self {
        self.hello = response;
        self
    }

    /// Uses `instance` instead of a fresh [`unique_instance`].
    pub fn instance(mut self, instance: InstanceName) -> Self {
        self.instance = Some(instance);
        self
    }

    /// Binds the pipe (it exists when this returns) and starts serving.
    pub fn start(
        self,
        handler: impl FnMut(&RecordedRequest) -> Action + Send + 'static,
    ) -> io::Result<ScriptedServer> {
        let instance = self.instance.unwrap_or_else(unique_instance);
        let name = PipeName::for_current_user(self.role, Some(&instance))
            .map_err(|e| io::Error::other(e.to_string()))?;
        let mut listener =
            Listener::bind_first(&name).map_err(|e| io::Error::other(e.to_string()))?;
        let shared = Arc::new(Shared {
            requests: Mutex::new(Vec::new()),
            changed: Condvar::new(),
            handler: Mutex::new(Box::new(handler)),
            cancellers: Mutex::new(Vec::new()),
            workers: Mutex::new(Vec::new()),
            accepted: AtomicU32::new(0),
            auto_hello: self.auto_hello,
            hello: self.hello,
            role: self.role,
        });
        let cancel = CancelToken::new();
        let acceptor = {
            let shared = Arc::clone(&shared);
            let cancel = cancel.clone();
            std::thread::Builder::new()
                .name("scripted-ipc-accept".to_owned())
                .spawn(move || accept_loop(&mut listener, &shared, &cancel))?
        };
        Ok(ScriptedServer {
            name,
            instance,
            cancel,
            acceptor: Some(acceptor),
            shared,
        })
    }
}

/// An in-process scripted server. See the module documentation.
pub struct ScriptedServer {
    name: PipeName,
    instance: InstanceName,
    cancel: CancelToken,
    acceptor: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
}

impl std::fmt::Debug for ScriptedServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptedServer")
            .field("name", &self.name.as_str())
            .finish()
    }
}

impl ScriptedServer {
    /// A builder with automatic Hello and a fresh unique instance.
    pub fn builder(role: Role) -> ScriptedServerBuilder {
        ScriptedServerBuilder {
            role,
            instance: None,
            auto_hello: true,
            hello: HelloResponse {
                negotiated_minor: PROTOCOL_MINOR,
                max_payload: role.max_payload(),
                session_id: 1,
                capabilities: 0,
                heartbeat_ms: HEARTBEAT_MS,
                lease_ms: OWNER_LEASE_MS,
                broker_version: pack_version(0, 3, 0),
            },
        }
    }

    /// Starts with automatic Hello; every other request goes to `handler`.
    pub fn start(
        role: Role,
        handler: impl FnMut(&RecordedRequest) -> Action + Send + 'static,
    ) -> io::Result<Self> {
        Self::builder(role).start(handler)
    }

    /// Starts with automatic Hello and answers requests with `actions` in
    /// order (across connections). When the script runs out the connection is closed.
    pub fn with_script(role: Role, actions: Vec<Action>) -> io::Result<Self> {
        let mut script = VecDeque::from(actions);
        Self::start(role, move |_| script.pop_front().unwrap_or(Action::Close))
    }

    pub fn instance(&self) -> &InstanceName {
        &self.instance
    }

    pub fn pipe_name(&self) -> &PipeName {
        &self.name
    }

    /// Connections accepted so far.
    pub fn connections(&self) -> u32 {
        self.shared.accepted.load(Ordering::SeqCst)
    }

    /// Every frame received so far, Hello included, in arrival order.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        lock(&self.shared.requests).clone()
    }

    /// Waits until at least `count` frames were received (or `timeout`
    /// passes) and returns them all.
    pub fn wait_for_requests(&self, count: usize, timeout: Duration) -> Vec<RecordedRequest> {
        let guard = lock(&self.shared.requests);
        let (guard, _) = self
            .shared
            .changed
            .wait_timeout_while(guard, timeout, |r| r.len() < count)
            .unwrap_or_else(|e| e.into_inner());
        guard.clone()
    }

    /// Stops accepting, cancels every connection and joins every thread.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.cancel.cancel();
        if let Some(acceptor) = self.acceptor.take() {
            let _ = acceptor.join();
        }
        for canceller in lock(&self.shared.cancellers).iter() {
            canceller.cancel();
        }
        let workers = std::mem::take(&mut *lock(&self.shared.workers));
        for worker in workers {
            let _ = worker.join();
        }
    }
}

impl Drop for ScriptedServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn accept_loop(listener: &mut Listener, shared: &Arc<Shared>, cancel: &CancelToken) {
    loop {
        match listener.accept(cancel) {
            Ok(connection) => {
                if cancel.is_cancelled() {
                    return;
                }
                let index = shared.accepted.fetch_add(1, Ordering::SeqCst);
                lock(&shared.cancellers).push(connection.canceller());
                let worker_shared = Arc::clone(shared);
                let worker_cancel = cancel.clone();
                let spawned = std::thread::Builder::new()
                    .name(format!("scripted-ipc-{index}"))
                    .spawn(move || serve(connection, index, &worker_shared, &worker_cancel));
                if let Ok(handle) = spawned {
                    lock(&shared.workers).push(handle);
                }
            }
            Err(AcceptError::Cancelled) => return,
            Err(AcceptError::Io(_)) => {
                if cancel.wait_timeout(Duration::from_millis(10)) {
                    return;
                }
            }
        }
    }
}

fn serve(mut connection: ServerConnection, index: u32, shared: &Shared, cancel: &CancelToken) {
    let mut hello_done = false;
    loop {
        let mut bytes = [0u8; HEADER_LEN];
        if connection.read_raw(&mut bytes, None).is_err() {
            return;
        }
        let Ok(header) = FrameHeader::decode(&bytes) else {
            return;
        };
        if header.payload_len > shared.role.max_payload() {
            return;
        }
        let mut payload = vec![0u8; header.payload_len as usize];
        if connection
            .read_raw(&mut payload, Some(Instant::now() + WRITE_DEADLINE))
            .is_err()
        {
            return;
        }
        let request = RecordedRequest {
            connection: index,
            header,
            payload,
        };
        {
            let mut requests = lock(&shared.requests);
            requests.push(request.clone());
            shared.changed.notify_all();
        }
        let action = if shared.auto_hello && !hello_done && header.opcode == opcode::HELLO {
            hello_done = true;
            let response = HelloResponse {
                session_id: u64::from(index) + 1,
                ..shared.hello
            };
            Action::ok(response.encode())
        } else {
            let mut handler = lock(&shared.handler);
            (handler)(&request)
        };
        if !perform(&mut connection, &header, action, cancel) {
            return;
        }
    }
}

/// Returns false when the connection must close.
fn perform(
    connection: &mut ServerConnection,
    request: &FrameHeader,
    action: Action,
    cancel: &CancelToken,
) -> bool {
    let deadline = Instant::now() + WRITE_DEADLINE;
    match action {
        Action::Reply { status, payload } => {
            let header = FrameHeader::response(
                request.opcode,
                request.request_id,
                status,
                payload.len() as u32,
            );
            let mut bytes = header.encode().to_vec();
            bytes.extend_from_slice(&payload);
            connection.write_raw(&bytes, deadline).is_ok()
        }
        Action::Raw(bytes) => connection.write_raw(&bytes, deadline).is_ok(),
        Action::Delay(delay, inner) => {
            if cancel.wait_timeout(delay) {
                return false;
            }
            perform(connection, request, *inner, cancel)
        }
        Action::CloseMidReply => {
            let header =
                FrameHeader::response(request.opcode, request.request_id, ResultCode::Ok, 0);
            let _ = connection.write_raw(&header.encode()[..HEADER_LEN / 2], deadline);
            false
        }
        Action::Close => false,
        Action::NoReply => true,
    }
}

/// Why a [`RawClient`] read failed.
#[derive(Debug)]
pub enum RawReadError {
    /// The server closed the pipe.
    Disconnected,
    Timeout,
    /// The header's magic is wrong or its payload length is absurd.
    BadHeader([u8; HEADER_LEN]),
    Io(io::Error),
}

impl From<IoFailure> for RawReadError {
    fn from(value: IoFailure) -> Self {
        match value {
            IoFailure::Disconnected => Self::Disconnected,
            IoFailure::Timeout | IoFailure::Cancelled => Self::Timeout,
            IoFailure::Os(code) => Self::Io(io_from_code(code)),
        }
    }
}

/// A test client that sends arbitrary bytes and reads raw frames. It skips the
/// owner check and Hello unless asked.
pub struct RawClient {
    handle: OwnedHandle,
    io: IoState,
}

impl std::fmt::Debug for RawClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RawClient").finish_non_exhaustive()
    }
}

impl RawClient {
    /// Opens `name`, waiting up to `wait` for a free instance.
    pub fn connect(name: &PipeName, wait: Duration) -> Result<Self, ConnectError> {
        let handle = open_pipe(name, wait)?;
        let io = IoState::new().map_err(ConnectError::Io)?;
        Ok(Self { handle, io })
    }

    /// Writes all of `bytes` within `timeout`.
    pub fn write(&mut self, bytes: &[u8], timeout: Duration) -> Result<(), RawReadError> {
        self.io
            .write_all(
                self.handle.raw(),
                bytes,
                Some(Instant::now() + timeout),
                None,
            )
            .map_err(RawReadError::from)
    }

    /// Writes a header and payload.
    pub fn send(
        &mut self,
        header: &FrameHeader,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<(), RawReadError> {
        let mut bytes = header.encode().to_vec();
        bytes.extend_from_slice(payload);
        self.write(&bytes, timeout)
    }

    /// Reads exactly `len` bytes within `timeout`.
    pub fn read_exact(&mut self, len: usize, timeout: Duration) -> Result<Vec<u8>, RawReadError> {
        let mut buffer = vec![0u8; len];
        self.io.read_exact(
            self.handle.raw(),
            &mut buffer,
            Some(Instant::now() + timeout),
            None,
        )?;
        Ok(buffer)
    }

    /// Reads one frame (header decoded with only the magic checked).
    pub fn read_frame(
        &mut self,
        timeout: Duration,
    ) -> Result<(FrameHeader, Vec<u8>), RawReadError> {
        let deadline = Instant::now() + timeout;
        let mut bytes = [0u8; HEADER_LEN];
        self.io
            .read_exact(self.handle.raw(), &mut bytes, Some(deadline), None)?;
        let header = FrameHeader::decode(&bytes).map_err(|_| RawReadError::BadHeader(bytes))?;
        if header.payload_len > Role::Control.max_payload() {
            return Err(RawReadError::BadHeader(bytes));
        }
        let mut payload = vec![0u8; header.payload_len as usize];
        self.io
            .read_exact(self.handle.raw(), &mut payload, Some(deadline), None)?;
        Ok((header, payload))
    }

    /// True when the server closes the pipe within `timeout` without sending
    /// anything more.
    pub fn expect_eof(&mut self, timeout: Duration) -> bool {
        matches!(self.read_exact(1, timeout), Err(RawReadError::Disconnected))
    }

    /// The pipe's owner and DACL as seen from the client end.
    pub fn security_report(&self) -> io::Result<SecurityReport> {
        inspect(self.handle.raw())
    }

    /// Checks the pipe owner against the current user (the real client's check).
    pub fn owner_is_current_user(&self) -> io::Result<bool> {
        let owner = crate::security::owner_of(self.handle.raw())?;
        let user = crate::sid::UserSid::current()?;
        Ok(crate::sid::owner_is_current_user(&owner, &user))
    }
}
