// SPDX-License-Identifier: GPL-3.0-or-later

//! Registry locations and values as plain, serialisable data.

use serde::{Deserialize, Serialize};
use std::fmt;

/// A registry hive the tool writes to.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug, Serialize, Deserialize)]
pub enum Hive {
    /// `HKEY_LOCAL_MACHINE`.
    #[serde(rename = "HKLM")]
    LocalMachine,
    /// `HKEY_CURRENT_USER` of the account the tool runs as.
    #[serde(rename = "HKCU")]
    CurrentUser,
}

impl Hive {
    /// `HKLM` or `HKCU`.
    pub const fn short_name(self) -> &'static str {
        match self {
            Self::LocalMachine => "HKLM",
            Self::CurrentUser => "HKCU",
        }
    }
}

/// The registry view a key is opened in (`KEY_WOW64_64KEY` / `KEY_WOW64_32KEY`).
///
/// Keys that WOW64 does not redirect (everything under `SYSTEM`, for example)
/// are the same in both views; the tool always opens those in [`View::Bits64`].
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug, Serialize, Deserialize)]
pub enum View {
    /// The native 64-bit view.
    #[serde(rename = "64-bit")]
    Bits64,
    /// The WOW64 32-bit view (`WOW6432Node` for redirected keys).
    #[serde(rename = "32-bit")]
    Bits32,
}

impl View {
    /// `64-bit` or `32-bit`.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bits64 => "64-bit",
            Self::Bits32 => "32-bit",
        }
    }
}

/// A registry key: hive, view and a backslash-separated path relative to the
/// hive root. The empty path is the hive root itself.
///
/// Registry names are case-insensitive; [`KeyLocation::identity`] gives the
/// normalised form used for comparisons.
#[derive(Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug, Serialize, Deserialize)]
pub struct KeyLocation {
    /// The hive.
    pub hive: Hive,
    /// The registry view.
    pub view: View,
    /// Path below the hive root, without leading or trailing backslashes.
    pub path: String,
}

impl KeyLocation {
    /// A key at `path` (backslash-separated, relative to the hive root).
    pub fn new(hive: Hive, view: View, path: impl Into<String>) -> Self {
        Self {
            hive,
            view,
            path: path.into(),
        }
    }

    /// The subkey `name` (one or more backslash-separated components).
    pub fn child(&self, name: &str) -> Self {
        let path = if self.path.is_empty() {
            name.to_owned()
        } else {
            format!("{}\\{name}", self.path)
        };
        Self::new(self.hive, self.view, path)
    }

    /// The parent key, or `None` for the hive root.
    pub fn parent(&self) -> Option<Self> {
        if self.path.is_empty() {
            return None;
        }
        let parent = match self.path.rfind('\\') {
            Some(index) => &self.path[..index],
            None => "",
        };
        Some(Self::new(self.hive, self.view, parent))
    }

    /// The last path component (empty for the hive root).
    pub fn leaf(&self) -> &str {
        self.path.rsplit('\\').next().unwrap_or_default()
    }

    /// Every key from the first component below the hive root down to `self`,
    /// parents first. Empty for the hive root.
    pub fn lineage(&self) -> Vec<Self> {
        let mut chain = Vec::new();
        let mut current = Some(self.clone());
        while let Some(key) = current {
            if key.path.is_empty() {
                break;
            }
            current = key.parent();
            chain.push(key);
        }
        chain.reverse();
        chain
    }

    /// Case-normalised identity for comparisons and map keys.
    pub fn identity(&self) -> (Hive, View, String) {
        (self.hive, self.view, self.path.to_ascii_lowercase())
    }

    /// Whether `self` is `other` or below it (case-insensitive).
    pub fn is_within(&self, other: &Self) -> bool {
        if self.hive != other.hive || self.view != other.view {
            return false;
        }
        let me = self.path.to_ascii_lowercase();
        let them = other.path.to_ascii_lowercase();
        them.is_empty() || me == them || me.starts_with(&format!("{them}\\"))
    }
}

impl fmt::Display for KeyLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}\\{} ({} view)",
            self.hive.short_name(),
            self.path,
            self.view.label()
        )
    }
}

/// `REG_SZ`.
pub const REG_SZ: u32 = 1;
/// `REG_BINARY`.
pub const REG_BINARY: u32 = 3;

/// A registry value's type and data.
///
/// The tool writes only `REG_SZ` and `REG_BINARY`. Values it backs up can be
/// anything; those that are not a clean `REG_SZ`/`REG_BINARY` are kept as
/// [`RegValue::Raw`] so a restore is byte-exact.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RegValue {
    /// `REG_SZ` text (stored NUL-terminated UTF-16).
    #[serde(rename = "REG_SZ")]
    String {
        /// The text, without the terminating NUL.
        data: String,
    },
    /// `REG_BINARY` bytes.
    #[serde(rename = "REG_BINARY")]
    Binary {
        /// The bytes, serialised as lowercase hex.
        #[serde(with = "hex")]
        data: Vec<u8>,
    },
    /// Any other type, or a string whose stored bytes do not round-trip.
    #[serde(rename = "raw")]
    Raw {
        /// The `REG_*` type code.
        kind: u32,
        /// The stored bytes, serialised as lowercase hex.
        #[serde(with = "hex")]
        data: Vec<u8>,
    },
}

