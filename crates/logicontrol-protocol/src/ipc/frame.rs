// SPDX-License-Identifier: GPL-3.0-or-later

//! The 32-byte IPC v2 frame header and the receiver rules of `docs/ipc-v2.md`.
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 4 | magic `LCv2` |
//! | 4 | 2 | major (2) |
//! | 6 | 2 | minor |
//! | 8 | 2 | opcode |
//! | 10 | 2 | flags (`RESPONSE`, `ERROR`) |
//! | 12 | 4 | payload_len |
//! | 16 | 8 | request_id |
//! | 24 | 4 | status (`ResultCode` as i32) |
//! | 28 | 4 | reserved, zero |
//!
//! [`check_request_header`] applies receiver rules 1 to 4 in the documented
//! order except request-ID ordering, which needs per-connection state and is
//! done by [`RequestIdTracker`] (or by [`RequestHeaderValidator`], which
//! combines both). [`check_opcode`] is rule 5. Rule 6 is the payload decoders'.

use super::{
    FrameFlags, HEADER_LEN, MAGIC, PROTOCOL_MAJOR, PROTOCOL_MINOR, ResultCode, Role, opcode,
};
use crate::wire::{u16_at, u32_at, u64_at};
use std::fmt;

/// A decoded frame header. Field meanings follow `docs/ipc-v2.md`; this type
/// itself enforces nothing, the `check_*` functions do.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct FrameHeader {
    /// Protocol major version (2).
    pub major: u16,
    /// Protocol minor version of the sender.
    pub minor: u16,
    /// Operation; see [`super::opcode`].
    pub opcode: u16,
    /// Raw [`FrameFlags`] bits; zero in requests.
    pub flags: u16,
    /// Bytes following the header; at most the role's maximum.
    pub payload_len: u32,
    /// Non-zero and strictly increasing per connection; echoed in the response.
    pub request_id: u64,
    /// `ResultCode` as `i32`; zero in requests.
    pub status: i32,
    /// Must be zero.
    pub reserved: u32,
}

impl FrameHeader {
    /// A request header for this protocol version (flags, status and reserved zero).
    pub const fn request(opcode: u16, payload_len: u32, request_id: u64) -> Self {
        Self {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
            opcode,
            flags: 0,
            payload_len,
            request_id,
            status: 0,
            reserved: 0,
        }
    }

    /// A response header echoing `request_id` and `opcode`. Sets `RESPONSE`,
    /// and `ERROR` exactly when `status` is not `Ok` (the payload is then an error body).
    pub const fn response(
        opcode: u16,
        request_id: u64,
        status: ResultCode,
        payload_len: u32,
    ) -> Self {
        let flags = if status.is_ok() {
            FrameFlags::RESPONSE
        } else {
            FrameFlags::RESPONSE.union(FrameFlags::ERROR)
        };
        Self {
            major: PROTOCOL_MAJOR,
            minor: PROTOCOL_MINOR,
            opcode,
            flags: flags.bits(),
            payload_len,
            request_id,
            // `as` because `i32::from` is not const; this is the `repr(i32)` discriminant.
            status: status as i32,
            reserved: 0,
        }
    }

    /// Encodes the header. The magic is always `LCv2`.
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0..4].copy_from_slice(&MAGIC);
        out[4..6].copy_from_slice(&self.major.to_le_bytes());
        out[6..8].copy_from_slice(&self.minor.to_le_bytes());
        out[8..10].copy_from_slice(&self.opcode.to_le_bytes());
        out[10..12].copy_from_slice(&self.flags.to_le_bytes());
        out[12..16].copy_from_slice(&self.payload_len.to_le_bytes());
        out[16..24].copy_from_slice(&self.request_id.to_le_bytes());
        out[24..28].copy_from_slice(&self.status.to_le_bytes());
        out[28..32].copy_from_slice(&self.reserved.to_le_bytes());
        out
    }

    /// Decodes the fields after checking only the magic.
    pub fn decode(bytes: &[u8; HEADER_LEN]) -> Result<Self, HeaderError> {
        if bytes[0..4] != MAGIC {
            return Err(HeaderError::BadMagic);
        }
        Ok(Self::decode_fields(bytes))
    }

    fn decode_fields(bytes: &[u8; HEADER_LEN]) -> Self {
        Self {
            major: u16_at(bytes, 4),
            minor: u16_at(bytes, 6),
            opcode: u16_at(bytes, 8),
            flags: u16_at(bytes, 10),
            payload_len: u32_at(bytes, 12),
            request_id: u64_at(bytes, 16),
            status: u32_at(bytes, 24) as i32,
            reserved: u32_at(bytes, 28),
        }
    }

    /// Whether the `RESPONSE` flag is set.
    pub const fn is_response(&self) -> bool {
        FrameFlags::from_bits_retain(self.flags).contains(FrameFlags::RESPONSE)
    }

    /// Whether the `ERROR` flag is set (the payload is an error body).
    pub const fn is_error(&self) -> bool {
        FrameFlags::from_bits_retain(self.flags).contains(FrameFlags::ERROR)
    }
}

