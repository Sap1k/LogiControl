// SPDX-License-Identifier: GPL-3.0-or-later

//! The error type shared by every binary payload decoder (rule 6 of
//! `docs/ipc-v2.md`: any of these is answered with `ProtocolError`).

use crate::effect_codec::EffectDecodeError;
use std::fmt;

/// Why a binary payload does not decode exactly.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum PayloadError {
    /// The payload length differs from what the layout requires.
    WrongLength {
        /// Required length in bytes.
        expected: usize,
        /// Received length in bytes.
        actual: usize,
    },
    /// A reserved field is not zero.
    ReservedNotZero,
    /// A text field is not valid UTF-8.
    InvalidUtf8,
    /// A field is outside the range the layout allows (for example a device
    /// path longer than 512 bytes, or an unknown enum value in a response).
    FieldOutOfRange {
        /// Name of the offending field.
        field: &'static str,
    },
    /// The opcode has no payload codec in this role.
    UnknownOpcode(u16),
    /// The embedded effect definition has the wrong shape.
    Effect(EffectDecodeError),
}

impl fmt::Display for PayloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongLength { expected, actual } => {
                write!(f, "payload is {actual} bytes, expected {expected}")
            }
            Self::ReservedNotZero => f.write_str("reserved payload field is not zero"),
            Self::InvalidUtf8 => f.write_str("payload text is not valid UTF-8"),
            Self::FieldOutOfRange { field } => write!(f, "payload field {field} is out of range"),
            Self::UnknownOpcode(opcode) => write!(f, "no payload codec for opcode {opcode:#06x}"),
            Self::Effect(error) => write!(f, "effect definition: {error}"),
        }
    }
}

impl std::error::Error for PayloadError {}

impl From<EffectDecodeError> for PayloadError {
    fn from(value: EffectDecodeError) -> Self {
        Self::Effect(value)
    }
}

pub(crate) fn expect_len(bytes: &[u8], expected: usize) -> Result<(), PayloadError> {
    if bytes.len() == expected {
        Ok(())
    } else {
        Err(PayloadError::WrongLength {
            expected,
            actual: bytes.len(),
        })
    }
}

pub(crate) fn expect_zero(value: u32) -> Result<(), PayloadError> {
    if value == 0 {
        Ok(())
    } else {
        Err(PayloadError::ReservedNotZero)
    }
}
