// SPDX-License-Identifier: GPL-3.0-or-later

//! Server side: the secure listener and one accepted connection.

use crate::io::{IoFailure, IoState};
use crate::name::PipeName;
use crate::security::{PipeSecurity, SecurityReport, inspect};
use crate::sid::UserSid;
use crate::win::{
    Event, OwnedHandle, RawHandleExt, io_error, io_from_code, is_disconnect, own, win32_code,
};
use logicontrol_common::CancelToken;
use logicontrol_protocol::ipc::error_body::ErrorBody;
use logicontrol_protocol::ipc::frame::{
    FrameHeader, HeaderError, OpcodeError, RequestHeaderValidator, RequestRejection,
};
use logicontrol_protocol::ipc::{ErrorKind, HEADER_LEN, ResultCode, Role};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GetLastError,
    HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES,
    PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    WaitForSingleObject,
};
use windows::core::PWSTR;

/// How often a blocked [`Listener::accept`] re-checks its cancel token and
/// retries creating a listening instance when all instances were in use.
pub const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Default bound on reading a payload once its header has arrived, and on
/// writing a reply (a client that stops reading cannot block a handler forever).
pub const DEFAULT_IO_TIMEOUT: Duration =
    Duration::from_millis(logicontrol_protocol::ipc::limits::CONTROL_REQUEST_DEADLINE_MS as u64);

/// `nDefaultTimeOut` passed to `CreateNamedPipeW` (used by `WaitNamedPipeW`
/// callers that ask for the default wait).
const PIPE_DEFAULT_WAIT_MS: u32 = logicontrol_protocol::ipc::limits::CONNECT_WAIT_MS;

/// Pipe instances per role: the connection cap plus one, so one instance can
/// always be listening. A client accepted on that extra instance is refused
/// with `DeviceFull` by [`crate::ServerSession::handshake`].
pub const fn max_instances(role: Role) -> u32 {
    role.max_connections() + 1
}

/// Advisory in/out buffer quota per instance, in bytes.
pub const fn buffer_size(role: Role) -> u32 {
    match role {
        Role::Provider => 32 * 1024,
        Role::Control => 64 * 1024,
    }
}

/// Why [`Listener::bind_first`] failed.
#[derive(Debug)]
pub enum BindError {
    /// The pipe name already exists: another broker (or a squatter) owns it.
    /// The broker exits with code 3.
    AlreadyRunning,
    /// Any other failure (for example the user SID could not be read).
    Io(io::Error),
}

impl fmt::Display for BindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => {
                f.write_str("the pipe already exists; another broker is running")
            }
            Self::Io(error) => write!(f, "cannot create the pipe: {error}"),
        }
    }
}

impl std::error::Error for BindError {}

/// Why [`Listener::accept`] returned without a connection.
#[derive(Debug)]
pub enum AcceptError {
    /// The cancel token was raised.
    Cancelled,
    /// Creating or connecting a pipe instance failed.
    Io(io::Error),
}

impl fmt::Display for AcceptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("accept was cancelled"),
            Self::Io(error) => write!(f, "accept failed: {error}"),
        }
    }
}

impl std::error::Error for AcceptError {}

/// A listening pipe instance with its ConnectNamedPipe state.
struct Instance {
    shared: Arc<SharedHandle>,
    raw: HANDLE,
    overlapped: Box<OVERLAPPED>,
    event: Event,
    connecting: bool,
}

// SAFETY: see `IoState`; the OVERLAPPED block is owned and only touched by the
// owning thread, and `raw` is a copy of the handle kept open by `shared`.
unsafe impl Send for Instance {}