/// A header that violates the receiver rules.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum HeaderError {
    /// Rule 1: close the connection without replying.
    BadMagic,
    /// Rule 2: reply `VersionMismatch` (with an error body) and close.
    MajorMismatch {
        /// The major version received.
        major: u16,
    },
    /// Rule 3: reply `ProtocolError` and close. Never read the payload.
    PayloadTooLarge {
        /// Declared payload length in bytes.
        payload_len: u32,
        /// The role's limit in bytes.
        max: u32,
    },
    /// Rule 4: a request with non-zero flags.
    RequestFlagsNotZero {
        /// The flags received.
        flags: u16,
    },
    /// Rule 4: request ID zero.
    ZeroRequestId,
    /// Rule 4: request ID not greater than the previous one on this connection.
    RequestIdNotIncreasing {
        /// The request ID received.
        request_id: u64,
        /// The last accepted request ID.
        previous: u64,
    },
    /// Rule 4: a request with non-zero status.
    RequestStatusNotZero {
        /// The status received.
        status: i32,
    },
    /// Rule 4: non-zero reserved field.
    ReservedNotZero {
        /// The reserved word received.
        reserved: u32,
    },
    /// Response: flag bits outside `RESPONSE | ERROR`, `RESPONSE` missing, or
    /// `ERROR` not set exactly when `status != Ok`.
    ResponseFlagsInvalid {
        /// The flags received.
        flags: u16,
    },
    /// Response: `status` is not a known `ResultCode`.
    UnknownStatus {
        /// The status received.
        status: i32,
    },
    /// Response: opcode or request ID do not echo the request.
    ResponseMismatch,
}

impl HeaderError {
    /// The status to reply with, or `None` when the receiver must close
    /// without replying (bad magic, and every response-side error).
    pub const fn reply_status(&self) -> Option<ResultCode> {
        match self {
            Self::BadMagic
            | Self::ResponseFlagsInvalid { .. }
            | Self::UnknownStatus { .. }
            | Self::ResponseMismatch => None,
            Self::MajorMismatch { .. } => Some(ResultCode::VersionMismatch),
            Self::PayloadTooLarge { .. }
            | Self::RequestFlagsNotZero { .. }
            | Self::ZeroRequestId
            | Self::RequestIdNotIncreasing { .. }
            | Self::RequestStatusNotZero { .. }
            | Self::ReservedNotZero { .. } => Some(ResultCode::ProtocolError),
        }
    }

    /// Whether the connection must be closed (after the reply, if any).
    /// Rule 4 errors only count toward the three-protocol-error limit.
    pub const fn closes_connection(&self) -> bool {
        !matches!(
            self,
            Self::RequestFlagsNotZero { .. }
                | Self::ZeroRequestId
                | Self::RequestIdNotIncreasing { .. }
                | Self::RequestStatusNotZero { .. }
                | Self::ReservedNotZero { .. }
        )
    }

    /// Whether the receiver may still read and discard the payload to stay in
    /// sync. False when the payload length itself is not trustworthy.
    pub const fn payload_is_readable(&self) -> bool {
        !self.closes_connection()
    }
}

