// SPDX-License-Identifier: GPL-3.0-or-later

//! The error body carried by every response whose `ERROR` flag is set.
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 2 | kind (`ErrorKind` as u16) |
//! | 2 | 2 | field_len, at most 64 |
//! | 4 | 2 | message_len, at most 1024 |
//! | 6 | 2 | reserved, zero |
//! | 8 | field_len | field (UTF-8) |
//! | 8 + field_len | message_len | message (UTF-8) |

use super::ErrorKind;
use super::limits::{MAX_ERROR_FIELD_BYTES, MAX_ERROR_MESSAGE_BYTES};
use super::payload::{PayloadError, expect_len, expect_zero};
use crate::wire::{put_u16, u16_at};

/// Length of the fixed part of an error body.
pub const ERROR_BODY_HEADER_LEN: usize = 8;
/// Longest error body: header + 64-byte field + 1024-byte message.
pub const MAX_ERROR_BODY_LEN: usize =
    ERROR_BODY_HEADER_LEN + MAX_ERROR_FIELD_BYTES + MAX_ERROR_MESSAGE_BYTES;

/// A decoded or to-be-encoded error body.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct ErrorBody {
    /// Unknown wire values decode as [`ErrorKind::Unspecified`].
    pub kind: ErrorKind,
    /// camelCase name of the offending request field; may be empty.
    pub field: String,
    /// English detail for support bundles.
    pub message: String,
}

/// The longest prefix of `text` that is at most `max` bytes and ends on a
/// UTF-8 character boundary.
pub fn truncate_utf8(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

impl ErrorBody {
    /// A body with untruncated text; [`Self::encode`] truncates.
    pub fn new(kind: ErrorKind, field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind,
            field: field.into(),
            message: message.into(),
        }
    }

    /// Encodes the body, truncating `field` to 64 bytes and `message` to
    /// 1024 bytes at a UTF-8 character boundary.
    pub fn encode(&self) -> Vec<u8> {
        let field = truncate_utf8(&self.field, MAX_ERROR_FIELD_BYTES);
        let message = truncate_utf8(&self.message, MAX_ERROR_MESSAGE_BYTES);
        let mut out = Vec::with_capacity(ERROR_BODY_HEADER_LEN + field.len() + message.len());
        put_u16(&mut out, self.kind.as_u16());
        // Both lengths are bounded by the truncation above, so the casts are exact.
        put_u16(&mut out, field.len() as u16);
        put_u16(&mut out, message.len() as u16);
        put_u16(&mut out, 0);
        out.extend_from_slice(field.as_bytes());
        out.extend_from_slice(message.as_bytes());
        out
    }

    /// Strict decode: field and message within their limits, reserved zero,
    /// exact total length, valid UTF-8.
    pub fn decode(bytes: &[u8]) -> Result<Self, PayloadError> {
        if bytes.len() < ERROR_BODY_HEADER_LEN {
            return Err(PayloadError::WrongLength {
                expected: ERROR_BODY_HEADER_LEN,
                actual: bytes.len(),
            });
        }
        let kind = ErrorKind::from_u16(u16_at(bytes, 0));
        let field_len = usize::from(u16_at(bytes, 2));
        let message_len = usize::from(u16_at(bytes, 4));
        expect_zero(u32::from(u16_at(bytes, 6)))?;
        if field_len > MAX_ERROR_FIELD_BYTES {
            return Err(PayloadError::FieldOutOfRange { field: "field_len" });
        }
        if message_len > MAX_ERROR_MESSAGE_BYTES {
            return Err(PayloadError::FieldOutOfRange {
                field: "message_len",
            });
        }
        expect_len(bytes, ERROR_BODY_HEADER_LEN + field_len + message_len)?;
        let field_end = ERROR_BODY_HEADER_LEN + field_len;
        let field = std::str::from_utf8(&bytes[ERROR_BODY_HEADER_LEN..field_end])
            .map_err(|_| PayloadError::InvalidUtf8)?;
        let message =
            std::str::from_utf8(&bytes[field_end..]).map_err(|_| PayloadError::InvalidUtf8)?;
        Ok(Self {
            kind,
            field: field.to_owned(),
            message: message.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_on_character_boundaries() {
        assert_eq!(truncate_utf8("abc", 5), "abc");
        assert_eq!(truncate_utf8("abc", 2), "ab");
        // "é" is two bytes; cutting inside it backs off to the previous boundary.
        assert_eq!(truncate_utf8("aé", 2), "a");
        assert_eq!(truncate_utf8("€", 2), "");
    }

    #[test]
    fn encode_truncates_and_decode_round_trips() {
        let body = ErrorBody::new(
            ErrorKind::TextTooLong,
            "x".repeat(63) + "é",
            "€".repeat(400),
        );
        let bytes = body.encode();
        let decoded = ErrorBody::decode(&bytes).unwrap();
        assert_eq!(decoded.field, "x".repeat(63));
        assert_eq!(decoded.message.len(), 1023);
        assert_eq!(decoded.message, "€".repeat(341));
        assert_eq!(decoded.kind, ErrorKind::TextTooLong);
    }

    #[test]
    fn decode_rejects_bad_shapes() {
        let good = ErrorBody::new(ErrorKind::Internal, "a", "b").encode();
        assert!(ErrorBody::decode(&good).is_ok());
        let mut trailing = good.clone();
        trailing.push(0);
        assert!(matches!(
            ErrorBody::decode(&trailing),
            Err(PayloadError::WrongLength { .. })
        ));
        let mut reserved = good.clone();
        reserved[6] = 1;
        assert_eq!(
            ErrorBody::decode(&reserved),
            Err(PayloadError::ReservedNotZero)
        );
        let mut long_field = good.clone();
        long_field[2] = 65;
        assert_eq!(
            ErrorBody::decode(&long_field),
            Err(PayloadError::FieldOutOfRange { field: "field_len" })
        );
        let mut utf8 = good.clone();
        utf8[8] = 0xFF;
        assert_eq!(ErrorBody::decode(&utf8), Err(PayloadError::InvalidUtf8));
        let mut unknown = good;
        unknown[0] = 0xFF;
        unknown[1] = 0xFF;
        assert_eq!(
            ErrorBody::decode(&unknown).unwrap().kind,
            ErrorKind::Unspecified
        );
    }
}
