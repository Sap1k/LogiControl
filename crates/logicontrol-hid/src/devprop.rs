// SPDX-License-Identifier: GPL-3.0-or-later

//! Pure decoding of devnode property buffers returned by
//! `CM_Get_DevNode_PropertyW`, matching the legacy enumerator.

use uuid::Uuid;

/// `DEVPROP_TYPE_GUID`.
pub const DEVPROP_TYPE_GUID: u32 = 0x0000_000D;
/// `DEVPROP_TYPE_STRING`.
pub const DEVPROP_TYPE_STRING: u32 = 0x0000_0012;
/// `DEVPROP_TYPE_STRING_LIST`.
pub const DEVPROP_TYPE_STRING_LIST: u32 = 0x0000_2012;

/// Largest property buffer the enumerator accepts, in bytes. Larger properties
/// are treated as absent (bounded allocation at a trust boundary).
pub const MAX_PROPERTY_BYTES: u32 = 64 * 1024;

/// Decodes a `DEVPROP_TYPE_GUID` property. Like .NET `new Guid(bytes)`, the
/// first three fields are little-endian.
pub fn decode_guid(property_type: u32, bytes: &[u8]) -> Option<Uuid> {
    if property_type != DEVPROP_TYPE_GUID {
        return None;
    }
    let raw: [u8; 16] = bytes.get(..16)?.try_into().ok()?;
    Some(Uuid::from_bytes_le(raw))
}

fn utf16_units(bytes: &[u8]) -> Vec<u16> {
    let (pairs, _odd_trailing_byte) = bytes.as_chunks::<2>();
    pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect()
}

/// Decodes a `DEVPROP_TYPE_STRING` property, trimming trailing NULs.
/// Invalid UTF-16 is replaced with U+FFFD, like `Encoding.Unicode.GetString`.
pub fn decode_string(property_type: u32, bytes: &[u8]) -> Option<String> {
    if property_type != DEVPROP_TYPE_STRING {
        return None;
    }
    let text = String::from_utf16_lossy(&utf16_units(bytes));
    Some(text.trim_end_matches('\0').to_owned())
}

/// Decodes a `DEVPROP_TYPE_STRING_LIST` property (a NUL-separated,
/// double-NUL-terminated list), dropping empty entries. Any other type
/// yields an empty list.
pub fn decode_string_list(property_type: u32, bytes: &[u8]) -> Vec<String> {
    if property_type != DEVPROP_TYPE_STRING_LIST {
        return Vec::new();
    }
    String::from_utf16_lossy(&utf16_units(bytes))
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Reads a NUL-terminated UTF-16 string from a buffer of UTF-16 units,
/// stopping at the first NUL or the end of the buffer.
pub fn utf16_until_nul(units: &[u16]) -> String {
    let end = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16_bytes(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn guid_uses_dotnet_byte_order() {
        // 8C7ED206-3F8A-4827-B3AB-AE9E1FAEFC6C as .NET Guid.ToByteArray().
        let bytes = [
            0x06, 0xD2, 0x7E, 0x8C, 0x8A, 0x3F, 0x27, 0x48, 0xB3, 0xAB, 0xAE, 0x9E, 0x1F, 0xAE,
            0xFC, 0x6C,
        ];
        assert_eq!(
            decode_guid(DEVPROP_TYPE_GUID, &bytes),
            Some(Uuid::from_u128(0x8C7ED206_3F8A_4827_B3AB_AE9E1FAEFC6C))
        );
        assert_eq!(decode_guid(DEVPROP_TYPE_STRING, &bytes), None);
        assert_eq!(decode_guid(DEVPROP_TYPE_GUID, &bytes[..15]), None);
    }

    #[test]
    fn string_trims_trailing_nuls_and_checks_type() {
        let bytes = utf16_bytes("HidUsb\0");
        assert_eq!(
            decode_string(DEVPROP_TYPE_STRING, &bytes).as_deref(),
            Some("HidUsb")
        );
        assert_eq!(decode_string(DEVPROP_TYPE_STRING_LIST, &bytes), None);
        assert_eq!(
            decode_string(DEVPROP_TYPE_STRING, &utf16_bytes("\0\0")).as_deref(),
            Some("")
        );
    }

    #[test]
    fn string_list_splits_and_drops_empty_entries() {
        let bytes = utf16_bytes("PCIROOT(0)#PCI(0803)#USBROOT(0)#USB(2)\0ACPI(_SB_)\0\0");
        assert_eq!(
            decode_string_list(DEVPROP_TYPE_STRING_LIST, &bytes),
            vec![
                "PCIROOT(0)#PCI(0803)#USBROOT(0)#USB(2)".to_owned(),
                "ACPI(_SB_)".to_owned()
            ]
        );
        assert!(decode_string_list(DEVPROP_TYPE_STRING, &bytes).is_empty());
        assert!(decode_string_list(DEVPROP_TYPE_STRING_LIST, &[]).is_empty());
    }

    #[test]
    fn invalid_utf16_is_replaced() {
        let bytes = [0x00, 0xD8, 0x41, 0x00]; // lone high surrogate, then 'A'
        assert_eq!(
            decode_string(DEVPROP_TYPE_STRING, &bytes).as_deref(),
            Some("\u{FFFD}A")
        );
    }

    #[test]
    fn utf16_until_nul_stops_at_nul_or_end() {
        let units: Vec<u16> = "abc\0def".encode_utf16().collect();
        assert_eq!(utf16_until_nul(&units), "abc");
        let units: Vec<u16> = "abc".encode_utf16().collect();
        assert_eq!(utf16_until_nul(&units), "abc");
    }
}
