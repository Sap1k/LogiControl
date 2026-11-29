// SPDX-License-Identifier: GPL-3.0-or-later

//! The uniform server-side handler skeleton: Hello first within a deadline,
//! automatic answers to header-level violations, and the
//! three-protocol-errors-then-close rule.

use crate::server::{Frame, ReadError, ServerConnection, Violation, WriteError};
use logicontrol_protocol::ipc::error_body::ErrorBody;
use logicontrol_protocol::ipc::frame::FrameHeader;
use logicontrol_protocol::ipc::hello::HelloRequest;
use logicontrol_protocol::ipc::hello::HelloResponse;
use logicontrol_protocol::ipc::limits::{
    HEARTBEAT_MS, HELLO_DEADLINE_MS, MAX_PROTOCOL_ERRORS_PER_CONNECTION, OWNER_LEASE_MS,
};
use logicontrol_protocol::ipc::{ErrorKind, PROTOCOL_MAJOR, PROTOCOL_MINOR, ResultCode, opcode};
use std::fmt;
use std::io;
use std::num::NonZeroU64;
use std::time::{Duration, Instant};

/// Per-connection policy. [`SessionConfig::default`] is the production policy.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct SessionConfig {
    /// Hello must be fully received within this time after the handshake starts.
    pub hello_deadline: Duration,
    /// The connection is closed when this many protocol errors have occurred
    /// (the last one is still answered).
    pub max_protocol_errors: u32,
    /// Bound on receiving a payload once its header arrived, and on writing a reply.
    pub io_timeout: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            hello_deadline: Duration::from_millis(u64::from(HELLO_DEADLINE_MS)),
            max_protocol_errors: MAX_PROTOCOL_ERRORS_PER_CONNECTION,
            io_timeout: crate::server::DEFAULT_IO_TIMEOUT,
        }
    }
}

/// What the broker decided about a Hello that passed the transport's checks.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct HelloAccept {
    /// Unique for the broker's lifetime; diagnostics only.
    pub session_id: NonZeroU64,
    /// See `logicontrol_protocol::ipc::hello::pack_version`.
    pub broker_version: u32,
    /// Broker capability bits (none defined in 2.0).
    pub capabilities: u64,
}

/// A Hello refused by the broker (for example `EmergencyStopLatched`).
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct HelloRefusal {
    /// A non-`Ok` status.
    pub status: ResultCode,
    pub body: ErrorBody,
}

/// Why a session ended. Every variant means "drop the connection now"; any
/// reply the protocol requires has already been sent.
#[derive(Debug)]
pub enum SessionEnd {
    /// The client disconnected.
    Disconnected,
    /// No complete Hello within [`SessionConfig::hello_deadline`].
    HelloTimeout,
    /// The first frame was not a well-formed Hello (answered with `ProtocolError`).
    HelloMissing,
    /// Hello was refused with this status (`VersionMismatch`, `WrongRole`,
    /// `DeviceFull`, or the broker's own refusal).
    HelloRefused(ResultCode),
    /// A payload or reply did not move within [`SessionConfig::io_timeout`].
    Timeout,
    /// The connection's canceller was used (broker shutdown).
    Cancelled,
    /// Receiver rules 1 to 3.
    Closed(Violation),
    /// The protocol-error limit was reached.
    TooManyProtocolErrors,
    /// Any other I/O failure.
    Io(io::Error),
}

impl fmt::Display for SessionEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disconnected => f.write_str("client disconnected"),
            Self::HelloTimeout => f.write_str("no Hello within the deadline"),
            Self::HelloMissing => f.write_str("the first request was not a valid Hello"),
            Self::HelloRefused(status) => write!(f, "Hello refused with {status}"),
            Self::Timeout => f.write_str("I/O deadline passed"),
            Self::Cancelled => f.write_str("connection cancelled"),
            Self::Closed(v) => write!(f, "protocol violation: {v}"),
            Self::TooManyProtocolErrors => f.write_str("too many protocol errors"),
            Self::Io(error) => write!(f, "pipe I/O failed: {error}"),
        }
    }
}

impl std::error::Error for SessionEnd {}