impl Instance {
    /// Cancels an outstanding ConnectNamedPipe and waits for it to finish so the
    /// OVERLAPPED block can be freed.
    fn cancel_pending(&mut self) {
        if self.connecting {
            let overlapped: *mut OVERLAPPED = &mut *self.overlapped;
            let mut transferred = 0u32;
            // SAFETY: the operation was issued on this handle with this block;
            // GetOverlappedResult(bWait = TRUE) returns once it has completed.
            unsafe {
                let _ = CancelIoEx(self.raw, Some(overlapped));
                let _ = GetOverlappedResult(self.raw, overlapped, &mut transferred, true);
            }
            self.connecting = false;
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.cancel_pending();
    }
}

enum ConnectProgress {
    Connected,
    Pending,
    /// The client connected and left before we saw it; recreate the instance.
    Vanished,
}

/// The server end of one role's pipe.
///
/// Holds one listening instance at all times (except while every instance is
/// connected). Dropping the listener closes the listening instance; accepted
/// [`ServerConnection`]s stay open until they are dropped.
pub struct Listener {
    name: PipeName,
    security: PipeSecurity,
    pending: Option<Instance>,
    live: Arc<AtomicU32>,
}

impl fmt::Debug for Listener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Listener")
            .field("name", &self.name.as_str())
            .field("live", &self.live.load(Ordering::SeqCst))
            .finish()
    }
}

impl Listener {
    /// Creates the first instance of `name` with `FILE_FLAG_FIRST_PIPE_INSTANCE`
    /// and the current-user-only security descriptor.
    ///
    /// Returns [`BindError::AlreadyRunning`] when the name already exists.
    pub fn bind_first(name: &PipeName) -> Result<Self, BindError> {
        let user = UserSid::current().map_err(BindError::Io)?;
        let security = PipeSecurity::for_user(&user).map_err(BindError::Io)?;
        let mut listener = Self {
            name: name.clone(),
            security,
            pending: None,
            live: Arc::new(AtomicU32::new(0)),
        };
        match listener.create_instance(true) {
            Ok(instance) => {
                listener.pending = Some(instance);
                Ok(listener)
            }
            Err(code) if code == ERROR_ACCESS_DENIED.0 || code == ERROR_PIPE_BUSY.0 => {
                Err(BindError::AlreadyRunning)
            }
            Err(code) => Err(BindError::Io(io_from_code(code))),
        }
    }

    pub fn name(&self) -> &PipeName {
        &self.name
    }

    pub fn role(&self) -> Role {
        self.name.role()
    }

    /// Connections accepted and not yet dropped.
    pub fn live_connections(&self) -> u32 {
        self.live.load(Ordering::SeqCst)
    }

    /// The security descriptor of the pipe as the kernel holds it, read back
    /// through the listening instance. `None` while no instance is listening.
    pub fn security_report(&self) -> Option<io::Result<SecurityReport>> {
        self.pending.as_ref().map(|i| inspect(i.raw))
    }

    /// Blocks until a client connects or `cancel` is raised.
    ///
    /// The next listening instance is created before the connected one is
    /// returned, so the pipe name stays owned. When every instance is in use
    /// the listener retries every [`ACCEPT_POLL_INTERVAL`]. Cancellation leaves
    /// the listening instance in place; `accept` may be called again.
    pub fn accept(&mut self, cancel: &CancelToken) -> Result<ServerConnection, AcceptError> {
        loop {
            if cancel.is_cancelled() {
                return Err(AcceptError::Cancelled);
            }
            let Some(instance) = self.pending.as_mut() else {
                match self.create_instance(false) {
                    Ok(instance) => self.pending = Some(instance),
                    Err(code) if code == ERROR_PIPE_BUSY.0 => {
                        cancel.wait_timeout(ACCEPT_POLL_INTERVAL);
                    }
                    Err(code) => return Err(AcceptError::Io(io_from_code(code))),
                }
                continue;
            };
            match Self::progress(instance) {
                Ok(ConnectProgress::Pending) => {
                    // SAFETY: the event belongs to the instance and is valid.
                    let wait = unsafe {
                        WaitForSingleObject(
                            instance.event.raw(),
                            ACCEPT_POLL_INTERVAL.as_millis() as u32,
                        )
                    };
                    if wait != WAIT_OBJECT_0 {
                        continue;
                    }
                    let overlapped: *const OVERLAPPED = &*instance.overlapped;
                    let mut transferred = 0u32;
                    // SAFETY: the event is signalled, so the operation is complete.
                    let done = unsafe {
                        GetOverlappedResult(instance.raw, overlapped, &mut transferred, false)
                    };
                    instance.connecting = false;
                    match done {
                        Ok(()) => return self.hand_over(),
                        Err(error) => {
                            let code = win32_code(&error);
                            self.pending = None;
                            if !is_disconnect(code) {
                                return Err(AcceptError::Io(io_from_code(code)));
                            }
                        }
                    }
                }
                Ok(ConnectProgress::Connected) => return self.hand_over(),
                Ok(ConnectProgress::Vanished) => self.pending = None,
                Err(error) => {
                    self.pending = None;
                    return Err(AcceptError::Io(error));
                }
            }
        }
    }

