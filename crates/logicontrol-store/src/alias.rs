// SPDX-License-Identifier: GPL-3.0-or-later

//! Wheel identity aliases. Aliases contain device instance identifiers and the
//! store file can end up in support bundles, so only hashes are persisted.
//!
//! Normalisation: `alias.trim().to_lowercase()` (std Unicode lowercase).
//! Hash: SHA-256 of the UTF-8 of the normalised alias, as 64 lowercase hex
//! digits.

use sha2::{Digest, Sha256};
use std::fmt::Write;

/// Most aliases considered per resolution.
pub const MAX_ALIASES_PER_RESOLUTION: usize = 32;
/// Length of one alias hash in characters.
pub const ALIAS_HASH_LEN: usize = 64;

/// The persisted hash of one alias (see the module docs).
pub fn hash_alias(alias: &str) -> String {
    let digest = Sha256::digest(alias.trim().to_lowercase().as_bytes());
    digest
        .iter()
        .fold(String::with_capacity(ALIAS_HASH_LEN), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

/// Whether `value` has the shape of [`hash_alias`] output.
pub fn is_alias_hash(value: &str) -> bool {
    value.len() == ALIAS_HASH_LEN
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The hashes stored for `aliases`: blank aliases dropped, the first 32 kept,
/// hashed, de-duplicated in first-occurrence order.
pub fn alias_hashes(aliases: &[String]) -> Vec<String> {
    let mut hashes: Vec<String> = Vec::new();
    for alias in aliases
        .iter()
        .filter(|alias| !alias.trim().is_empty())
        .take(MAX_ALIASES_PER_RESOLUTION)
    {
        let hash = hash_alias(alias);
        if !hashes.contains(&hash) {
            hashes.push(hash);
        }
    }
    hashes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashing_is_trimmed_lowercase_sha256() {
        // SHA-256("abc"), the FIPS 180-2 test vector.
        assert_eq!(
            hash_alias("  ABC\t"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(is_alias_hash(&hash_alias("container:x")));
        assert!(!is_alias_hash(&hash_alias("x").to_uppercase()));
        assert_eq!(
            alias_hashes(&["A".into(), " a ".into(), "  ".into(), "b".into()]),
            vec![hash_alias("a"), hash_alias("b")]
        );
    }
}