impl From<WriteError> for SessionEnd {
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

/// A server connection driven through the uniform handler skeleton.
///
/// ```text
/// let mut session = ServerSession::new(connection, SessionConfig::default());
/// let (hello, _response) = session.handshake(|hello| broker.admit(hello))?;
/// loop {
///     let request = session.next_request()?;          // rules 1-5 handled
///     match decode(request.header.opcode, &request.payload) {
///         Err(shape) => session.reply_malformed(&request.header, status, &body)?, // counted
///         Ok(message) => match broker.handle(message) {
///             Ok(payload) => session.reply(&request.header, &payload)?,
///             Err((status, body)) => session.reply_error(&request.header, status, &body)?,
///         },
///     }
///     if request.header.opcode == opcode::GOODBYE { break; }
/// }
/// ```
pub struct ServerSession {
    conn: ServerConnection,
    config: SessionConfig,
    protocol_errors: u32,
    hello: Option<HelloRequest>,
}

impl fmt::Debug for ServerSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerSession")
            .field("conn", &self.conn)
            .field("protocol_errors", &self.protocol_errors)
            .field("hello", &self.hello)
            .finish()
    }
}

impl ServerSession {
    pub fn new(mut conn: ServerConnection, config: SessionConfig) -> Self {
        conn.set_io_timeout(config.io_timeout);
        Self {
            conn,
            config,
            protocol_errors: 0,
            hello: None,
        }
    }

    pub fn connection(&self) -> &ServerConnection {
        &self.conn
    }

    pub fn connection_mut(&mut self) -> &mut ServerConnection {
        &mut self.conn
    }

    pub fn into_connection(self) -> ServerConnection {
        self.conn
    }

    /// Protocol errors counted so far.
    pub fn protocol_errors(&self) -> u32 {
        self.protocol_errors
    }

    /// The accepted Hello, once the handshake succeeded.
    pub fn hello(&self) -> Option<&HelloRequest> {
        self.hello.as_ref()
    }

    /// Receives the first frame, which must be a Hello arriving within the
    /// hello deadline, and answers it.
    ///
    /// The transport refuses, in this order: a non-Hello or malformed first
    /// frame (`ProtocolError`), `proto_major != 2` (`VersionMismatch`), a role
    /// that is not this pipe's (`WrongRole`), and a connection beyond the
    /// role's cap (`DeviceFull`). Only then is `admit` asked; its refusal is
    /// sent as is. On acceptance the response carries
    /// `negotiated_minor = min(client, broker)`, the role's max payload, the
    /// heartbeat and lease constants, and `admit`'s session ID and version.
    pub fn handshake(
        &mut self,
        admit: impl FnOnce(&HelloRequest) -> Result<HelloAccept, HelloRefusal>,
    ) -> Result<(HelloRequest, HelloResponse), SessionEnd> {
        let deadline = Instant::now() + self.config.hello_deadline;
        let frame = match self.conn.read_frame_until(Some(deadline), Some(deadline)) {
            Ok(frame) => frame,
            Err(ReadError::Timeout) => return Err(SessionEnd::HelloTimeout),
            Err(ReadError::Refused(_)) => return Err(SessionEnd::HelloMissing),
            Err(other) => return Err(map_read(other)),
        };
        let header = frame.header;
        if header.opcode != opcode::HELLO {
            self.refuse(
                &header,
                ResultCode::ProtocolError,
                ErrorKind::MalformedRequest,
                "Hello must be the first request on a connection",
            )?;
            return Err(SessionEnd::HelloMissing);
        }
        let hello = match HelloRequest::decode(&frame.payload) {
            Ok(hello) => hello,
            Err(error) => {
                self.refuse(
                    &header,
                    ResultCode::ProtocolError,
                    ErrorKind::MalformedRequest,
                    &format!("Hello payload: {error}"),
                )?;
                return Err(SessionEnd::HelloMissing);
            }
        };
        if hello.proto_major != PROTOCOL_MAJOR {
            let message = format!(
                "client speaks protocol {}, broker speaks {PROTOCOL_MAJOR}.{PROTOCOL_MINOR}",
                hello.proto_major
            );
            self.refuse(
                &header,
                ResultCode::VersionMismatch,
                ErrorKind::Unspecified,
                &message,
            )?;
            return Err(SessionEnd::HelloRefused(ResultCode::VersionMismatch));
        }
        if hello.role() != Some(self.conn.role()) {
            let message = format!(
                "Hello names role {} but this is the {} pipe",
                hello.role,
                self.conn.role().pipe_suffix()
            );
            self.refuse(
                &header,
                ResultCode::WrongRole,
                ErrorKind::UnsupportedOperation,
                &message,
            )?;
            return Err(SessionEnd::HelloRefused(ResultCode::WrongRole));
        }
        if self.conn.over_capacity() {
            let message = format!(
                "the {} pipe allows {} connections",
                self.conn.role().pipe_suffix(),
                self.conn.role().max_connections()
            );
            self.refuse(
                &header,
                ResultCode::DeviceFull,
                ErrorKind::Unspecified,
                &message,
            )?;
            return Err(SessionEnd::HelloRefused(ResultCode::DeviceFull));
        }
        match admit(&hello) {
            Ok(accept) => {
                // PROTOCOL_MINOR is 0 today, which makes `min` look redundant.
                #[allow(clippy::unnecessary_min_or_max)]
                let negotiated_minor = hello.proto_minor.min(PROTOCOL_MINOR);
                let response = HelloResponse {
                    negotiated_minor,
                    max_payload: self.conn.role().max_payload(),
                    session_id: accept.session_id.get(),
                    capabilities: accept.capabilities,
                    heartbeat_ms: HEARTBEAT_MS,
                    lease_ms: OWNER_LEASE_MS,
                    broker_version: accept.broker_version,
                };
                self.conn
                    .reply(&header, ResultCode::Ok, &response.encode())?;
                self.hello = Some(hello);
                Ok((hello, response))
            }
            Err(refusal) => {
                let status = if refusal.status.is_ok() {
                    ResultCode::InternalError
                } else {
                    refusal.status
                };
                self.conn.reply_error(&header, status, &refusal.body)?;
                Err(SessionEnd::HelloRefused(status))
            }
        }
    }

