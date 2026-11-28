// SPDX-License-Identifier: GPL-3.0-or-later

//! Client side: a blocking, bounded connection that is safe inside a game
//! process (no threads, no global state, no panics, every wait bounded).

use crate::io::{IoFailure, IoState};
use crate::name::PipeName;
use crate::security::{SecurityReport, inspect, owner_of};
use crate::sid::{UserSid, owner_is_current_user};
use crate::win::{OwnedHandle, RawHandleExt, io_from_code, own, win32_code};
use logicontrol_protocol::ipc::error_body::{ErrorBody, MAX_ERROR_BODY_LEN};
use logicontrol_protocol::ipc::frame::{FrameHeader, HeaderError, check_response_header};
use logicontrol_protocol::ipc::hello::{HelloRequest, HelloResponse};
use logicontrol_protocol::ipc::limits::{
    CONTROL_REQUEST_DEADLINE_MS, PROVIDER_REQUEST_DEADLINE_MS,
};
use logicontrol_protocol::ipc::payload::PayloadError;
use logicontrol_protocol::ipc::{HEADER_LEN, PROTOCOL_MAJOR, ResultCode, Role, opcode};
use std::fmt;
use std::io;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT, GENERIC_READ,
    GENERIC_WRITE, GetLastError,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_MODE, OPEN_EXISTING,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows::Win32::System::Pipes::WaitNamedPipeW;

/// The Hello exchange deadline used by [`ClientConnection::connect`] for `role`:
/// the provider request deadline (250 ms) or the control request deadline (5 s).
pub const fn default_hello_deadline(role: Role) -> Duration {
    match role {
        Role::Provider => Duration::from_millis(PROVIDER_REQUEST_DEADLINE_MS as u64),
        Role::Control => Duration::from_millis(CONTROL_REQUEST_DEADLINE_MS as u64),
    }
}

/// A response that broke the protocol. The connection is poisoned.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum ProtocolFault {
    /// The response header failed `check_response_header`.
    Header(HeaderError),
    /// The payload is larger than the negotiated maximum.
    PayloadTooLarge { len: u32, max: u32 },
    /// An error response whose body is longer than an error body can be.
    ErrorBodyTooLarge { len: u32 },
    /// The Hello response payload did not decode.
    HelloPayload(PayloadError),
    /// The Hello response negotiated a minor above the one the client offered.
    NegotiatedMinorTooHigh { offered: u16, negotiated: u16 },
}

impl fmt::Display for ProtocolFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Header(error) => write!(f, "bad response header: {error}"),
            Self::PayloadTooLarge { len, max } => {
                write!(
                    f,
                    "response payload of {len} bytes exceeds the {max}-byte limit"
                )
            }
            Self::ErrorBodyTooLarge { len } => {
                write!(f, "error body of {len} bytes exceeds {MAX_ERROR_BODY_LEN}")
            }
            Self::HelloPayload(error) => write!(f, "bad Hello response: {error}"),
            Self::NegotiatedMinorTooHigh {
                offered,
                negotiated,
            } => write!(
                f,
                "broker negotiated minor {negotiated}, above the offered {offered}"
            ),
        }
    }
}

/// Why [`ClientConnection::connect`] failed. Nothing stays open afterwards.
#[derive(Debug)]
pub enum ConnectError {
    /// No pipe with this name exists (the broker is not running).
    NotFound,
    /// Every pipe instance stayed busy for the whole wait.
    Busy,
    /// The pipe exists but its DACL does not admit the current user, so it
    /// belongs to someone else.
    AccessDenied,
    /// The pipe's owner is not the current user.
    ServerNotOwnedByUser,
    /// The broker speaks another protocol version. `broker_major` and
    /// `broker_minor` come from the response header.
    VersionMismatch {
        broker_major: u16,
        broker_minor: u16,
    },
    /// The broker says the Hello role does not match the pipe.
    WrongRole { body: Option<ErrorBody> },
    /// The role's connection limit is reached (`DeviceFull`).
    ConnectionLimit { body: Option<ErrorBody> },
    /// A provider Hello while Emergency Stop is latched.
    EmergencyStopLatched { body: Option<ErrorBody> },
    /// Any other refusal of the Hello.
    Refused {
        status: ResultCode,
        body: Option<ErrorBody>,
    },
    /// The Hello exchange did not finish within its deadline.
    Timeout,
    /// The broker closed the pipe during the handshake.
    Disconnected,
    /// The Hello response broke the protocol.
    Protocol(ProtocolFault),
    /// Any other Win32 failure.
    Io(io::Error),
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("the broker pipe does not exist"),
            Self::Busy => f.write_str("every broker pipe instance is busy"),
            Self::AccessDenied => f.write_str("access to the broker pipe was denied"),
            Self::ServerNotOwnedByUser => {
                f.write_str("the broker pipe is not owned by the current user")
            }
            Self::VersionMismatch {
                broker_major,
                broker_minor,
            } => write!(
                f,
                "the broker speaks protocol {broker_major}.{broker_minor}"
            ),
            Self::WrongRole { .. } => f.write_str("the broker refused the role"),
            Self::ConnectionLimit { .. } => f.write_str("the broker's connection limit is reached"),
            Self::EmergencyStopLatched { .. } => f.write_str("Emergency Stop is latched"),
            Self::Refused { status, .. } => write!(f, "the broker refused Hello with {status}"),
            Self::Timeout => f.write_str("the broker did not answer Hello in time"),
            Self::Disconnected => f.write_str("the broker closed the pipe during Hello"),
            Self::Protocol(fault) => fault.fmt(f),
            Self::Io(error) => write!(f, "cannot connect to the broker: {error}"),
        }
    }
}

