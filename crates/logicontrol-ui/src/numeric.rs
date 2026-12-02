// SPDX-License-Identifier: GPL-3.0-or-later

//! Parsing, clamping and snapping for the numeric entries and sliders of the
//! tuning editor. Exposed to Slint through the `Helpers` global.

use crate::strings;

/// Why a numeric entry was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryError {
    /// Empty after trimming whitespace and the unit suffix.
    Empty,
    /// Not a whole number.
    NotANumber,
    /// A whole number outside `minimum..=maximum`.
    OutOfRange,
}

/// Snaps `value` to the grid `minimum + k * step` (nearest point, ties away
/// from `minimum`) and clamps it to `minimum..=maximum`.
///
/// `step <= 0` means no grid. If `maximum < minimum` the bounds are swapped,
/// so hostile limits cannot panic. `maximum` is always reachable even when it
/// is not on the grid.
pub fn snap(value: f64, minimum: i32, maximum: i32, step: i32) -> i32 {
    let (lo, hi) = if minimum <= maximum {
        (minimum, maximum)
    } else {
        (maximum, minimum)
    };
    if !value.is_finite() {
        return lo;
    }
    let clamped = value.clamp(f64::from(lo), f64::from(hi));
    let snapped = if step > 0 {
        let steps = ((clamped - f64::from(lo)) / f64::from(step)).round();
        f64::from(lo) + steps * f64::from(step)
    } else {
        clamped.round()
    };
    // The cast is in range: `snapped` lies within `lo..=hi` after the clamp.
    (snapped.clamp(f64::from(lo), f64::from(hi))) as i32
}

/// Parses the text of a numeric entry.
///
/// Accepts surrounding whitespace, an optional leading `+`, and an optional
/// trailing `suffix` (for example `%` or `°`). Only whole numbers are
/// accepted; a value outside `minimum..=maximum` is an error rather than
/// being silently clamped, so the user sees what happened. A value inside the
/// range that is not on the step grid is snapped to the nearest grid point.
pub fn parse_entry(
    text: &str,
    minimum: i32,
    maximum: i32,
    step: i32,
    suffix: &str,
) -> Result<i32, EntryError> {
    let mut body = text.trim();
    if !suffix.is_empty()
        && let Some(stripped) = body.strip_suffix(suffix)
    {
        body = stripped.trim_end();
    }
    let body = body.strip_prefix('+').unwrap_or(body);
    if body.is_empty() {
        return Err(EntryError::Empty);
    }
    if !body
        .bytes()
        .enumerate()
        .all(|(i, b)| b.is_ascii_digit() || (i == 0 && b == b'-'))
    {
        return Err(EntryError::NotANumber);
    }
    let value: i64 = body.parse().map_err(|_| EntryError::NotANumber)?;
    let (lo, hi) = if minimum <= maximum {
        (minimum, maximum)
    } else {
        (maximum, minimum)
    };
    if value < i64::from(lo) || value > i64::from(hi) {
        return Err(EntryError::OutOfRange);
    }
    // In range, so the value fits in f64 exactly.
    Ok(snap(value as f64, lo, hi, step))
}