    fn refuse(
        &mut self,
        header: &FrameHeader,
        status: ResultCode,
        kind: ErrorKind,
        message: &str,
    ) -> Result<(), SessionEnd> {
        let body = ErrorBody::new(kind, "", message);
        self.conn.reply_error(header, status, &body)?;
        Ok(())
    }

    /// Blocks for the next valid request (rules 1 to 5 passed). Violations are
    /// answered and counted; a second Hello is answered with `ProtocolError`
    /// and counted. Returns [`SessionEnd`] when the connection must close.
    ///
    /// Blocks until the client sends, disconnects, or the connection's
    /// canceller is used (there is no idle timeout in v2).
    pub fn next_request(&mut self) -> Result<Frame, SessionEnd> {
        loop {
            match self.conn.read_frame(None) {
                Ok(frame) if frame.header.opcode == opcode::HELLO => {
                    let body = ErrorBody::new(
                        ErrorKind::MalformedRequest,
                        "",
                        "a second Hello on a connection is a protocol error",
                    );
                    self.reply_malformed(&frame.header, ResultCode::ProtocolError, &body)?;
                }
                Ok(frame) => return Ok(frame),
                Err(ReadError::Refused(_)) => self.count_protocol_error()?,
                Err(other) => return Err(map_read(other)),
            }
        }
    }

    /// Replies `Ok` with an opcode-specific payload (possibly empty).
    pub fn reply(&mut self, request: &FrameHeader, payload: &[u8]) -> Result<(), SessionEnd> {
        self.conn.reply(request, ResultCode::Ok, payload)?;
        Ok(())
    }

    /// Replies with a value error (`InvalidArgument`, `NotFound`, ...). Does
    /// not count as a protocol error.
    pub fn reply_error(
        &mut self,
        request: &FrameHeader,
        status: ResultCode,
        body: &ErrorBody,
    ) -> Result<(), SessionEnd> {
        self.conn.reply_error(request, status, body)?;
        Ok(())
    }

    /// Replies to a payload whose shape is wrong (rule 6: `ProtocolError` for
    /// binary payloads, `InvalidArgument`/`MalformedRequest` for JSON) and
    /// counts it. Returns [`SessionEnd::TooManyProtocolErrors`] after replying
    /// when the limit is reached.
    pub fn reply_malformed(
        &mut self,
        request: &FrameHeader,
        status: ResultCode,
        body: &ErrorBody,
    ) -> Result<(), SessionEnd> {
        self.conn.reply_error(request, status, body)?;
        self.count_protocol_error()
    }

    fn count_protocol_error(&mut self) -> Result<(), SessionEnd> {
        self.protocol_errors = self.protocol_errors.saturating_add(1);
        if self.protocol_errors >= self.config.max_protocol_errors {
            Err(SessionEnd::TooManyProtocolErrors)
        } else {
            Ok(())
        }
    }
}

fn map_read(error: ReadError) -> SessionEnd {
    match error {
        ReadError::Disconnected => SessionEnd::Disconnected,
        ReadError::Timeout => SessionEnd::Timeout,
        ReadError::Cancelled => SessionEnd::Cancelled,
        ReadError::Closed(v) => SessionEnd::Closed(v),
        // Callers handle Refused themselves; treat a stray one as closing.
        ReadError::Refused(v) => SessionEnd::Closed(v),
        ReadError::Io(error) => SessionEnd::Io(error),
    }
}