impl std::error::Error for ConnectError {}

/// Why [`ClientConnection::request`] failed.
#[derive(Debug)]
pub enum RequestError {
    /// An earlier failure poisoned the connection; reconnect.
    Poisoned,
    /// The request payload exceeds the negotiated maximum. Nothing was sent
    /// and the connection is still usable.
    PayloadTooLarge { len: usize, max: u32 },
    /// The deadline passed. The connection is poisoned.
    Timeout,
    /// The broker closed the pipe. The connection is poisoned.
    Disconnected,
    /// The response broke the protocol. The connection is poisoned.
    Protocol(ProtocolFault),
    /// Any other Win32 failure. The connection is poisoned.
    Io(io::Error),
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Poisoned => f.write_str("the connection failed earlier; reconnect"),
            Self::PayloadTooLarge { len, max } => {
                write!(
                    f,
                    "request payload of {len} bytes exceeds the {max}-byte limit"
                )
            }
            Self::Timeout => f.write_str("the broker did not answer in time"),
            Self::Disconnected => f.write_str("the broker closed the pipe"),
            Self::Protocol(fault) => fault.fmt(f),
            Self::Io(error) => write!(f, "pipe I/O failed: {error}"),
        }
    }
}

impl std::error::Error for RequestError {}

impl From<IoFailure> for RequestError {
    fn from(value: IoFailure) -> Self {
        match value {
            IoFailure::Disconnected => Self::Disconnected,
            // The client never raises a cancel flag; treat it like a timeout.
            IoFailure::Timeout | IoFailure::Cancelled => Self::Timeout,
            IoFailure::Os(code) => Self::Io(io_from_code(code)),
        }
    }
}

/// One response.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct Response {
    pub status: ResultCode,
    /// The opcode-specific payload when `status` is `Ok`, otherwise the raw
    /// error body (see [`Self::error_body`]).
    pub payload: Vec<u8>,
}

impl Response {
    pub fn is_ok(&self) -> bool {
        self.status.is_ok()
    }

    /// Decodes the error body of a non-`Ok` response; `None` for `Ok`.
    pub fn error_body(&self) -> Option<Result<ErrorBody, PayloadError>> {
        if self.status.is_ok() {
            None
        } else {
            Some(ErrorBody::decode(&self.payload))
        }
    }
}

/// A connected, handshaken client connection.
pub struct ClientConnection {
    handle: OwnedHandle,
    io: IoState,
    role: Role,
    next_request_id: u64,
    max_payload: u32,
    hello: HelloResponse,
    poisoned: bool,
}

impl fmt::Debug for ClientConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientConnection")
            .field("role", &self.role)
            .field("hello", &self.hello)
            .field("poisoned", &self.poisoned)
            .finish()
    }
}

/// Opens the client end of `name`, waiting up to `wait` while every instance
/// is busy. Does not verify the owner or perform Hello.
pub(crate) fn open_pipe(name: &PipeName, wait: Duration) -> Result<OwnedHandle, ConnectError> {
    let deadline = Instant::now() + wait;
    loop {
        // SAFETY: the name is NUL-terminated; the returned handle is owned below.
        let opened = unsafe {
            CreateFileW(
                name.as_pcwstr(),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(
                    FILE_FLAG_OVERLAPPED.0 | SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0,
                ),
                None,
            )
        };
        let code = match opened {
            Ok(handle) => {
                // SAFETY: CreateFileW returned a new handle that we own.
                return unsafe { own(handle) }.ok_or_else(|| {
                    ConnectError::Io(io::Error::other("CreateFileW returned an invalid handle"))
                });
            }
            Err(error) => win32_code(&error),
        };
        if code == ERROR_FILE_NOT_FOUND.0 {
            return Err(ConnectError::NotFound);
        }
        if code == ERROR_ACCESS_DENIED.0 {
            return Err(ConnectError::AccessDenied);
        }
        if code != ERROR_PIPE_BUSY.0 {
            return Err(ConnectError::Io(io_from_code(code)));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(ConnectError::Busy);
        }
        // Zero would mean "the pipe's default wait", so wait at least 1 ms.
        let ms = u32::try_from((deadline - now).as_millis())
            .unwrap_or(u32::MAX - 1)
            .clamp(1, u32::MAX - 1);
        // SAFETY: the name is NUL-terminated.
        if !unsafe { WaitNamedPipeW(name.as_pcwstr(), ms) }.as_bool() {
            // SAFETY: reads the calling thread's last-error value.
            let code = unsafe { GetLastError() }.0;
            if code == ERROR_FILE_NOT_FOUND.0 {
                return Err(ConnectError::NotFound);
            }
            if code == ERROR_SEM_TIMEOUT.0 {
                return Err(ConnectError::Busy);
            }
        }
    }
}

