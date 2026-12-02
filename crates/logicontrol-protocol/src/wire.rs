// SPDX-License-Identifier: GPL-3.0-or-later

//! Little-endian helpers for fixed binary layouts (crate-private).
//!
//! Every reader takes a slice whose length the caller has already checked;
//! out-of-range offsets return zero instead of panicking so a missed check can
//! never crash a process that hosts this crate. [`set_at`] likewise writes
//! nothing out of range. The `put_*` writers append to a growing payload.

pub(crate) fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    match bytes.get(offset..offset.saturating_add(2)) {
        Some(&[a, b]) => u16::from_le_bytes([a, b]),
        _ => 0,
    }
}

pub(crate) fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    match bytes.get(offset..offset.saturating_add(4)) {
        Some(&[a, b, c, d]) => u32::from_le_bytes([a, b, c, d]),
        _ => 0,
    }
}

pub(crate) fn i32_at(bytes: &[u8], offset: usize) -> i32 {
    u32_at(bytes, offset) as i32
}

pub(crate) fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    let low = u64::from(u32_at(bytes, offset));
    let high = u64::from(u32_at(bytes, offset.saturating_add(4)));
    low | (high << 32)
}

/// Writes `bytes` at `offset`; does nothing when they do not fit.
pub(crate) fn set_at<const N: usize>(out: &mut [u8], offset: usize, bytes: [u8; N]) {
    if let Some(target) = out.get_mut(offset..offset.saturating_add(N)) {
        target.copy_from_slice(&bytes);
    }
}

/// Exact length check shared by the binary decoders.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub(crate) struct WrongLength {
    /// Required length in bytes.
    pub expected: usize,
    /// Received length in bytes.
    pub actual: usize,
}

/// `Ok` when `bytes` is exactly `expected` bytes long.
pub(crate) fn expect_len(bytes: &[u8], expected: usize) -> Result<(), WrongLength> {
    if bytes.len() == expected {
        Ok(())
    } else {
        Err(WrongLength {
            expected,
            actual: bytes.len(),
        })
    }
}

pub(crate) fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

pub(crate) fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

pub(crate) fn put_i32(out: &mut Vec<u8>, value: i32) {
    out.extend_from_slice(&value.to_le_bytes());
}

pub(crate) fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}