    /// Issues ConnectNamedPipe if needed.
    fn progress(instance: &mut Instance) -> io::Result<ConnectProgress> {
        if instance.connecting {
            return Ok(ConnectProgress::Pending);
        }
        *instance.overlapped = OVERLAPPED {
            hEvent: instance.event.raw(),
            ..Default::default()
        };
        let overlapped: *mut OVERLAPPED = &mut *instance.overlapped;
        // SAFETY: the handle is a listening overlapped pipe instance; the
        // OVERLAPPED block is boxed inside the instance and outlives the
        // operation (Instance::drop cancels and waits for it).
        match unsafe { ConnectNamedPipe(instance.raw, Some(overlapped)) } {
            Ok(()) => Ok(ConnectProgress::Connected),
            Err(error) => {
                let code = win32_code(&error);
                if code == ERROR_IO_PENDING.0 {
                    instance.connecting = true;
                    Ok(ConnectProgress::Pending)
                } else if code == ERROR_PIPE_CONNECTED.0 {
                    Ok(ConnectProgress::Connected)
                } else if is_disconnect(code) {
                    Ok(ConnectProgress::Vanished)
                } else {
                    Err(io_error(&error))
                }
            }
        }
    }

    /// Turns the connected pending instance into a connection after creating
    /// the next listening instance.
    fn hand_over(&mut self) -> Result<ServerConnection, AcceptError> {
        let io = IoState::new().map_err(AcceptError::Io)?;
        let next = self.create_instance(false).ok();
        let Some(instance) = std::mem::replace(&mut self.pending, next) else {
            return Err(AcceptError::Io(io::Error::other("no connected instance")));
        };
        let live = self.live.fetch_add(1, Ordering::SeqCst) + 1;
        let over_capacity = live > self.role().max_connections();
        Ok(ServerConnection::new(
            instance,
            io,
            self.role(),
            Arc::clone(&self.live),
            over_capacity,
        ))
    }

    fn create_instance(&self, first: bool) -> Result<Instance, u32> {
        let role = self.role();
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let attributes = self.security.attributes();
        // SAFETY: the name is NUL-terminated and alive; `attributes` points to a
        // descriptor owned by `self.security`, alive for the call.
        let handle = unsafe {
            CreateNamedPipeW(
                self.name.as_pcwstr(),
                FILE_FLAGS_AND_ATTRIBUTES(open_mode.0),
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                max_instances(role),
                buffer_size(role),
                buffer_size(role),
                PIPE_DEFAULT_WAIT_MS,
                Some(&attributes),
            )
        };
        // SAFETY: CreateNamedPipeW returned a new handle (or an invalid one) that we own.
        let Some(handle) = (unsafe { own(handle) }) else {
            // SAFETY: reads the calling thread's last-error value.
            return Err(unsafe { GetLastError() }.0);
        };
        let event = Event::new().map_err(|e| e.raw_os_error().unwrap_or(0) as u32)?;
        Ok(Instance {
            raw: handle.raw(),
            shared: Arc::new(SharedHandle {
                handle: Mutex::new(Some(handle)),
                cancelled: AtomicBool::new(false),
            }),
            overlapped: Box::default(),
            event,
            connecting: false,
        })
    }
}

/// The pipe handle shared with [`ConnectionCanceller`]s. The handle is closed
/// under the lock, so a canceller never touches a closed (or reused) handle.
struct SharedHandle {
    handle: Mutex<Option<OwnedHandle>>,
    cancelled: AtomicBool,
}

