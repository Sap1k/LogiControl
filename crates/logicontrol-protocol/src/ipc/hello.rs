// SPDX-License-Identifier: GPL-3.0-or-later

//! Hello (`0x0001`) request and response payloads, 40 bytes each.

use super::payload::{PayloadError, expect_len, expect_zero};
use super::{Arch, PROTOCOL_MAJOR, Role};
use crate::wire::{put_u16, put_u32, put_u64, u16_at, u32_at, u64_at};

/// Length of both Hello payloads.
pub const HELLO_LEN: usize = 40;
/// Length of the build ID (a git commit SHA-1).
pub const BUILD_ID_LEN: usize = 20;

/// Packs a version as `major << 24 | minor << 16 | patch`.
pub const fn pack_version(major: u8, minor: u8, patch: u16) -> u32 {
    ((major as u32) << 24) | ((minor as u32) << 16) | patch as u32
}

/// Unpacks a version packed by [`pack_version`].
pub const fn unpack_version(version: u32) -> (u8, u8, u16) {
    ((version >> 24) as u8, (version >> 16) as u8, version as u16)
}

/// Hello request payload.
///
/// | Offset | Size | Field |
/// |---|---|---|
/// | 0 | 2 | proto_major |
/// | 2 | 2 | proto_minor |
/// | 4 | 1 | role |
/// | 5 | 1 | arch |
/// | 6 | 2 | reserved, zero |
/// | 8 | 8 | capabilities |
/// | 16 | 4 | client_version |
/// | 20 | 20 | build_id |
///
/// `proto_major`, `role` and `arch` are kept raw so the broker can answer a
/// wrong major with `VersionMismatch` and a wrong role with `WrongRole`
/// instead of a generic protocol error; [`Self::role`] and [`Self::arch`]
/// interpret them.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct HelloRequest {
    /// Must be 2; anything else is answered with `VersionMismatch`.
    pub proto_major: u16,
    /// Highest minor version the client speaks.
    pub proto_minor: u16,
    /// [`Role`] as `u8` (1 provider, 2 control).
    pub role: u8,
    /// [`Arch`] as `u8` (1 x86, 2 x64, 3 arm64); diagnostics only.
    pub arch: u8,
    /// Capability bits; none are defined in 2.0 and unknown bits are ignored.
    pub capabilities: u64,
    /// See [`pack_version`].
    pub client_version: u32,
    /// Git commit SHA-1, or zeros when unknown.
    pub build_id: [u8; BUILD_ID_LEN],
}

impl HelloRequest {
    /// A request for this protocol version.
    pub const fn new(
        role: Role,
        arch: Arch,
        proto_minor: u16,
        client_version: u32,
        build_id: [u8; BUILD_ID_LEN],
    ) -> Self {
        Self {
            proto_major: PROTOCOL_MAJOR,
            proto_minor,
            // `as` because `u8::from` is not const; the values are the `repr(u8)` discriminants.
            role: role as u8,
            arch: arch as u8,
            capabilities: 0,
            client_version,
            build_id,
        }
    }

    /// The role, or `None` for an unknown value.
    pub fn role(&self) -> Option<Role> {
        Role::try_from(self.role).ok()
    }

    /// The architecture, or `None` for an unknown value.
    pub fn arch(&self) -> Option<Arch> {
        Arch::try_from(self.arch).ok()
    }

    /// Encodes the 40-byte payload.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HELLO_LEN);
        put_u16(&mut out, self.proto_major);
        put_u16(&mut out, self.proto_minor);
        out.push(self.role);
        out.push(self.arch);
        put_u16(&mut out, 0);
        put_u64(&mut out, self.capabilities);
        put_u32(&mut out, self.client_version);
        out.extend_from_slice(&self.build_id);
        out
    }

    /// Strict shape check: exactly 40 bytes, reserved zero.
    pub fn decode(bytes: &[u8]) -> Result<Self, PayloadError> {
        expect_len(bytes, HELLO_LEN)?;
        expect_zero(u32::from(u16_at(bytes, 6)))?;
        let mut build_id = [0u8; BUILD_ID_LEN];
        build_id.copy_from_slice(&bytes[20..40]);
        Ok(Self {
            proto_major: u16_at(bytes, 0),
            proto_minor: u16_at(bytes, 2),
            role: bytes[4],
            arch: bytes[5],
            capabilities: u64_at(bytes, 8),
            client_version: u32_at(bytes, 16),
            build_id,
        })
    }
}

