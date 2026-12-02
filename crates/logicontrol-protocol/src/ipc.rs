// SPDX-License-Identifier: GPL-3.0-or-later

//! IPC v2 constants, opcodes, result codes and error kinds.
//!
//! The normative description is `docs/ipc-v2.md`. This module holds the
//! numeric values (append-only: never renumber); the frame, Hello,
//! error-body and provider-message codecs are its submodules.

pub mod error_body;
pub mod frame;
pub mod hello;
pub mod payload;
pub mod provider;

use bitflags::bitflags;
use num_enum::{FromPrimitive, IntoPrimitive, TryFromPrimitive};

/// First four bytes of every frame: ASCII `LCv2`.
pub const MAGIC: [u8; 4] = *b"LCv2";
pub const PROTOCOL_MAJOR: u16 = 2;
pub const PROTOCOL_MINOR: u16 = 0;
pub const HEADER_LEN: usize = 32;

bitflags! {
    /// Frame header flag bits. [`frame::FrameHeader::flags`] keeps the raw
    /// `u16`; requests carry zero, and a response with any other bit set is a
    /// protocol error ([`FrameFlags::from_bits`] returns `None`).
    #[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
    pub struct FrameFlags: u16 {
        /// Set on every response.
        const RESPONSE = 1 << 0;
        /// Set on a response exactly when its status is not `Ok`; the payload is an error body.
        const ERROR = 1 << 1;
    }
}

/// Size and timing bounds. Every bound is enforced by the receiver.
pub mod limits {
    /// Largest provider payload (a custom effect with 4096 samples is 16,440 bytes).
    pub const PROVIDER_MAX_PAYLOAD: u32 = 20 * 1024;
    /// Largest control payload; matches the profile store size limit.
    pub const CONTROL_MAX_PAYLOAD: u32 = 4 * 1024 * 1024;
    pub const MAX_PROVIDER_SESSIONS: u32 = 32;
    pub const MAX_CONTROL_CONNECTIONS: u32 = 8;
    pub const MAX_DEVICE_PATH_BYTES: usize = 512;
    pub const MAX_ERROR_FIELD_BYTES: usize = 64;
    pub const MAX_ERROR_MESSAGE_BYTES: usize = 1024;
    pub const MAX_INSTANCE_NAME_BYTES: usize = 32;

    pub const HEARTBEAT_MS: u16 = 100;
    pub const OWNER_LEASE_MS: u16 = 350;
    pub const PROVIDER_REQUEST_DEADLINE_MS: u32 = 250;
    pub const CONNECT_WAIT_MS: u32 = 50;
    /// How long the provider DLL remembers a failed connect before retrying.
    pub const CONNECT_NEGATIVE_CACHE_MS: u32 = 1_000;
    pub const HELLO_DEADLINE_MS: u32 = 1_000;
    pub const CONTROL_REQUEST_DEADLINE_MS: u32 = 5_000;
    pub const RUNTIME_INVOKE_TIMEOUT_MS: u32 = 250;
    /// Protocol errors tolerated on one connection before the broker closes it.
    pub const MAX_PROTOCOL_ERRORS_PER_CONNECTION: u32 = 3;

    pub const FORCE_TEST_RENEW_MS: u32 = 100;
    pub const FORCE_TEST_LEASE_MS: u32 = 350;
    pub const FORCE_TEST_RAMP_MS: u32 = 150;
    /// Force-test magnitude on the `0..=10_000` scale. A broker constant; clients cannot change it.
    pub const FORCE_TEST_MAGNITUDE: i32 = 3_000;
}

/// Which pipe a connection uses. The role is fixed by the pipe and repeated in
/// Hello as a `u8` (`try_from(u8)`, `u8::from`).
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, TryFromPrimitive, IntoPrimitive)]
pub enum Role {
    /// The DirectInput provider DLL inside a game process.
    Provider = 1,
    /// The UI or CLI.
    Control = 2,
}

impl Role {
    /// Pipe-name suffix for this role.
    pub const fn pipe_suffix(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Control => "control",
        }
    }

    /// Largest payload in bytes accepted on this role's pipe.
    pub const fn max_payload(self) -> u32 {
        match self {
            Self::Provider => limits::PROVIDER_MAX_PAYLOAD,
            Self::Control => limits::CONTROL_MAX_PAYLOAD,
        }
    }

    /// Largest number of simultaneous connections on this role's pipe.
    pub const fn max_connections(self) -> u32 {
        match self {
            Self::Provider => limits::MAX_PROVIDER_SESSIONS,
            Self::Control => limits::MAX_CONTROL_CONNECTIONS,
        }
    }
}

