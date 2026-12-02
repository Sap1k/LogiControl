// SPDX-License-Identifier: GPL-3.0-or-later

//! The error type shared by every binary payload decoder (rule 6 of
//! `docs/ipc-v2.md`: any of these is answered with `ProtocolError`).

use crate::effect_codec::EffectDecodeError;

/// Why a binary payload does not decode exactly.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, thiserror::Error)]
pub enum PayloadError {
    /// The payload length differs from what the layout requires.
    #[error("payload is {actual} bytes, expected {expected}")]
    WrongLength {
        /// Required length in bytes.
        expected: usize,
        /// Received length in bytes.
        actual: usize,
    },
    /// A reserved field is not zero.
    #[error("reserved payload field is not zero")]
    ReservedNotZero,
    /// A text field is not valid UTF-8.
    #[error("payload text is not valid UTF-8")]
    InvalidUtf8,
    /// A field is outside the range the layout allows (for example a device
    /// path longer than 512 bytes, or an unknown enum value in a response).
    #[error("payload field {field} is out of range")]
    FieldOutOfRange {
        /// Name of the offending field.
        field: &'static str,
    },
    /// The opcode has no payload codec in this role.
    #[error("no payload codec for opcode {0:#06x}")]
    UnknownOpcode(u16),
    /// The embedded effect definition has the wrong shape.
    #[error("effect definition: {0}")]
    Effect(#[from] EffectDecodeError),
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
