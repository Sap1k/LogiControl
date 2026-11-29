// SPDX-License-Identifier: GPL-3.0-or-later

//! Text limits counted in characters (Unicode scalar values).

/// Number of characters in `value`.
pub fn char_len(value: &str) -> usize {
    value.chars().count()
}

/// `value` cut to at most `max_chars` characters.
pub fn truncate_chars(value: &str, max_chars: usize) -> &str {
    match value.char_indices().nth(max_chars) {
        Some((index, _)) => &value[..index],
        None => value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_truncates_characters() {
        assert_eq!(char_len("a🚗"), 2);
        assert_eq!(truncate_chars("a🚗b", 2), "a🚗");
        assert_eq!(truncate_chars("ab", 5), "ab");
        assert_eq!(truncate_chars("ab", 0), "");
    }
}