/// Client process architecture reported in Hello as a `u8` (diagnostics only;
/// `try_from(u8)`, `u8::from`).
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, TryFromPrimitive, IntoPrimitive)]
pub enum Arch {
    X86 = 1,
    X64 = 2,
    Arm64 = 3,
}

impl Arch {
    /// Architecture of the current build.
    pub const fn current() -> Self {
        if cfg!(target_arch = "x86") {
            Self::X86
        } else if cfg!(target_arch = "aarch64") {
            Self::Arm64
        } else {
            Self::X64
        }
    }
}

/// Status carried in every response header as an `i32` (`try_from(i32)`,
/// `i32::from`).
#[repr(i32)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, TryFromPrimitive, IntoPrimitive)]
pub enum ResultCode {
    Ok = 0,
    InvalidArgument = 1,
    Unsupported = 2,
    DeviceFull = 3,
    OtherApplicationHasPriority = 4,
    SessionLost = 5,
    NotFound = 6,
    DeviceNotReady = 7,
    ProtocolError = 8,
    InternalError = 9,
    VersionMismatch = 10,
    Timeout = 11,
    EmergencyStopLatched = 12,
    Conflict = 13,
    StorageError = 14,
    WrongRole = 15,
}

impl ResultCode {
    /// Whether this is [`ResultCode::Ok`].
    pub const fn is_ok(self) -> bool {
        matches!(self, Self::Ok)
    }
}

impl std::fmt::Display for ResultCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self, f)
    }
}

/// Stable, machine-readable reason carried in an error body. The UI maps each
/// kind to localisable text; the English `message` next to it is detail only.
///
/// Values are part of the IPC contract: append new kinds, never renumber.
/// `ErrorKind::from(u16)` maps unknown values to [`ErrorKind::Unspecified`] so
/// that a newer broker can add kinds without breaking an older client;
/// `u16::from` gives the wire value.
#[repr(u16)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, FromPrimitive, IntoPrimitive)]
#[cfg_attr(feature = "control", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "control", serde(rename_all = "camelCase"))]
pub enum ErrorKind {
    /// No more specific kind applies; rely on `ResultCode` and the message.
    #[num_enum(default)]
    Unspecified = 0,
    Internal = 1,
    MalformedRequest = 2,
    UnsupportedOperation = 3,

    // Tuning and profiles.
    RangeUnsupported = 100,
    PercentOutOfRange = 101,
    NameRequired = 102,
    TextTooLong = 103,
    PathRequired = 104,
    PathNotExecutable = 105,
    PathTooLong = 106,
    DuplicateExecutable = 107,
    ProfileLimit = 108,
    ProfileNotFound = 109,
    WheelLimit = 110,
    /// A runtime gain or force setting outside `0..=10000`.
    GainOutOfRange = 111,

    // Wheels.
    WheelNotFound = 200,
    WheelNotReady = 201,
    WheelConnected = 202,
    AmbiguousWheel = 203,
    IdentityConflict = 204,

    // Force output.
    ProviderActive = 300,
    EmergencyStopLatched = 301,
    ForceTestIdentityMismatch = 302,
    ConfirmationRequired = 303,
    InputMonitorBusy = 304,

    // Storage and import.
    StoreWriteFailed = 400,
    StoreSchemaUnsupported = 401,
    StoreCorrupt = 402,
    ImportModelMismatch = 403,
    ImportSchemaUnsupported = 404,
    ImportTooLarge = 405,
}

/// Opcodes. `0x0001..=0x000F` are common, `0x0010..=0x00FF` provider-only,
/// `0x0100..` control-only. A request on the wrong pipe is answered with
/// [`ResultCode::WrongRole`].
pub mod opcode {
    // Common.
    pub const HELLO: u16 = 0x0001;
    pub const GOODBYE: u16 = 0x0002;
    pub const HEARTBEAT: u16 = 0x0003;

    // Provider (binary payloads).
    pub const BIND_DEVICE: u16 = 0x0010;
    pub const VALIDATE_EFFECT: u16 = 0x0011;
    pub const UPSERT_EFFECT: u16 = 0x0012;
    pub const START_EFFECT: u16 = 0x0013;
    pub const STOP_EFFECT: u16 = 0x0014;
    pub const DESTROY_EFFECT: u16 = 0x0015;
    pub const QUERY_EFFECT_STATUS: u16 = 0x0016;
    pub const SET_GAIN: u16 = 0x0017;
    pub const DEVICE_COMMAND: u16 = 0x0018;
    pub const QUERY_DEVICE_STATE: u16 = 0x0019;