impl RegValue {
    /// A `REG_SZ` value.
    pub fn string(data: impl Into<String>) -> Self {
        Self::String { data: data.into() }
    }

    /// A `REG_BINARY` value.
    pub fn binary(data: impl Into<Vec<u8>>) -> Self {
        Self::Binary { data: data.into() }
    }

    /// The `REG_*` type code.
    pub const fn kind(&self) -> u32 {
        match self {
            Self::String { .. } => REG_SZ,
            Self::Binary { .. } => REG_BINARY,
            Self::Raw { kind, .. } => *kind,
        }
    }

    /// The bytes as stored in the registry (strings as NUL-terminated UTF-16LE).
    pub fn to_raw_bytes(&self) -> Vec<u8> {
        match self {
            Self::String { data } => data
                .encode_utf16()
                .chain(std::iter::once(0))
                .flat_map(u16::to_le_bytes)
                .collect(),
            Self::Binary { data } | Self::Raw { data, .. } => data.clone(),
        }
    }

    /// Rebuilds a value from its stored type code and bytes, choosing the
    /// typed form only when it reproduces `data` exactly.
    pub fn from_raw(kind: u32, data: Vec<u8>) -> Self {
        match kind {
            REG_BINARY => Self::Binary { data },
            REG_SZ => {
                let candidate = data
                    .len()
                    .is_multiple_of(2)
                    .then(|| {
                        let units: Vec<u16> = data
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|pair| u16::from_le_bytes(*pair))
                            .collect();
                        match units.split_last() {
                            Some((0, text)) => String::from_utf16(text).ok(),
                            _ => None,
                        }
                    })
                    .flatten()
                    .map(Self::string);
                match candidate {
                    Some(value) if value.to_raw_bytes() == data => value,
                    _ => Self::Raw { kind, data },
                }
            }
            _ => Self::Raw { kind, data },
        }
    }

    /// `REG_SZ`, `REG_BINARY` or `type 0x…`.
    pub fn type_name(&self) -> String {
        match self.kind() {
            REG_SZ => "REG_SZ".to_owned(),
            REG_BINARY => "REG_BINARY".to_owned(),
            other => format!("type 0x{other:X}"),
        }
    }

    /// Human-readable data: text for strings, lowercase hex otherwise.
    pub fn display_data(&self) -> String {
        match self {
            Self::String { data } => data.clone(),
            Self::Binary { data } | Self::Raw { data, .. } => hex::encode(data),
        }
    }
}

/// Lowercase hex encoding for byte vectors in the manifest and backup.
pub mod hex {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    /// Lowercase hex without separators.
    pub fn encode(bytes: &[u8]) -> String {
        use std::fmt::Write;
        bytes.iter().fold(String::new(), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
    }

    /// Parses hex without separators (either case).
    pub fn decode(text: &str) -> Option<Vec<u8>> {
        if !text.len().is_multiple_of(2) {
            return None;
        }
        (0..text.len())
            .step_by(2)
            .map(|index| {
                text.get(index..index + 2)
                    .and_then(|pair| u8::from_str_radix(pair, 16).ok())
            })
            .collect()
    }

    /// `serde(with)` serialiser.
    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&encode(bytes))
    }

    /// `serde(with)` deserialiser.
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        decode(&text).ok_or_else(|| D::Error::custom("invalid hex string"))
    }
}

/// Compares value names case-insensitively, as the registry does.
pub fn same_name(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lineage_and_parent() {
        let key = KeyLocation::new(Hive::CurrentUser, View::Bits64, "A\\B\\C");
        let chain: Vec<_> = key.lineage().into_iter().map(|k| k.path).collect();
        assert_eq!(chain, ["A", "A\\B", "A\\B\\C"]);
        assert_eq!(key.leaf(), "C");
        assert_eq!(key.parent().map(|k| k.path), Some("A\\B".to_owned()));
        assert!(key.is_within(&KeyLocation::new(Hive::CurrentUser, View::Bits64, "a\\b")));
        assert!(!key.is_within(&KeyLocation::new(Hive::CurrentUser, View::Bits64, "A\\BC")));
        assert!(!key.is_within(&KeyLocation::new(Hive::LocalMachine, View::Bits64, "A")));
    }

    #[test]
    fn raw_round_trip_is_exact() {
        let text = RegValue::string("Both");
        assert_eq!(RegValue::from_raw(REG_SZ, text.to_raw_bytes()), text);
        // Missing terminator: kept raw so a restore writes the same bytes.
        let odd = vec![b'A', 0];
        assert_eq!(
            RegValue::from_raw(REG_SZ, odd.clone()),
            RegValue::Raw {
                kind: REG_SZ,
                data: odd
            }
        );
        let dword = vec![1, 0, 0, 0];
        assert_eq!(RegValue::from_raw(4, dword.clone()).to_raw_bytes(), dword);
    }

    #[test]
    fn json_form_is_stable() {
        let json = serde_json::to_string(&RegValue::binary(vec![0x40, 0x1f])).unwrap();
        assert_eq!(json, r#"{"type":"REG_BINARY","data":"401f"}"#);
        let json = serde_json::to_string(&RegValue::string("x")).unwrap();
        assert_eq!(json, r#"{"type":"REG_SZ","data":"x"}"#);
        assert_eq!(hex::decode("0A0b"), Some(vec![10, 11]));
        assert_eq!(hex::decode("0"), None);
    }
}
