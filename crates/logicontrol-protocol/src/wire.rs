// SPDX-License-Identifier: GPL-3.0-or-later

//! Little-endian read helpers for fixed binary layouts (crate-private).
//!
//! Every reader takes a slice whose length the caller has already checked;
//! out-of-range offsets return zero instead of panicking so a missed check can
//! never crash a process that hosts this crate.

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