/// Cancels a [`ServerConnection`]'s current and future I/O from another thread.
///
/// Cancellation is sticky: every later read or write returns `Cancelled`.
#[derive(Clone)]
pub struct ConnectionCanceller(Arc<SharedHandle>);

impl fmt::Debug for ConnectionCanceller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionCanceller")
            .field("cancelled", &self.0.cancelled.load(Ordering::SeqCst))
            .finish()
    }
}

impl ConnectionCanceller {
    /// Raises the flag and cancels any outstanding I/O. Idempotent.
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::SeqCst);
        let guard = self.0.handle.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = guard.as_ref() {
            // SAFETY: the handle is open (it is closed only under this lock).
            unsafe {
                let _ = CancelIoEx(handle.raw(), None);
            }
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::SeqCst)
    }
}

/// One request frame.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct Frame {
    pub header: FrameHeader,
    /// Exactly `header.payload_len` bytes.
    pub payload: Vec<u8>,
}

/// A request header that broke a receiver rule. The reply the rule requires
/// has already been sent by [`ServerConnection::read_frame`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum Violation {
    /// Rules 1 to 4.
    Header(HeaderError),
    /// Rule 5: `WrongRole` or `Unsupported`.
    Opcode {
        header: FrameHeader,
        error: OpcodeError,
    },
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Header(error) => error.fmt(f),
            Self::Opcode { header, error } => match error {
                OpcodeError::WrongRole => {
                    write!(f, "opcode {:#06x} is not valid on this pipe", header.opcode)
                }
                OpcodeError::Unsupported => write!(f, "unknown opcode {:#06x}", header.opcode),
            },
        }
    }
}

/// Why [`ServerConnection::read_frame`] did not return a frame.
#[derive(Debug)]
pub enum ReadError {
    /// The client went away (end of file or broken pipe).
    Disconnected,
    /// The deadline passed. The stream may be out of sync: close the connection.
    Timeout,
    /// The connection's canceller was used.
    Cancelled,
    /// Rules 1 to 3 (bad magic, major mismatch, oversize payload). Any reply
    /// the rule requires was sent; the connection must be closed now.
    Closed(Violation),
    /// Rules 4 and 5. The reply was sent and the payload discarded; the
    /// connection is still in sync. Counts as a protocol error.
    Refused(Violation),
    /// Any other I/O failure; close the connection.
    Io(io::Error),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disconnected => f.write_str("the client disconnected"),
            Self::Timeout => f.write_str("the client did not send in time"),
            Self::Cancelled => f.write_str("the connection was cancelled"),
            Self::Closed(v) => write!(f, "protocol violation, connection closed: {v}"),
            Self::Refused(v) => write!(f, "protocol violation, request refused: {v}"),
            Self::Io(error) => write!(f, "pipe I/O failed: {error}"),
        }
    }
}

impl std::error::Error for ReadError {}

/// Why a write failed. After any of these the connection is unusable.
#[derive(Debug)]
pub enum WriteError {
    Disconnected,
    Timeout,
    Cancelled,
    /// The payload exceeds the role's maximum; nothing was written.
    PayloadTooLarge {
        len: usize,
        max: u32,
    },
    Io(io::Error),
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disconnected => f.write_str("the client disconnected"),
            Self::Timeout => f.write_str("the client did not read the reply in time"),
            Self::Cancelled => f.write_str("the connection was cancelled"),
            Self::PayloadTooLarge { len, max } => {
                write!(
                    f,
                    "reply payload of {len} bytes exceeds the {max}-byte limit"
                )
            }
            Self::Io(error) => write!(f, "pipe I/O failed: {error}"),
        }
    }
}

impl std::error::Error for WriteError {}

impl From<IoFailure> for ReadError {
    fn from(value: IoFailure) -> Self {
        match value {
            IoFailure::Disconnected => Self::Disconnected,
            IoFailure::Timeout => Self::Timeout,
            IoFailure::Cancelled => Self::Cancelled,
            IoFailure::Os(code) => Self::Io(io_from_code(code)),
        }
    }
}