impl fmt::Display for HeaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadMagic => f.write_str("bad frame magic"),
            Self::MajorMismatch { major } => write!(f, "protocol major {major} is not 2"),
            Self::PayloadTooLarge { payload_len, max } => {
                write!(
                    f,
                    "payload of {payload_len} bytes exceeds the {max}-byte limit"
                )
            }
            Self::RequestFlagsNotZero { flags } => {
                write!(f, "request flags {flags:#06x} are not zero")
            }
            Self::ZeroRequestId => f.write_str("request ID is zero"),
            Self::RequestIdNotIncreasing {
                request_id,
                previous,
            } => write!(f, "request ID {request_id} does not exceed {previous}"),
            Self::RequestStatusNotZero { status } => {
                write!(f, "request status {status} is not zero")
            }
            Self::ReservedNotZero { reserved } => {
                write!(f, "reserved header field {reserved:#x} is not zero")
            }
            Self::ResponseFlagsInvalid { flags } => {
                write!(f, "invalid response flags {flags:#06x}")
            }
            Self::UnknownStatus { status } => write!(f, "unknown result code {status}"),
            Self::ResponseMismatch => f.write_str("response does not echo the request"),
        }
    }
}

impl std::error::Error for HeaderError {}

/// Applies receiver rules 1 to 4 (except request-ID ordering) to a request
/// header received on `role`'s pipe, in the documented order.
pub fn check_request_header(
    bytes: &[u8; HEADER_LEN],
    role: Role,
) -> Result<FrameHeader, HeaderError> {
    let header = FrameHeader::decode(bytes)?;
    if header.major != PROTOCOL_MAJOR {
        return Err(HeaderError::MajorMismatch {
            major: header.major,
        });
    }
    let max = role.max_payload();
    if header.payload_len > max {
        return Err(HeaderError::PayloadTooLarge {
            payload_len: header.payload_len,
            max,
        });
    }
    if header.flags != 0 {
        return Err(HeaderError::RequestFlagsNotZero {
            flags: header.flags,
        });
    }
    if header.request_id == 0 {
        return Err(HeaderError::ZeroRequestId);
    }
    if header.status != 0 {
        return Err(HeaderError::RequestStatusNotZero {
            status: header.status,
        });
    }
    if header.reserved != 0 {
        return Err(HeaderError::ReservedNotZero {
            reserved: header.reserved,
        });
    }
    Ok(header)
}

/// Checks a response header received on `role`'s pipe against the request it answers.
///
/// Enforces magic, major, the role's payload limit, `RESPONSE` set, no unknown
/// flag bits, `ERROR` set exactly when `status != Ok`, a known status, zero
/// reserved, and that opcode and request ID echo the request.
pub fn check_response_header(
    bytes: &[u8; HEADER_LEN],
    role: Role,
    request_opcode: u16,
    request_id: u64,
) -> Result<(FrameHeader, ResultCode), HeaderError> {
    let header = FrameHeader::decode(bytes)?;
    if header.major != PROTOCOL_MAJOR {
        return Err(HeaderError::MajorMismatch {
            major: header.major,
        });
    }
    let max = role.max_payload();
    if header.payload_len > max {
        return Err(HeaderError::PayloadTooLarge {
            payload_len: header.payload_len,
            max,
        });
    }
    let status = ResultCode::try_from(header.status).map_err(|_| HeaderError::UnknownStatus {
        status: header.status,
    })?;
    let flags_ok = FrameFlags::from_bits(header.flags).is_some()
        && header.is_response()
        && header.is_error() != status.is_ok();
    if !flags_ok {
        return Err(HeaderError::ResponseFlagsInvalid {
            flags: header.flags,
        });
    }
    if header.reserved != 0 {
        return Err(HeaderError::ReservedNotZero {
            reserved: header.reserved,
        });
    }
    if header.opcode != request_opcode || header.request_id != request_id {
        return Err(HeaderError::ResponseMismatch);
    }
    Ok((header, status))
}

/// Rule 5 failure.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum OpcodeError {
    /// The opcode belongs to the other role: reply `WrongRole`.
    WrongRole,
    /// The opcode is unknown: reply `Unsupported`.
    Unsupported,
}

impl OpcodeError {
    /// The status the broker replies with.
    pub const fn reply_status(self) -> ResultCode {
        match self {
            Self::WrongRole => ResultCode::WrongRole,
            Self::Unsupported => ResultCode::Unsupported,
        }
    }
}