/// Hello response payload.
///
/// | Offset | Size | Field |
/// |---|---|---|
/// | 0 | 2 | negotiated_minor |
/// | 2 | 2 | reserved, zero |
/// | 4 | 4 | max_payload |
/// | 8 | 8 | session_id (non-zero) |
/// | 16 | 8 | broker capabilities |
/// | 24 | 2 | heartbeat_ms |
/// | 26 | 2 | lease_ms |
/// | 28 | 4 | broker_version |
/// | 32 | 8 | reserved, zero |
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct HelloResponse {
    /// `min(client minor, broker minor)`.
    pub negotiated_minor: u16,
    /// Largest payload allowed on this connection, in bytes.
    pub max_payload: u32,
    /// Non-zero, unique for the broker's lifetime; diagnostics only.
    pub session_id: u64,
    /// Broker capability bits; none are defined in 2.0.
    pub capabilities: u64,
    /// Heartbeat interval in milliseconds (100).
    pub heartbeat_ms: u16,
    /// Owner lease in milliseconds (350).
    pub lease_ms: u16,
    /// See [`pack_version`].
    pub broker_version: u32,
}

impl HelloResponse {
    /// Encodes the 40-byte payload.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HELLO_LEN);
        put_u16(&mut out, self.negotiated_minor);
        put_u16(&mut out, 0);
        put_u32(&mut out, self.max_payload);
        put_u64(&mut out, self.session_id);
        put_u64(&mut out, self.capabilities);
        put_u16(&mut out, self.heartbeat_ms);
        put_u16(&mut out, self.lease_ms);
        put_u32(&mut out, self.broker_version);
        put_u64(&mut out, 0);
        out
    }

    /// Strict shape check: exactly 40 bytes, reserved fields zero, session ID non-zero.
    pub fn decode(bytes: &[u8]) -> Result<Self, PayloadError> {
        expect_len(bytes, HELLO_LEN)?;
        expect_zero(u32::from(u16_at(bytes, 2)))?;
        if u64_at(bytes, 32) != 0 {
            return Err(PayloadError::ReservedNotZero);
        }
        let session_id = u64_at(bytes, 8);
        if session_id == 0 {
            return Err(PayloadError::FieldOutOfRange {
                field: "session_id",
            });
        }
        Ok(Self {
            negotiated_minor: u16_at(bytes, 0),
            max_payload: u32_at(bytes, 4),
            session_id,
            capabilities: u64_at(bytes, 16),
            heartbeat_ms: u16_at(bytes, 24),
            lease_ms: u16_at(bytes, 26),
            broker_version: u32_at(bytes, 28),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_packing() {
        assert_eq!(pack_version(0, 3, 0), 0x0003_0000);
        assert_eq!(pack_version(1, 2, 0x0304), 0x0102_0304);
        assert_eq!(unpack_version(0x0102_0304), (1, 2, 0x0304));
    }

    #[test]
    fn hello_rejects_reserved_and_length() {
        let request = HelloRequest::new(Role::Provider, Arch::X86, 0, 0, [0; 20]);
        let mut bytes = request.encode();
        assert_eq!(HelloRequest::decode(&bytes), Ok(request));
        bytes[6] = 1;
        assert_eq!(
            HelloRequest::decode(&bytes),
            Err(PayloadError::ReservedNotZero)
        );
        assert_eq!(
            HelloRequest::decode(&bytes[..39]),
            Err(PayloadError::WrongLength {
                expected: 40,
                actual: 39
            })
        );
        // Unknown role and arch values decode; interpreting them is the broker's job.
        let odd = HelloRequest {
            role: 9,
            arch: 0,
            proto_major: 3,
            ..request
        };
        let decoded = HelloRequest::decode(&odd.encode()).unwrap();
        assert_eq!(decoded.role(), None);
        assert_eq!(decoded.arch(), None);
        assert_eq!(decoded.proto_major, 3);
    }
}