impl From<IoFailure> for WriteError {
    fn from(value: IoFailure) -> Self {
        match value {
            IoFailure::Disconnected => Self::Disconnected,
            IoFailure::Timeout => Self::Timeout,
            IoFailure::Cancelled => Self::Cancelled,
            IoFailure::Os(code) => Self::Io(io_from_code(code)),
        }
    }
}

impl From<WriteError> for ReadError {
    fn from(value: WriteError) -> Self {
        match value {
            WriteError::Disconnected => Self::Disconnected,
            WriteError::Timeout => Self::Timeout,
            WriteError::Cancelled => Self::Cancelled,
            WriteError::PayloadTooLarge { len, max } => Self::Io(io::Error::other(format!(
                "reply payload of {len} bytes exceeds the {max}-byte limit"
            ))),
            WriteError::Io(error) => Self::Io(error),
        }
    }
}

/// One accepted client. Reads requests and writes responses; dropping it
/// closes the pipe instance (data already written stays readable by the client).
pub struct ServerConnection {
    // Owns the handle (through `instance.shared`); no ConnectNamedPipe is outstanding.
    instance: Instance,
    raw: HANDLE,
    io: IoState,
    role: Role,
    validator: RequestHeaderValidator,
    io_timeout: Duration,
    live: Arc<AtomicU32>,
    over_capacity: bool,
    broken: bool,
}

// SAFETY: `raw` is a copy of the handle owned by `shared`, closed only in Drop
// (which needs exclusive ownership); the OVERLAPPED blocks have no outstanding
// I/O between calls.
unsafe impl Send for ServerConnection {}

impl fmt::Debug for ServerConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConnection")
            .field("role", &self.role)
            .field("over_capacity", &self.over_capacity)
            .field("broken", &self.broken)
            .finish()
    }
}

impl ServerConnection {
    fn new(
        mut instance: Instance,
        io: IoState,
        role: Role,
        live: Arc<AtomicU32>,
        over_capacity: bool,
    ) -> Self {
        instance.connecting = false;
        Self {
            raw: instance.raw,
            instance,
            io,
            role,
            validator: RequestHeaderValidator::new(role),
            io_timeout: DEFAULT_IO_TIMEOUT,
            live,
            over_capacity,
            broken: false,
        }
    }

    pub fn role(&self) -> Role {
        self.role
    }

    /// True when this connection was accepted while the role's connection cap
    /// was already reached; the handshake refuses it with `DeviceFull`.
    pub fn over_capacity(&self) -> bool {
        self.over_capacity
    }

    /// Bound on reading a payload after its header and on writing a frame.
    pub fn set_io_timeout(&mut self, timeout: Duration) {
        self.io_timeout = timeout;
    }

    pub fn io_timeout(&self) -> Duration {
        self.io_timeout
    }

    /// A handle that cancels this connection's I/O from another thread.
    pub fn canceller(&self) -> ConnectionCanceller {
        ConnectionCanceller(Arc::clone(&self.instance.shared))
    }

    /// Reads one request, applying receiver rules 1 to 5 of `docs/ipc-v2.md`.
    ///
    /// `timeout` bounds the wait for the header (`None` waits until the client
    /// sends, disconnects, or the connection is cancelled); the payload must
    /// then arrive within [`Self::io_timeout`]. Violations are answered here
    /// (see [`ReadError::Closed`] and [`ReadError::Refused`]); rule 6 (payload
    /// decoding) is the caller's. Never allocates more than the role's maximum.
    pub fn read_frame(&mut self, timeout: Option<Duration>) -> Result<Frame, ReadError> {
        let header_deadline = timeout.map(|t| Instant::now() + t);
        self.read_frame_until(header_deadline, None)
    }

    /// As [`Self::read_frame`] with absolute deadlines; `payload_deadline`
    /// defaults to now + io_timeout once the header has arrived.
    pub(crate) fn read_frame_until(
        &mut self,
        header_deadline: Option<Instant>,
        payload_deadline: Option<Instant>,
    ) -> Result<Frame, ReadError> {
        if self.broken {
            return Err(ReadError::Disconnected);
        }
        let result = self.read_frame_inner(header_deadline, payload_deadline);
        match &result {
            Ok(_) | Err(ReadError::Refused(_)) => {}
            Err(_) => self.broken = true,
        }
        result
    }