/// The `ParsedNumber` record handed back to Slint.
pub fn parsed_number(
    text: &str,
    minimum: i32,
    maximum: i32,
    step: i32,
    suffix: &str,
) -> crate::ui::ParsedNumber {
    match parse_entry(text, minimum, maximum, step, suffix) {
        Ok(value) => crate::ui::ParsedNumber {
            ok: true,
            value,
            error: Default::default(),
        },
        Err(_) => crate::ui::ParsedNumber {
            ok: false,
            value: 0,
            error: strings::entry_range_error(minimum.min(maximum), maximum.max(minimum)).into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_suffixed_numbers() {
        assert_eq!(parse_entry("85", 0, 100, 1, "%"), Ok(85));
        assert_eq!(parse_entry(" 85 % ", 0, 100, 1, "%"), Ok(85));
        assert_eq!(parse_entry("+7", 0, 100, 1, "%"), Ok(7));
        assert_eq!(parse_entry("540°", 40, 900, 10, "°"), Ok(540));
        assert_eq!(parse_entry("0", 0, 100, 1, ""), Ok(0));
        assert_eq!(parse_entry("100", 0, 100, 1, "%"), Ok(100));
    }

    #[test]
    fn rejects_garbage_and_out_of_range() {
        assert_eq!(parse_entry("", 0, 100, 1, "%"), Err(EntryError::Empty));
        assert_eq!(parse_entry("  %", 0, 100, 1, "%"), Err(EntryError::Empty));
        assert_eq!(
            parse_entry("abc", 0, 100, 1, "%"),
            Err(EntryError::NotANumber)
        );
        assert_eq!(
            parse_entry("4.5", 0, 100, 1, "%"),
            Err(EntryError::NotANumber)
        );
        assert_eq!(
            parse_entry("1e3", 0, 100, 1, "%"),
            Err(EntryError::NotANumber)
        );
        assert_eq!(
            parse_entry("--1", 0, 100, 1, "%"),
            Err(EntryError::NotANumber)
        );
        assert_eq!(
            parse_entry("101", 0, 100, 1, "%"),
            Err(EntryError::OutOfRange)
        );
        assert_eq!(
            parse_entry("-1", 0, 100, 1, "%"),
            Err(EntryError::OutOfRange)
        );
        assert_eq!(
            parse_entry("30", 40, 900, 10, "°"),
            Err(EntryError::OutOfRange)
        );
        assert_eq!(
            parse_entry("99999999999999999999", 0, 100, 1, ""),
            Err(EntryError::NotANumber)
        );
        assert_eq!(
            parse_entry("50 %%", 0, 100, 1, "%"),
            Err(EntryError::NotANumber)
        );
    }

    #[test]
    fn snaps_typed_range_to_step_grid() {
        // The typed range and the slider must agree: both snap to 10° steps.
        assert_eq!(parse_entry("455", 40, 900, 10, "°"), Ok(460));
        assert_eq!(parse_entry("454", 40, 900, 10, "°"), Ok(450));
        assert_eq!(parse_entry("899", 40, 900, 10, "°"), Ok(900));
        assert_eq!(snap(455.0, 40, 900, 10), 460);
        assert_eq!(snap(454.9, 40, 900, 10), 450);
    }

    #[test]
    fn snap_clamps_and_handles_degenerate_input() {
        assert_eq!(snap(-5.0, 0, 100, 1), 0);
        assert_eq!(snap(120.0, 0, 100, 1), 100);
        assert_eq!(snap(49.5, 0, 100, 1), 50);
        assert_eq!(snap(f64::NAN, 0, 100, 1), 0);
        assert_eq!(snap(f64::INFINITY, 0, 100, 1), 0);
        assert_eq!(snap(50.0, 100, 0, 1), 50);
        assert_eq!(snap(33.0, 0, 100, 0), 33);
        assert_eq!(snap(33.0, 0, 100, -5), 33);
        // Maximum off the grid stays reachable.
        assert_eq!(snap(1000.0, 40, 905, 10), 905);
    }

    #[test]
    fn slider_and_entry_agree_for_every_range_value() {
        for degrees in (40..=900).step_by(10) {
            let typed = parse_entry(&format!("{degrees}°"), 40, 900, 10, "°");
            assert_eq!(typed, Ok(snap(f64::from(degrees), 40, 900, 10)));
        }
    }

    #[test]
    fn parsed_number_reports_inline_error() {
        let bad = parsed_number("x", 40, 900, 10, "°");
        assert!(!bad.ok);
        assert!(bad.error.contains("40") && bad.error.contains("900"));
        let good = parsed_number("200", 40, 900, 10, "°");
        assert!(good.ok);
        assert_eq!(good.value, 200);
        assert!(good.error.is_empty());
    }
}
