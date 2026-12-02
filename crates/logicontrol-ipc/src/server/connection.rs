// SPDX-License-Identifier: GPL-3.0-or-later

//! One accepted connection: bounded frame I/O with receiver rules 1 to 5, and
//! the client process lookup.

use super::cancel::ConnectionCanceller;
use super::error::{ReadError, Violation, WriteError};
use super::listener::Instance;
use crate::io::IoFailure;
use crate::security::{SecurityReport, inspect};
use crate::win::{RawHandleExt, io_error, own};
use logicontrol_protocol::ipc::error_body::ErrorBody;
use logicontrol_protocol::ipc::frame::{FrameHeader, RequestHeaderValidator, RequestRejection};
use logicontrol_protocol::ipc::{ErrorKind, HEADER_LEN, ResultCode, Role};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::System::Pipes::GetNamedPipeClientProcessId;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::core::PWSTR;

/// Default bound on reading a payload once its header has arrived, and on
/// writing a reply (a client that stops reading cannot block a handler forever).
pub(crate) const DEFAULT_IO_TIMEOUT: Duration =
    Duration::from_millis(logicontrol_protocol::ipc::limits::CONTROL_REQUEST_DEADLINE_MS as u64);

/// One request frame.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct Frame {
    /// The validated request header.
    pub header: FrameHeader,
    /// Exactly `header.payload_len` bytes.
    pub payload: Vec<u8>,
}

/// One accepted client. Reads requests and writes responses; dropping it
/// closes the pipe instance (data already written stays readable by the client).
pub struct ServerConnection {
    /// Owns the handle (through `instance.shared`) and the overlapped state;
    /// no ConnectNamedPipe is outstanding.
    instance: Instance,
    role: Role,
    validator: RequestHeaderValidator,
    io_timeout: Duration,
    live: Arc<AtomicU32>,
    over_capacity: bool,
    broken: bool,
}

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
    pub(super) fn new(
        instance: Instance,
        role: Role,
        live: Arc<AtomicU32>,
        over_capacity: bool,
    ) -> Self {
        Self {
            instance,
            role,
            validator: RequestHeaderValidator::new(role),
            io_timeout: DEFAULT_IO_TIMEOUT,
            live,
            over_capacity,
            broken: false,
        }
    }

    /// The pipe's role.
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

    /// See [`Self::set_io_timeout`].
    pub fn io_timeout(&self) -> Duration {
        self.io_timeout
    }

    /// A handle that cancels this connection's I/O from another thread.
    pub fn canceller(&self) -> ConnectionCanceller {
        ConnectionCanceller(Arc::clone(&self.instance.shared))
    }

    /// Reads exactly `buf.len()` bytes, honouring the cancel flag.
    fn read_exact(&mut self, buf: &mut [u8], deadline: Option<Instant>) -> Result<(), IoFailure> {
        let Instance {
            shared, raw, io, ..
        } = &mut self.instance;
        io.read_exact(*raw, buf, deadline, Some(&shared.cancelled))
    }

    /// Writes all of `bytes`, honouring the cancel flag.
    fn write_all(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), IoFailure> {
        let Instance {
            shared, raw, io, ..
        } = &mut self.instance;
        io.write_all(*raw, bytes, Some(deadline), Some(&shared.cancelled))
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
        self.read_exact(&mut bytes, header_deadline)?;
        let payload_deadline = payload_deadline.unwrap_or_else(|| Instant::now() + self.io_timeout);
        match self.validator.check(&bytes) {
            Ok(header) => {
                // Rule 3 passed, so payload_len <= the role's maximum.
                let mut payload = vec![0u8; header.payload_len as usize];
                self.read_exact(&mut payload, Some(payload_deadline))?;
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
            self.read_exact(&mut scratch[..n], Some(deadline))?;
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
        let result = self.write_all(&bytes, deadline);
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
        unsafe { GetNamedPipeClientProcessId(self.instance.raw, &mut pid) }
            .map_err(|e| io_error(&e))?;
        Ok(pid)
    }

    /// The client's full Win32 image path, for profile matching only (not an
    /// authorization check).
    pub fn client_image_path(&self) -> io::Result<PathBuf> {
        process_image_path(self.client_process_id()?)
    }

    /// The pipe's security as the kernel holds it.
    pub fn security_report(&self) -> io::Result<SecurityReport> {
        inspect(self.instance.raw)
    }

    /// Unvalidated read for the scripted test server.
    #[cfg(feature = "testing")]
    pub(crate) fn read_raw(
        &mut self,
        buf: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<(), IoFailure> {
        self.read_exact(buf, deadline)
    }

    /// Unvalidated write for the scripted test server.
    #[cfg(feature = "testing")]
    pub(crate) fn write_raw(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), IoFailure> {
        self.write_all(bytes, deadline)
    }

    /// Closes the connection. Equivalent to dropping it.
    pub fn close(self) {}
}

impl Drop for ServerConnection {
    fn drop(&mut self) {
        // Closing (without DisconnectNamedPipe) lets the client still read any
        // reply already written, then see end of file.
        self.instance.shared.close();
        self.live.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `QueryFullProcessImageNameW`.
fn process_image_path(pid: u32) -> io::Result<PathBuf> {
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