    fn read_frame_inner(
        &mut self,
        header_deadline: Option<Instant>,
        payload_deadline: Option<Instant>,
    ) -> Result<Frame, ReadError> {
        let mut bytes = [0u8; HEADER_LEN];
        let cancel = &self.instance.shared.cancelled;
        self.io
            .read_exact(self.raw, &mut bytes, header_deadline, Some(cancel))?;
        let payload_deadline = payload_deadline.unwrap_or_else(|| Instant::now() + self.io_timeout);
        match self.validator.check(&bytes) {
            Ok(header) => {
                // Rule 3 passed, so payload_len <= the role's maximum.
                let mut payload = vec![0u8; header.payload_len as usize];
                let cancel = &self.instance.shared.cancelled;
                self.io
                    .read_exact(self.raw, &mut payload, Some(payload_deadline), Some(cancel))?;
                Ok(Frame { header, payload })
            }
            Err(RequestRejection::Header(error)) if error.closes_connection() => {
                if let Some(status) = error.reply_status() {
                    // The header fields are untrusted but only echoed.
                    let opcode = u16::from_le_bytes([bytes[8], bytes[9]]);
                    let mut id = [0u8; 8];
                    id.copy_from_slice(&bytes[16..24]);
                    let request_id = u64::from_le_bytes(id);
                    let kind = if status == ResultCode::VersionMismatch {
                        ErrorKind::Unspecified
                    } else {
                        ErrorKind::MalformedRequest
                    };
                    let body = ErrorBody::new(kind, "", error.to_string());
                    // Best effort: the connection closes either way.
                    let _ = self.write_response(opcode, request_id, status, &body.encode());
                }
                Err(ReadError::Closed(Violation::Header(error)))
            }
            Err(RequestRejection::Header(error)) => {
                let header = FrameHeader::decode(&bytes).unwrap_or(FrameHeader::request(0, 0, 0));
                self.discard(header.payload_len, payload_deadline)?;
                let body = ErrorBody::new(ErrorKind::MalformedRequest, "", error.to_string());
                self.reply_error(&header, ResultCode::ProtocolError, &body)?;
                Err(ReadError::Refused(Violation::Header(error)))
            }
            Err(RequestRejection::Opcode { header, error }) => {
                self.discard(header.payload_len, payload_deadline)?;
                let violation = Violation::Opcode { header, error };
                let body =
                    ErrorBody::new(ErrorKind::UnsupportedOperation, "", violation.to_string());
                self.reply_error(&header, error.reply_status(), &body)?;
                Err(ReadError::Refused(violation))
            }
        }
    }

    /// Reads and drops `len` bytes (already checked against the role maximum)
    /// through a small scratch buffer.
    fn discard(&mut self, len: u32, deadline: Instant) -> Result<(), ReadError> {
        let mut remaining = len as usize;
        let mut scratch = [0u8; 4096];
        while remaining > 0 {
            let n = remaining.min(scratch.len());
            let cancel = &self.instance.shared.cancelled;
            self.io
                .read_exact(self.raw, &mut scratch[..n], Some(deadline), Some(cancel))?;
            remaining -= n;
        }
        Ok(())
    }

    /// Writes one frame within [`Self::io_timeout`].
    pub fn write_frame(&mut self, header: &FrameHeader, payload: &[u8]) -> Result<(), WriteError> {
        if self.broken {
            return Err(WriteError::Disconnected);
        }
        let max = self.role.max_payload();
        if payload.len() > max as usize || header.payload_len as usize != payload.len() {
            return Err(WriteError::PayloadTooLarge {
                len: payload.len(),
                max,
            });
        }
        let mut bytes = Vec::with_capacity(HEADER_LEN + payload.len());
        bytes.extend_from_slice(&header.encode());
        bytes.extend_from_slice(payload);
        let deadline = Instant::now() + self.io_timeout;
        let cancel = &self.instance.shared.cancelled;
        let result = self
            .io
            .write_all(self.raw, &bytes, Some(deadline), Some(cancel));
        if result.is_err() {
            self.broken = true;
        }
        result.map_err(WriteError::from)
    }

