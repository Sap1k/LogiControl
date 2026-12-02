// SPDX-License-Identifier: GPL-3.0-or-later

//! Why binding, accepting, reading or writing on the server side failed.

use crate::io::IoFailure;
use crate::win::io_from_code;
use logicontrol_protocol::ipc::frame::{FrameHeader, HeaderError, OpcodeError};
use std::io;

/// Why [`super::Listener::bind_first`] failed.
#[derive(Debug, thiserror::Error)]
pub enum BindError {
    /// The pipe name already exists: another broker (or a squatter) owns it.
    /// The broker exits with code 3.
    #[error("the pipe already exists; another broker is running")]
    AlreadyRunning,
    /// Any other failure (for example the user SID could not be read).
    #[error("cannot create the pipe: {0}")]
    Io(io::Error),
}

/// Why [`super::Listener::accept`] returned without a connection.
#[derive(Debug, thiserror::Error)]
pub enum AcceptError {
    /// The cancel token was raised.
    #[error("accept was cancelled")]
    Cancelled,
    /// Creating or connecting a pipe instance failed.
    #[error("accept failed: {0}")]
    Io(io::Error),
}

/// A request header that broke a receiver rule. The reply the rule requires
/// has already been sent by [`super::ServerConnection::read_frame`].
#[derive(Copy, Clone, Eq, PartialEq, Debug, thiserror::Error)]
pub enum Violation {
    /// Rules 1 to 4.
    #[error("{0}")]
    Header(HeaderError),
    /// Rule 5: `WrongRole` or `Unsupported`.
    #[error("{}", opcode_violation(.header, .error))]
    Opcode {
        /// The request header (valid apart from its opcode).
        header: FrameHeader,
        /// Which opcode rule it broke.
        error: OpcodeError,
    },
}

fn opcode_violation(header: &FrameHeader, error: &OpcodeError) -> String {
    match error {
        OpcodeError::WrongRole => {
            format!("opcode {:#06x} is not valid on this pipe", header.opcode)
        }
        OpcodeError::Unsupported => format!("unknown opcode {:#06x}", header.opcode),
    }
}

/// Why [`super::ServerConnection::read_frame`] did not return a frame.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// The client went away (end of file or broken pipe).
    #[error("the client disconnected")]
    Disconnected,
    /// The deadline passed. The stream may be out of sync: close the connection.
    #[error("the client did not send in time")]
    Timeout,
    /// The connection's canceller was used.
    #[error("the connection was cancelled")]
    Cancelled,
    /// Rules 1 to 3 (bad magic, major mismatch, oversize payload). Any reply
    /// the rule requires was sent; the connection must be closed now.
    #[error("protocol violation, connection closed: {0}")]
    Closed(Violation),
    /// Rules 4 and 5. The reply was sent and the payload discarded; the
    /// connection is still in sync. Counts as a protocol error.
    #[error("protocol violation, request refused: {0}")]
    Refused(Violation),
    /// Any other I/O failure; close the connection.
    #[error("pipe I/O failed: {0}")]
    Io(io::Error),
}

/// Why a write failed. After any of these the connection is unusable.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    /// The client went away (broken pipe).
    #[error("the client disconnected")]
    Disconnected,
    /// The client did not read the reply within the I/O timeout.
    #[error("the client did not read the reply in time")]
    Timeout,
    /// The connection's canceller was used.
    #[error("the connection was cancelled")]
    Cancelled,
    /// The payload exceeds the role's maximum; nothing was written.
    #[error("reply payload of {len} bytes exceeds the {max}-byte limit")]
    PayloadTooLarge {
        /// The payload length in bytes.
        len: usize,
        /// The role's maximum payload in bytes.
        max: u32,
    },
    /// Any other I/O failure.
    #[error("pipe I/O failed: {0}")]
    Io(io::Error),
}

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
            error @ WriteError::PayloadTooLarge { .. } => {
                Self::Io(io::Error::other(error.to_string()))
            }
            WriteError::Io(error) => Self::Io(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opcode_violations_name_the_opcode() {
        let header = FrameHeader::request(0x0F00, 0, 1);
        assert_eq!(
            Violation::Opcode {
                header,
                error: OpcodeError::Unsupported
            }
            .to_string(),
            "unknown opcode 0x0f00"
        );
        assert_eq!(
            Violation::Opcode {
                header,
                error: OpcodeError::WrongRole
            }
            .to_string(),
            "opcode 0x0f00 is not valid on this pipe"
        );
        assert_eq!(
            ReadError::from(WriteError::PayloadTooLarge { len: 9, max: 8 }).to_string(),
            "pipe I/O failed: reply payload of 9 bytes exceeds the 8-byte limit"
        );
    }
}
