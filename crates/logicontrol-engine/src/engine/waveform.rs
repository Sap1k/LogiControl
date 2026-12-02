// SPDX-License-Identifier: GPL-3.0-or-later

//! The software force formulas: ramp, periodic waveforms, custom samples,
//! the envelope and gain scaling. This is the legacy arithmetic (integer
//! widths, truncating division, wrapping casts) unchanged: its values reach
//! the wheel and were validated on hardware.

use crate::sine_table::{SINE_TABLE, SINE_TABLE_BITS};
use logicontrol_protocol::{EffectCommon, Waveform};

/// `v * g / 10_000` in 64-bit arithmetic, truncating toward zero (legacy `Scale`).
#[inline]
pub(super) fn scale(value: i64, gain: i32) -> i64 {
    value.wrapping_mul(i64::from(gain)) / 10_000
}

pub(super) fn evaluate_ramp(common: &EffectCommon, start: i32, end: i32, local: i64) -> i64 {
    let duration = common.duration_us;
    if duration == 0 || duration == EffectCommon::INFINITE_DURATION {
        return i64::from(start);
    }

    i64::from(start) + (i64::from(end) - i64::from(start)).wrapping_mul(local) / i64::from(duration)
}

pub(super) fn evaluate_periodic(
    waveform: Waveform,
    magnitude: i32,
    offset: i32,
    phase_hundredths: u32,
    period_us: u32,
    local: i64,
) -> i64 {
    if period_us == 0 {
        // Rejected by validation; guard against division by zero regardless.
        return i64::from(offset);
    }

    let period = u64::from(period_us);
    let mut phase = (u64::from(phase_hundredths % 36_000) << 32) / 36_000;
    let cycle = (local as u64) % period;
    phase = phase.wrapping_add((cycle << 32) / period);
    let turn = phase as u32;
    let unit: i64 = match waveform {
        Waveform::Square => {
            if turn < 0x8000_0000 {
                32_767
            } else {
                -32_767
            }
        }
        Waveform::Sine => i64::from(SINE_TABLE[(turn >> (32 - SINE_TABLE_BITS)) as usize]),
        Waveform::Triangle => i64::from(triangle(turn)),
        Waveform::SawtoothUp => i64::from(turn >> 16) * 65_534 / 65_535 - 32_767,
        Waveform::SawtoothDown => 32_767 - i64::from(turn >> 16) * 65_534 / 65_535,
    };
    // The legacy code cast the sawtooth result to `int`; it always fits.
    i64::from(offset) + i64::from(magnitude) * unit / 32_767
}

fn triangle(turn: u32) -> i32 {
    let quadrant = turn >> 30;
    let within = (turn >> 15) & 0x7FFF;
    let ramp = (within * 32_767 / 0x8000) as i32;
    match quadrant {
        0 => 32_767 - ramp,
        1 => -ramp,
        2 => -32_767 + ramp,
        _ => ramp,
    }
}

pub(super) fn evaluate_custom(common: &EffectCommon, samples: &[i32], local: i64) -> i64 {
    if samples.is_empty() {
        // Rejected by validation; guard against division by zero regardless.
        return 0;
    }

    let count = samples.len() as u32;
    let mut sample_period = common.sample_period_us;
    if sample_period == 0 {
        let duration = common.duration_us;
        sample_period = if duration == 0 || duration == EffectCommon::INFINITE_DURATION {
            1
        } else {
            (duration / count).max(1)
        };
    }

    let index = ((local as u64) / u64::from(sample_period) % u64::from(count)) as usize;
    samples.get(index).copied().map_or(0, i64::from)
}

pub(super) fn envelope_level(common: &EffectCommon, local: i64) -> i32 {
    let Some(envelope) = common.envelope else {
        return 10_000;
    };

    if envelope.attack_time_us > 0 && local < i64::from(envelope.attack_time_us) {
        let delta = (10_000i64 - i64::from(envelope.attack_level)).wrapping_mul(local)
            / i64::from(envelope.attack_time_us);
        return envelope.attack_level.wrapping_add(delta as i32);
    }

    let duration = common.duration_us;
    if duration != EffectCommon::INFINITE_DURATION && envelope.fade_time_us > 0 {
        let fade_length = duration.min(envelope.fade_time_us);
        let fade_start = i64::from(duration - fade_length);
        if local >= fade_start {
            // `fade_length` is zero only for a zero-duration effect, which completes
            // before it is ever evaluated; guard the division regardless.
            let delta = i64::from(envelope.fade_level.wrapping_sub(10_000))
                .wrapping_mul(local.wrapping_sub(fade_start))
                .checked_div(i64::from(fade_length))
                .unwrap_or(0);
            return 10_000i32.wrapping_add(delta as i32);
        }
    }

    10_000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sine_table_matches_legacy_fixture() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/legacy/sine_table.bin"
        );
        let bytes = std::fs::read(path).expect("fixture readable");
        assert_eq!(bytes.len(), 8192);
        for (index, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
            let expected = i16::from_le_bytes(*pair);
            assert_eq!(SINE_TABLE[index], expected, "entry {index}");
        }
    }

    #[test]
    fn sine_table_matches_its_defining_formula() {
        // Informational cross-check of the embedded constants; the fixture is the oracle.
        let mismatches = (0..4096)
            .filter(|&i| {
                let value = (2.0 * std::f64::consts::PI * f64::from(i) / 4096.0).sin() * 32_767.0;
                value.round_ties_even() as i16 != SINE_TABLE[i as usize]
            })
            .count();
        assert!(mismatches <= 4, "{mismatches} entries differ from f64::sin");
    }

    #[test]
    fn scale_truncates_toward_zero() {
        assert_eq!(scale(-1, 5_000), 0);
        assert_eq!(scale(-3, 5_000), -1);
        assert_eq!(scale(10_000, 3_333), 3_333);
    }

    #[test]
    fn triangle_quadrants() {
        assert_eq!(triangle(0), 32_767);
        assert_eq!(triangle(0x4000_0000), 0);
        assert_eq!(triangle(0x8000_0000), -32_767);
        assert_eq!(triangle(0xC000_0000), 0);
    }
}