    fn write_response(
        &mut self,
        opcode: u16,
        request_id: u64,
        status: ResultCode,
        payload: &[u8],
    ) -> Result<(), WriteError> {
        let header = FrameHeader::response(opcode, request_id, status, payload.len() as u32);
        let was_broken = std::mem::replace(&mut self.broken, false);
        let result = self.write_frame(&header, payload);
        self.broken |= was_broken;
        result
    }

    /// Replies to `request` with `status` and `payload` (an opcode-specific
    /// response when `status` is `Ok`, otherwise an encoded error body).
    pub fn reply(
        &mut self,
        request: &FrameHeader,
        status: ResultCode,
        payload: &[u8],
    ) -> Result<(), WriteError> {
        let header = FrameHeader::response(
            request.opcode,
            request.request_id,
            status,
            payload.len() as u32,
        );
        self.write_frame(&header, payload)
    }

    /// Replies with a non-`Ok` status and an error body. An `Ok` status is
    /// replaced by `InternalError` (an error reply must carry the ERROR flag).
    pub fn reply_error(
        &mut self,
        request: &FrameHeader,
        status: ResultCode,
        body: &ErrorBody,
    ) -> Result<(), WriteError> {
        let status = if status.is_ok() {
            ResultCode::InternalError
        } else {
            status
        };
        self.reply(request, status, &body.encode())
    }

    /// The client's process ID (`GetNamedPipeClientProcessId`).
    pub fn client_process_id(&self) -> io::Result<u32> {
        let mut pid = 0u32;
        // SAFETY: `raw` is an open, connected server pipe handle.
        unsafe { GetNamedPipeClientProcessId(self.raw, &mut pid) }.map_err(|e| io_error(&e))?;
        Ok(pid)
    }

    /// The client's full Win32 image path, for profile matching only (not an
    /// authorization check).
    pub fn client_image_path(&self) -> io::Result<PathBuf> {
        process_image_path(self.client_process_id()?)
    }

    /// The pipe's security as the kernel holds it.
    pub fn security_report(&self) -> io::Result<SecurityReport> {
        inspect(self.raw)
    }

    /// Unvalidated read for the scripted test server.
    #[cfg(feature = "testing")]
    pub(crate) fn read_raw(
        &mut self,
        buf: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<(), IoFailure> {
        let cancel = &self.instance.shared.cancelled;
        self.io.read_exact(self.raw, buf, deadline, Some(cancel))
    }

    /// Unvalidated write for the scripted test server.
    #[cfg(feature = "testing")]
    pub(crate) fn write_raw(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), IoFailure> {
        let cancel = &self.instance.shared.cancelled;
        self.io
            .write_all(self.raw, bytes, Some(deadline), Some(cancel))
    }

    /// Closes the connection. Equivalent to dropping it.
    pub fn close(self) {}
}

impl Drop for ServerConnection {
    fn drop(&mut self) {
        let mut guard = self
            .instance
            .shared
            .handle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Closing (without DisconnectNamedPipe) lets the client still read any
        // reply already written, then see end of file.
        guard.take();
        drop(guard);
        self.live.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `QueryFullProcessImageNameW`.
pub fn process_image_path(pid: u32) -> io::Result<PathBuf> {
    // SAFETY: plain call; the returned handle is owned below.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
        .map_err(|e| io_error(&e))?;
    // SAFETY: OpenProcess returned a new process handle that we own.
    let process = unsafe { own(process) }
        .ok_or_else(|| io::Error::other("OpenProcess returned an invalid handle"))?;
    let mut buffer = vec![0u16; 32 * 1024];
    let mut len = buffer.len() as u32;
    // SAFETY: `buffer` holds `len` UTF-16 units; `len` receives the length written.
    unsafe {
        QueryFullProcessImageNameW(
            process.raw(),
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        )
    }
    .map_err(|e| io_error(&e))?;
    let len = (len as usize).min(buffer.len());
    Ok(PathBuf::from(
        <std::ffi::OsString as std::os::windows::ffi::OsStringExt>::from_wide(&buffer[..len]),
    ))
}