    // Control (JSON payloads).
    pub const GET_OVERVIEW: u16 = 0x0100;
    pub const SELECT_WHEEL: u16 = 0x0101;
    pub const GET_PROFILES: u16 = 0x0102;
    pub const VALIDATE_PROFILE: u16 = 0x0103;
    pub const UPSERT_PROFILE: u16 = 0x0104;
    pub const DELETE_PROFILE: u16 = 0x0105;
    pub const SET_WHEEL_DEFAULT: u16 = 0x0106;
    pub const IMPORT_PROFILES: u16 = 0x0107;
    pub const REMOVE_WHEEL_CONFIGURATION: u16 = 0x0108;
    pub const GET_RECENT_APPLICATIONS: u16 = 0x0109;
    pub const START_INPUT_MONITOR: u16 = 0x010A;
    pub const GET_INPUT_SNAPSHOT: u16 = 0x010B;
    pub const STOP_INPUT_MONITOR: u16 = 0x010C;
    pub const GET_DIAGNOSTICS: u16 = 0x010D;
    pub const GET_DIAGNOSTIC_EVENTS: u16 = 0x010E;
    pub const GET_TELEMETRY: u16 = 0x010F;
    pub const GET_RUNTIME_SETTINGS: u16 = 0x0110;
    pub const SET_RUNTIME_SETTINGS: u16 = 0x0111;
    pub const EMERGENCY_STOP: u16 = 0x0112;
    pub const RESET_EMERGENCY_STOP: u16 = 0x0113;
    pub const SET_FORCE_TEST: u16 = 0x0114;
    pub const SHUTDOWN: u16 = 0x0115;
    pub const GET_BROKER_INFO: u16 = 0x0116;

    /// Whether `opcode` may be sent on the provider pipe.
    pub const fn is_provider(opcode: u16) -> bool {
        matches!(opcode, HELLO..=HEARTBEAT | BIND_DEVICE..=QUERY_DEVICE_STATE)
    }

    /// Whether `opcode` may be sent on the control pipe.
    pub const fn is_control(opcode: u16) -> bool {
        matches!(opcode, HELLO | GOODBYE | GET_OVERVIEW..=GET_BROKER_INFO)
    }
}

bitflags! {
    /// `StartEffect` flag bits. The request keeps the raw `u32`
    /// ([`provider::StartEffectRequest::flags`]) because an unknown bit is
    /// answered with `InvalidArgument` by the broker, not rejected while decoding.
    #[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
    pub struct StartFlags: u32 {
        /// Stop every other effect of the session first.
        const SOLO = 1 << 0;
        /// Restart the effect if it is playing.
        const RESTART = 1 << 1;
    }
}

bitflags! {
    /// `QueryDeviceState` response flag bits. A response with an unknown bit
    /// set does not decode.
    #[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
    pub struct DeviceStateFlags: u32 {
        /// Device-wide pause is in effect.
        const PAUSED = 1 << 0;
        /// Actuators are enabled.
        const ACTUATORS_ENABLED = 1 << 1;
        /// At least one effect is playing.
        const ACTIVE = 1 << 2;
        /// The bound wheel is ready for output.
        const READY = 1 << 3;
        /// Emergency Stop is latched.
        const EMERGENCY_STOP = 1 << 4;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn result_codes_round_trip() {
        for value in 0..=15 {
            let code = ResultCode::try_from(value).expect("known code");
            assert_eq!(i32::from(code), value);
        }
        assert!(ResultCode::try_from(16).is_err());
        assert!(ResultCode::try_from(-1).is_err());
    }

    #[test]
    fn error_kinds_round_trip_and_tolerate_unknown_values() {
        for value in 0..=1000u16 {
            let kind = ErrorKind::from(value);
            if kind != ErrorKind::Unspecified {
                assert_eq!(u16::from(kind), value);
            }
        }
        assert_eq!(ErrorKind::from(65_000u16), ErrorKind::Unspecified);
    }

    #[test]
    fn opcode_roles_do_not_overlap_beyond_the_common_range() {
        for op in 0u16..0x0200 {
            let both = opcode::is_provider(op) && opcode::is_control(op);
            assert_eq!(
                both,
                op == opcode::HELLO || op == opcode::GOODBYE,
                "{op:#06x}"
            );
        }
        assert!(opcode::is_provider(opcode::HEARTBEAT));
        assert!(!opcode::is_control(opcode::HEARTBEAT));
        assert!(!opcode::is_provider(opcode::EMERGENCY_STOP));
    }

    #[test]
    fn largest_valid_provider_message_fits() {
        // handle + mask + reserved + common + envelope + count + 4096 samples.
        let largest = 4 + 2 + 2 + 28 + 16 + 4 + 4 * 4096;
        assert_eq!(largest, 16_440);
        assert!(largest as u32 <= limits::PROVIDER_MAX_PAYLOAD);
    }
}
