// SPDX-License-Identifier: GPL-3.0-or-later

//! .NET-compatible text primitives: UTF-16 lengths, `Trim()`, invariant
//! upper-casing and `StringComparison.OrdinalIgnoreCase`.

use std::cmp::Ordering;

/// Length of `value` in UTF-16 code units (the unit .NET `string.Length` counts).
pub fn utf16_len(value: &str) -> usize {
    value.chars().map(char::len_utf16).sum()
}

/// .NET `string.Trim()`: strips every `char.IsWhiteSpace` character from both ends.
///
/// .NET's whitespace set (Unicode `Zs`, `Zl`, `Zp`, U+0009..U+000D, U+0085,
/// U+00A0) is exactly Unicode's `White_Space` property, which Rust's
/// [`str::trim`] uses.
pub fn dotnet_trim(value: &str) -> &str {
    value.trim()
}

/// .NET `string.IsNullOrWhiteSpace` for a present string.
pub fn is_blank(value: &str) -> bool {
    dotnet_trim(value).is_empty()
}

/// Simple (one-to-one) uppercase mapping of one code point, as ICU's
/// `u_toupper` that .NET's invariant casing uses, except that U+0131 (dotless
/// i) maps to itself exactly as .NET's `ChangeCaseInvariant` special-cases it.
pub fn simple_upper(c: char) -> char {
    if c == '\u{0131}' {
        return c;
    }
    let mut mapped = c.to_uppercase();
    match (mapped.next(), mapped.next()) {
        (Some(single), None) => single,
        // Full mappings that expand (SpecialCasing). The simple mapping is
        // the character itself except for the Greek letters with
        // ypogegrammeni, whose simple uppercase is the titlecase form.
        _ => {
            let code = u32::from(c);
            let simple = match code {
                0x1F80..=0x1F87 | 0x1F90..=0x1F97 | 0x1FA0..=0x1FA7 => code + 8,
                0x1FB3 => 0x1FBC,
                0x1FC3 => 0x1FCC,
                0x1FF3 => 0x1FFC,
                _ => code,
            };
            char::from_u32(simple).unwrap_or(c)
        }
    }
}

/// .NET `string.ToUpperInvariant()`: [`simple_upper`] applied per code point.
pub fn to_upper_invariant(value: &str) -> String {
    value.chars().map(simple_upper).collect()
}

/// .NET `string.Compare(a, b, StringComparison.OrdinalIgnoreCase)`: both strings
/// are upper-cased with the simple mapping and compared as UTF-16 code units.
pub fn compare_ordinal_ignore_case(a: &str, b: &str) -> Ordering {
    let mut left = a.chars().map(simple_upper).flat_map(utf16_units);
    let mut right = b.chars().map(simple_upper).flat_map(utf16_units);
    loop {
        match (left.next(), right.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => match x.cmp(&y) {
                Ordering::Equal => {}
                other => return other,
            },
        }
    }
}

/// `string.Equals(a, b, StringComparison.OrdinalIgnoreCase)`.
pub fn eq_ordinal_ignore_case(a: &str, b: &str) -> bool {
    compare_ordinal_ignore_case(a, b) == Ordering::Equal
}

fn utf16_units(c: char) -> impl Iterator<Item = u16> {
    let mut buffer = [0u16; 2];
    let len = c.encode_utf16(&mut buffer).len();
    buffer.into_iter().take(len)
}

/// Truncates `value` to at most `max_units` UTF-16 code units without splitting
/// a character.
pub fn truncate_utf16(value: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    for (index, c) in value.char_indices() {
        units += c.len_utf16();
        if units > max_units {
            return &value[..index];
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upper_matches_dotnet_invariant_samples() {
        assert_eq!(to_upper_invariant("straße"), "STRAßE");
        assert_eq!(to_upper_invariant("ıstanbul"), "ıSTANBUL");
        assert_eq!(to_upper_invariant("İstanbul"), "İSTANBUL");
        assert_eq!(to_upper_invariant("ǆǅǄ"), "ǄǄǄ");
        assert_eq!(to_upper_invariant("\u{1F80}"), "\u{1F88}");
        assert_eq!(to_upper_invariant("🚗"), "🚗");
    }

    #[test]
    fn ordinal_ignore_case() {
        assert!(eq_ordinal_ignore_case("Kůň", "KŮŇ"));
        assert!(!eq_ordinal_ignore_case("ı", "I"));
        assert!(!eq_ordinal_ignore_case("i", "İ"));
        assert!(!eq_ordinal_ignore_case("ß", "ẞ"));
        assert!(!eq_ordinal_ignore_case("ß", "SS"));
        assert_eq!(compare_ordinal_ignore_case("abc", "ABD"), Ordering::Less);
        assert_eq!(compare_ordinal_ignore_case("b", "A"), Ordering::Greater);
        assert_eq!(compare_ordinal_ignore_case("a", "AB"), Ordering::Less);
        // UTF-16 order: an astral character sorts below U+FFFD.
        assert_eq!(
            compare_ordinal_ignore_case("\u{1F697}", "\u{FFFD}"),
            Ordering::Less
        );
    }

    #[test]
    fn utf16_lengths_and_truncation() {
        assert_eq!(utf16_len("a🚗"), 3);
        assert_eq!(truncate_utf16("a🚗b", 2), "a");
        assert_eq!(truncate_utf16("a🚗b", 3), "a🚗");
        assert_eq!(dotnet_trim("\u{00A0} x \u{3000}"), "x");
    }
}
