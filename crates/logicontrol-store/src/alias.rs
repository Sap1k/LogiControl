// SPDX-License-Identifier: GPL-3.0-or-later

//! Wheel identity aliases. Only unsalted SHA-256 hashes of the aliases are
//! persisted, so container IDs and USB location paths never reach the file.

use crate::text::{dotnet_trim, is_blank, to_upper_invariant};
use sha2::{Digest, Sha256};

/// Most aliases considered per resolution (the legacy `Take(32)`).
pub const MAX_ALIASES_PER_RESOLUTION: usize = 32;

/// The legacy `BrokerProfileStore.HashAlias`: upper-case hex SHA-256 of the
/// UTF-8 of `alias.Trim().ToUpperInvariant()`.
pub fn hash_alias(alias: &str) -> String {
    let normalized = to_upper_invariant(dotnet_trim(alias));
    let digest = Sha256::digest(normalized.as_bytes());
    let mut text = String::with_capacity(64);
    for byte in digest {
        text.push(char::from(b"0123456789ABCDEF"[usize::from(byte >> 4)]));
        text.push(char::from(b"0123456789ABCDEF"[usize::from(byte & 0x0F)]));
    }
    text
}

/// The hashes `ResolveWheelConfiguration` stores for `aliases`: blank aliases
/// dropped, the first 32 kept, hashed, de-duplicated in first-occurrence order.
pub fn alias_hashes(aliases: &[String]) -> Vec<String> {
    let mut hashes: Vec<String> = Vec::new();
    for alias in aliases
        .iter()
        .filter(|alias| !is_blank(alias))
        .take(MAX_ALIASES_PER_RESOLUTION)
    {
        let hash = hash_alias(alias);
        if !hashes.contains(&hash) {
            hashes.push(hash);
        }
    }
    hashes
}