/// Rule 5: whether `opcode` may be sent on `role`'s pipe.
pub const fn check_opcode(role: Role, opcode: u16) -> Result<(), OpcodeError> {
    let allowed = match role {
        Role::Provider => opcode::is_provider(opcode),
        Role::Control => opcode::is_control(opcode),
    };
    if allowed {
        Ok(())
    } else if opcode::is_provider(opcode) || opcode::is_control(opcode) {
        Err(OpcodeError::WrongRole)
    } else {
        Err(OpcodeError::Unsupported)
    }
}

/// Enforces "non-zero, strictly increasing per connection" for request IDs.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
pub struct RequestIdTracker {
    last: u64,
}

impl RequestIdTracker {
    /// A tracker that has accepted nothing yet.
    pub const fn new() -> Self {
        Self { last: 0 }
    }

    /// The last accepted request ID (zero before the first).
    pub const fn last(&self) -> u64 {
        self.last
    }

    /// Accepts `request_id` and remembers it, or rejects it without changing state.
    pub fn accept(&mut self, request_id: u64) -> Result<(), HeaderError> {
        if request_id == 0 {
            return Err(HeaderError::ZeroRequestId);
        }
        if request_id <= self.last {
            return Err(HeaderError::RequestIdNotIncreasing {
                request_id,
                previous: self.last,
            });
        }
        self.last = request_id;
        Ok(())
    }
}

/// Rules 1 to 5 for one connection: [`check_request_header`], then request-ID
/// ordering, then [`check_opcode`]. The request ID is remembered once the
/// header passes rules 1 to 4, even if the opcode is then refused, because
/// that request is answered.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct RequestHeaderValidator {
    role: Role,
    ids: RequestIdTracker,
}

/// Why [`RequestHeaderValidator::check`] refused a request.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum RequestRejection {
    /// Rules 1 to 4 failed.
    Header(HeaderError),
    /// The header is fine; reply with the opcode error's status. The payload
    /// must still be read (and discarded) to stay in sync.
    Opcode {
        /// The accepted header.
        header: FrameHeader,
        /// Why the opcode was refused.
        error: OpcodeError,
    },
}

impl RequestRejection {
    /// The status to reply with, or `None` to close without replying.
    pub const fn reply_status(&self) -> Option<ResultCode> {
        match self {
            Self::Header(error) => error.reply_status(),
            Self::Opcode { error, .. } => Some(error.reply_status()),
        }
    }
}

impl RequestHeaderValidator {
    /// A validator for a new connection on `role`'s pipe.
    pub const fn new(role: Role) -> Self {
        Self {
            role,
            ids: RequestIdTracker::new(),
        }
    }

    /// The pipe role this validator checks for.
    pub const fn role(&self) -> Role {
        self.role
    }