/// Whether a pipe named `name` currently exists (any instance, busy or not).
/// Opens nothing and sends nothing.
pub fn pipe_exists(name: &PipeName) -> bool {
    // SAFETY: the name is NUL-terminated.
    if unsafe { WaitNamedPipeW(name.as_pcwstr(), 1) }.as_bool() {
        return true;
    }
    // SAFETY: reads the calling thread's last-error value.
    let code = unsafe { GetLastError() }.0;
    code != ERROR_FILE_NOT_FOUND.0
}

impl ClientConnection {
    /// Connects to `name`, verifies the pipe is owned by the current user,
    /// and performs Hello with [`default_hello_deadline`].
    ///
    /// `wait` bounds only the wait for a free pipe instance; a missing pipe
    /// fails at once with [`ConnectError::NotFound`].
    pub fn connect(
        name: &PipeName,
        hello: &HelloRequest,
        wait: Duration,
    ) -> Result<(Self, HelloResponse), ConnectError> {
        Self::connect_with_deadline(name, hello, wait, default_hello_deadline(name.role()))
    }

    /// As [`Self::connect`] with an explicit Hello exchange deadline.
    pub fn connect_with_deadline(
        name: &PipeName,
        hello: &HelloRequest,
        wait: Duration,
        hello_deadline: Duration,
    ) -> Result<(Self, HelloResponse), ConnectError> {
        let handle = open_pipe(name, wait)?;
        let user = UserSid::current().map_err(ConnectError::Io)?;
        let owner = owner_of(handle.raw()).map_err(ConnectError::Io)?;
        if !owner_is_current_user(&owner, &user) {
            return Err(ConnectError::ServerNotOwnedByUser);
        }
        let io = IoState::new().map_err(ConnectError::Io)?;
        let mut connection = Self {
            handle,
            io,
            role: name.role(),
            next_request_id: 1,
            max_payload: name.role().max_payload(),
            hello: HelloResponse {
                negotiated_minor: 0,
                max_payload: 0,
                session_id: 0,
                capabilities: 0,
                heartbeat_ms: 0,
                lease_ms: 0,
                broker_version: 0,
            },
            poisoned: false,
        };
        let response = connection.handshake(hello, Instant::now() + hello_deadline)?;
        connection.hello = response;
        connection.max_payload = response.max_payload.min(name.role().max_payload());
        Ok((connection, response))
    }

    fn handshake(
        &mut self,
        hello: &HelloRequest,
        deadline: Instant,
    ) -> Result<HelloResponse, ConnectError> {
        let request_id = self.take_request_id();
        let payload = hello.encode();
        let header = FrameHeader::request(opcode::HELLO, payload.len() as u32, request_id);
        self.send(&header, &payload, deadline)
            .map_err(request_to_connect)?;
        let mut bytes = [0u8; HEADER_LEN];
        self.io
            .read_exact(self.handle.raw(), &mut bytes, Some(deadline), None)
            .map_err(|e| request_to_connect(e.into()))?;
        // A broker of another major answers with its own major in the header.
        if let Ok(raw) = FrameHeader::decode(&bytes)
            && raw.major != PROTOCOL_MAJOR
        {
            return Err(ConnectError::VersionMismatch {
                broker_major: raw.major,
                broker_minor: raw.minor,
            });
        }
        let (header, status) = check_response_header(&bytes, self.role, opcode::HELLO, request_id)
            .map_err(|e| ConnectError::Protocol(ProtocolFault::Header(e)))?;
        let payload = self
            .read_payload(&header, status, deadline)
            .map_err(request_to_connect)?;
        if !status.is_ok() {
            let body = ErrorBody::decode(&payload).ok();
            return Err(match status {
                ResultCode::VersionMismatch => ConnectError::VersionMismatch {
                    broker_major: header.major,
                    broker_minor: header.minor,
                },
                ResultCode::WrongRole => ConnectError::WrongRole { body },
                ResultCode::DeviceFull => ConnectError::ConnectionLimit { body },
                ResultCode::EmergencyStopLatched => ConnectError::EmergencyStopLatched { body },
                status => ConnectError::Refused { status, body },
            });
        }
        let response = HelloResponse::decode(&payload)
            .map_err(|e| ConnectError::Protocol(ProtocolFault::HelloPayload(e)))?;
        if response.negotiated_minor > hello.proto_minor {
            return Err(ConnectError::Protocol(
                ProtocolFault::NegotiatedMinorTooHigh {
                    offered: hello.proto_minor,
                    negotiated: response.negotiated_minor,
                },
            ));
        }
        Ok(response)
    }