    /// Checks one request header; see the type documentation for the order.
    pub fn check(&mut self, bytes: &[u8; HEADER_LEN]) -> Result<FrameHeader, RequestRejection> {
        let header = check_request_header(bytes, self.role).map_err(RequestRejection::Header)?;
        self.ids
            .accept(header.request_id)
            .map_err(RequestRejection::Header)?;
        check_opcode(self.role, header.opcode)
            .map_err(|error| RequestRejection::Opcode { header, error })?;
        Ok(header)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_rules_apply_in_order() {
        let base = FrameHeader::request(opcode::HEARTBEAT, 0, 1);
        assert_eq!(
            check_request_header(&base.encode(), Role::Provider),
            Ok(base)
        );

        let mut bytes = base.encode();
        bytes[0] = b'X';
        // Bad magic wins over every later rule.
        bytes[4] = 9;
        assert_eq!(
            check_request_header(&bytes, Role::Provider),
            Err(HeaderError::BadMagic)
        );

        let wrong_major = FrameHeader {
            major: 3,
            payload_len: u32::MAX,
            ..base
        };
        assert_eq!(
            check_request_header(&wrong_major.encode(), Role::Provider),
            Err(HeaderError::MajorMismatch { major: 3 })
        );

        let oversize = FrameHeader {
            payload_len: 20 * 1024 + 1,
            flags: 1,
            ..base
        };
        assert_eq!(
            check_request_header(&oversize.encode(), Role::Provider),
            Err(HeaderError::PayloadTooLarge {
                payload_len: 20 * 1024 + 1,
                max: 20 * 1024
            })
        );
        assert!(check_request_header(&oversize_ok_for_control(), Role::Control).is_ok());

        for (header, expected) in [
            (
                FrameHeader { flags: 1, ..base },
                HeaderError::RequestFlagsNotZero { flags: 1 },
            ),
            (
                FrameHeader {
                    request_id: 0,
                    ..base
                },
                HeaderError::ZeroRequestId,
            ),
            (
                FrameHeader { status: 1, ..base },
                HeaderError::RequestStatusNotZero { status: 1 },
            ),
            (
                FrameHeader {
                    reserved: 1,
                    ..base
                },
                HeaderError::ReservedNotZero { reserved: 1 },
            ),
        ] {
            let error = check_request_header(&header.encode(), Role::Provider).unwrap_err();
            assert_eq!(error, expected);
            assert_eq!(error.reply_status(), Some(ResultCode::ProtocolError));
            assert!(!error.closes_connection());
        }
    }

    fn oversize_ok_for_control() -> [u8; HEADER_LEN] {
        FrameHeader::request(opcode::GET_OVERVIEW, 20 * 1024 + 1, 1).encode()
    }

    #[test]
    fn opcode_roles() {
        assert_eq!(check_opcode(Role::Provider, opcode::START_EFFECT), Ok(()));
        assert_eq!(
            check_opcode(Role::Provider, opcode::EMERGENCY_STOP),
            Err(OpcodeError::WrongRole)
        );
        assert_eq!(
            check_opcode(Role::Control, opcode::HEARTBEAT),
            Err(OpcodeError::WrongRole)
        );
        assert_eq!(
            check_opcode(Role::Control, 0x0F00),
            Err(OpcodeError::Unsupported)
        );
        assert_eq!(check_opcode(Role::Control, opcode::HELLO), Ok(()));
    }

    #[test]
    fn request_ids_must_increase() {
        let mut validator = RequestHeaderValidator::new(Role::Provider);
        let header = |id| FrameHeader::request(opcode::HEARTBEAT, 0, id).encode();
        assert!(validator.check(&header(5)).is_ok());
        assert_eq!(
            validator.check(&header(5)),
            Err(RequestRejection::Header(
                HeaderError::RequestIdNotIncreasing {
                    request_id: 5,
                    previous: 5
                }
            ))
        );
        assert!(validator.check(&header(6)).is_ok());
        // A wrong-role opcode still consumes its request ID.
        let wrong = FrameHeader::request(opcode::GET_OVERVIEW, 0, 7).encode();
        assert_eq!(
            validator.check(&wrong).unwrap_err().reply_status(),
            Some(ResultCode::WrongRole)
        );
        assert!(validator.check(&header(7)).is_err());
        assert!(validator.check(&header(8)).is_ok());
    }

    #[test]
    fn response_checks() {
        let ok = FrameHeader::response(opcode::SET_GAIN, 4, ResultCode::Ok, 0);
        assert_eq!(ok.flags, FrameFlags::RESPONSE.bits());
        assert_eq!(
            check_response_header(&ok.encode(), Role::Provider, opcode::SET_GAIN, 4),
            Ok((ok, ResultCode::Ok))
        );
        let err = FrameHeader::response(opcode::SET_GAIN, 4, ResultCode::InvalidArgument, 8);
        assert_eq!(err.flags, (FrameFlags::RESPONSE | FrameFlags::ERROR).bits());
        assert!(check_response_header(&err.encode(), Role::Provider, opcode::SET_GAIN, 4).is_ok());
        let bad_flags = FrameHeader {
            flags: FrameFlags::RESPONSE.bits(),
            ..err
        };
        assert_eq!(
            check_response_header(&bad_flags.encode(), Role::Provider, opcode::SET_GAIN, 4),
            Err(HeaderError::ResponseFlagsInvalid {
                flags: FrameFlags::RESPONSE.bits()
            })
        );
        assert_eq!(
            check_response_header(&ok.encode(), Role::Provider, opcode::SET_GAIN, 5),
            Err(HeaderError::ResponseMismatch)
        );
        let unknown = FrameHeader { status: 99, ..err };
        assert_eq!(
            check_response_header(&unknown.encode(), Role::Provider, opcode::SET_GAIN, 4),
            Err(HeaderError::UnknownStatus { status: 99 })
        );
    }
}