    pub fn role(&self) -> Role {
        self.role
    }

    /// The broker's Hello response.
    pub fn hello(&self) -> &HelloResponse {
        &self.hello
    }

    /// Largest payload either side may send on this connection, in bytes.
    pub fn max_payload(&self) -> u32 {
        self.max_payload
    }

    /// True after a transport or protocol failure; every later request fails
    /// with [`RequestError::Poisoned`].
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// The pipe's owner and DACL as the kernel holds them.
    pub fn server_security(&self) -> io::Result<SecurityReport> {
        inspect(self.handle.raw())
    }

    /// Sends one request and reads exactly one response, all within `deadline`.
    ///
    /// A non-`Ok` status is a successful call (see [`Response::error_body`]).
    /// Any transport or protocol failure poisons the connection.
    pub fn request(
        &mut self,
        opcode: u16,
        payload: &[u8],
        deadline: Duration,
    ) -> Result<Response, RequestError> {
        if self.poisoned {
            return Err(RequestError::Poisoned);
        }
        if payload.len() > self.max_payload as usize {
            return Err(RequestError::PayloadTooLarge {
                len: payload.len(),
                max: self.max_payload,
            });
        }
        let request_id = self.take_request_id();
        let result = self.exchange(opcode, request_id, payload, Instant::now() + deadline);
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    /// Sends Goodbye (best effort, bounded by `deadline`) and closes.
    pub fn close(mut self, deadline: Duration) {
        if !self.poisoned {
            let _ = self.request(opcode::GOODBYE, &[], deadline);
        }
    }

    fn take_request_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.saturating_add(1);
        id
    }

    fn exchange(
        &mut self,
        opcode: u16,
        request_id: u64,
        payload: &[u8],
        deadline: Instant,
    ) -> Result<Response, RequestError> {
        let header = FrameHeader::request(opcode, payload.len() as u32, request_id);
        self.send(&header, payload, deadline)?;
        let mut bytes = [0u8; HEADER_LEN];
        self.io
            .read_exact(self.handle.raw(), &mut bytes, Some(deadline), None)?;
        let (header, status) = check_response_header(&bytes, self.role, opcode, request_id)
            .map_err(|e| RequestError::Protocol(ProtocolFault::Header(e)))?;
        let payload = self.read_payload(&header, status, deadline)?;
        Ok(Response { status, payload })
    }

    fn send(
        &mut self,
        header: &FrameHeader,
        payload: &[u8],
        deadline: Instant,
    ) -> Result<(), RequestError> {
        let mut bytes = Vec::with_capacity(HEADER_LEN + payload.len());
        bytes.extend_from_slice(&header.encode());
        bytes.extend_from_slice(payload);
        self.io
            .write_all(self.handle.raw(), &bytes, Some(deadline), None)?;
        Ok(())
    }

    fn read_payload(
        &mut self,
        header: &FrameHeader,
        status: ResultCode,
        deadline: Instant,
    ) -> Result<Vec<u8>, RequestError> {
        if header.payload_len > self.max_payload {
            return Err(RequestError::Protocol(ProtocolFault::PayloadTooLarge {
                len: header.payload_len,
                max: self.max_payload,
            }));
        }
        if !status.is_ok() && header.payload_len as usize > MAX_ERROR_BODY_LEN {
            return Err(RequestError::Protocol(ProtocolFault::ErrorBodyTooLarge {
                len: header.payload_len,
            }));
        }
        let mut payload = vec![0u8; header.payload_len as usize];
        self.io
            .read_exact(self.handle.raw(), &mut payload, Some(deadline), None)?;
        Ok(payload)
    }
}

fn request_to_connect(error: RequestError) -> ConnectError {
    match error {
        RequestError::Timeout => ConnectError::Timeout,
        RequestError::Disconnected | RequestError::Poisoned => ConnectError::Disconnected,
        RequestError::Protocol(fault) => ConnectError::Protocol(fault),
        RequestError::PayloadTooLarge { len, max } => ConnectError::Io(io::Error::other(format!(
            "Hello payload of {len} bytes exceeds {max}"
        ))),
        RequestError::Io(error) => ConnectError::Io(error),
    }
}
