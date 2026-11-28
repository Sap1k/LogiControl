// SPDX-License-Identifier: GPL-3.0-or-later

//! Pure input-report parsing (the platform-independent half of the legacy
//! `WindowsHidInputReader.Parse`).
//!
//! The Win32 implementation converts `HIDP_VALUE_CAPS` / `HIDP_BUTTON_CAPS`
//! into [`ValueCapability`] / [`ButtonCapability`] once per device and
//! implements [`ReportFieldReader`] with `HidP_GetUsageValue` and
//! `HidP_GetUsages`. Everything else, including the 32-value and 128-button
//! caps, button de-duplication and ordering, and sign extension, happens here.

use crate::api::{HidInputReport, HidInputValue};
use std::collections::BTreeSet;
use std::time::SystemTime;

/// At most this many values are reported per input report.
pub const MAX_INPUT_VALUES: usize = 32;
/// At most this many pressed buttons are reported per input report.
pub const MAX_PRESSED_BUTTONS: usize = 128;

/// One input value capability (`HIDP_VALUE_CAPS`), with ranges and single
/// usages both expressed as an inclusive usage range.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct ValueCapability {
    pub usage_page: u16,
    pub link_collection: u16,
    /// First usage (`Range.UsageMin`, or `NotRange.Usage`).
    pub usage_first: u16,
    /// Last usage, inclusive (`Range.UsageMax`, or `NotRange.Usage`).
    pub usage_last: u16,
    /// Field width in bits (`BitSize`).
    pub bit_size: u16,
    pub logical_minimum: i32,
    pub logical_maximum: i32,
}

/// One input button capability (`HIDP_BUTTON_CAPS`).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct ButtonCapability {
    pub usage_page: u16,
    pub link_collection: u16,
    /// First usage (`Range.UsageMin`, or `NotRange.Usage`).
    pub usage_first: u16,
    /// Last usage, inclusive (`Range.UsageMax`, or `NotRange.Usage`).
    pub usage_last: u16,
}

/// The input capabilities of one HID collection, read once when a device is opened.
#[derive(Clone, Eq, PartialEq, Hash, Debug, Default)]
pub struct InputDescriptor {
    pub values: Vec<ValueCapability>,
    pub buttons: Vec<ButtonCapability>,
}

/// Extracts fields from one raw input report.
pub trait ReportFieldReader {
    /// The raw (unsigned, unextended) value of a usage, or `None` when the
    /// usage is absent from this report (`HidP_GetUsageValue` failed).
    fn usage_value(&mut self, usage_page: u16, link_collection: u16, usage: u16) -> Option<u32>;

    /// The pressed usages on a page, at most `capacity` of them, or `None`
    /// when they cannot be read (`HidP_GetUsages` failed, including
    /// "buffer too small").
    fn pressed_usages(
        &mut self,
        usage_page: u16,
        link_collection: u16,
        capacity: usize,
    ) -> Option<Vec<u16>>;
}

/// Sign-extends a raw value whose descriptor allows negative values.
///
/// Like the legacy reader, values are returned unchanged when the logical
/// minimum is non-negative or the bit size is 0 or at least 32.
pub fn decode_value(raw: u32, logical_minimum: i32, bit_size: u16) -> i32 {
    if logical_minimum >= 0 || bit_size == 0 || bit_size >= 32 {
        return raw as i32;
    }
    let shift = 32 - u32::from(bit_size);
    ((raw << shift) as i32) >> shift
}

/// Buffer size the legacy reader passes to `HidP_GetUsages` for one button capability.
///
/// `min(last - first + 1, 128)`, computed like the C# original: an inverted
/// range wraps to a huge count and is therefore clamped to 128.
pub fn button_capacity(capability: &ButtonCapability) -> usize {
    let span = (i32::from(capability.usage_last) - i32::from(capability.usage_first) + 1) as u32;
    span.min(MAX_PRESSED_BUTTONS as u32) as usize
}

/// Parses one input report.
///
/// Values are read in capability order, one per usage of each range, until
/// [`MAX_INPUT_VALUES`] have been collected; absent usages are skipped.
/// Pressed buttons are de-duplicated, capped at [`MAX_PRESSED_BUTTONS`] in
/// discovery order and returned in ascending usage order. Button "numbers"
/// are the HID usages, exactly as the legacy reader reported them.
pub fn parse_input_report<R: ReportFieldReader + ?Sized>(
    sequence: u64,
    sampled_at: SystemTime,
    descriptor: &InputDescriptor,
    reader: &mut R,
) -> HidInputReport {
    let mut values = Vec::with_capacity(descriptor.values.len().min(MAX_INPUT_VALUES));
    'capabilities: for capability in &descriptor.values {
        for usage in capability.usage_first..=capability.usage_last {
            if values.len() >= MAX_INPUT_VALUES {
                break 'capabilities;
            }
            if let Some(raw) =
                reader.usage_value(capability.usage_page, capability.link_collection, usage)
            {
                values.push(HidInputValue {
                    usage_page: capability.usage_page,
                    usage,
                    raw_value: decode_value(raw, capability.logical_minimum, capability.bit_size),
                    logical_minimum: capability.logical_minimum,
                    logical_maximum: capability.logical_maximum,
                });
            }
        }
    }

    let mut pressed = BTreeSet::new();
    for capability in &descriptor.buttons {
        let Some(usages) = reader.pressed_usages(
            capability.usage_page,
            capability.link_collection,
            button_capacity(capability),
        ) else {
            continue;
        };
        for usage in usages {
            if pressed.len() < MAX_PRESSED_BUTTONS {
                pressed.insert(usage);
            }
        }
    }

    HidInputReport {
        sequence,
        sampled_at,
        values,
        pressed_buttons: pressed.into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[derive(Default)]
    struct MapReader {
        values: HashMap<(u16, u16, u16), u32>,
        buttons: HashMap<(u16, u16), Vec<u16>>,
        button_requests: Vec<(u16, u16, usize)>,
    }

    impl ReportFieldReader for MapReader {
        fn usage_value(&mut self, page: u16, link: u16, usage: u16) -> Option<u32> {
            self.values.get(&(page, link, usage)).copied()
        }

        fn pressed_usages(&mut self, page: u16, link: u16, capacity: usize) -> Option<Vec<u16>> {
            self.button_requests.push((page, link, capacity));
            let usages = self.buttons.get(&(page, link))?;
            // Mirrors HIDP_STATUS_BUFFER_TOO_SMALL.
            (usages.len() <= capacity).then(|| usages.clone())
        }
    }

    fn value(page: u16, first: u16, last: u16, bits: u16, min: i32, max: i32) -> ValueCapability {
        ValueCapability {
            usage_page: page,
            link_collection: 0,
            usage_first: first,
            usage_last: last,
            bit_size: bits,
            logical_minimum: min,
            logical_maximum: max,
        }
    }

    fn button(first: u16, last: u16) -> ButtonCapability {
        ButtonCapability {
            usage_page: 0x09,
            link_collection: 0,
            usage_first: first,
            usage_last: last,
        }
    }

    #[test]
    fn sign_extension_follows_legacy_rules() {
        assert_eq!(decode_value(0x3FF, 0, 10), 0x3FF);
        assert_eq!(decode_value(0x3FF, -512, 10), -1);
        assert_eq!(decode_value(0x200, -512, 10), -512);
        assert_eq!(decode_value(0x1FF, -512, 10), 511);
        assert_eq!(decode_value(0x80, -128, 8), -128);
        assert_eq!(decode_value(0xFFFF_FFFF, -1, 32), -1);
        assert_eq!(decode_value(0xFFFF_FFFF, -1, 0), -1);
        assert_eq!(decode_value(0x7, -4, 3), -1);
        assert_eq!(decode_value(0x1, -1, 1), -1);
    }

    #[test]
    fn values_follow_capability_order_and_skip_absent_usages() {
        let descriptor = InputDescriptor {
            values: vec![
                value(0x01, 0x30, 0x30, 14, 0, 16_383),
                value(0x01, 0x31, 0x33, 8, 0, 255),
                value(0x01, 0x39, 0x39, 4, -1, 7),
            ],
            buttons: vec![],
        };
        let mut reader = MapReader::default();
        reader.values.insert((0x01, 0, 0x30), 8_192);
        reader.values.insert((0x01, 0, 0x31), 255);
        reader.values.insert((0x01, 0, 0x33), 10);
        reader.values.insert((0x01, 0, 0x39), 0xF);

        let at = SystemTime::UNIX_EPOCH;
        let report = parse_input_report(7, at, &descriptor, &mut reader);
        assert_eq!(report.sequence, 7);
        assert_eq!(report.sampled_at, at);
        let usages: Vec<(u16, i32)> = report
            .values
            .iter()
            .map(|v| (v.usage, v.raw_value))
            .collect();
        assert_eq!(
            usages,
            vec![(0x30, 8_192), (0x31, 255), (0x33, 10), (0x39, -1)]
        );
        assert_eq!(report.values[0].logical_maximum, 16_383);
        assert!(report.pressed_buttons.is_empty());
    }

    #[test]
    fn values_are_capped_at_thirty_two() {
        let descriptor = InputDescriptor {
            values: vec![value(0x01, 0, 19, 8, 0, 255), value(0x02, 0, 19, 8, 0, 255)],
            buttons: vec![],
        };
        let mut reader = MapReader::default();
        for usage in 0..20 {
            reader.values.insert((0x01, 0, usage), 1);
            reader.values.insert((0x02, 0, usage), 2);
        }
        let report = parse_input_report(1, SystemTime::UNIX_EPOCH, &descriptor, &mut reader);
        assert_eq!(report.values.len(), MAX_INPUT_VALUES);
        assert_eq!(
            report
                .values
                .iter()
                .filter(|v| v.usage_page == 0x02)
                .count(),
            12
        );
    }

    #[test]
    fn usage_range_ending_at_u16_max_terminates() {
        let descriptor = InputDescriptor {
            values: vec![value(0xFF00, 0xFFFE, 0xFFFF, 8, 0, 255)],
            buttons: vec![],
        };
        let mut reader = MapReader::default();
        reader.values.insert((0xFF00, 0, 0xFFFF), 3);
        let report = parse_input_report(1, SystemTime::UNIX_EPOCH, &descriptor, &mut reader);
        assert_eq!(report.values.len(), 1);
        assert_eq!(report.values[0].usage, 0xFFFF);
    }

    #[test]
    fn buttons_are_deduplicated_sorted_and_failed_reads_skipped() {
        let descriptor = InputDescriptor {
            values: vec![],
            // Two capabilities on the same page and collection both return the
            // full pressed set (HidP_GetUsages is per page, not per capability).
            buttons: vec![button(1, 16), button(17, 21)],
        };
        let mut reader = MapReader::default();
        reader.buttons.insert((0x09, 0), vec![17, 3, 1]);
        let report = parse_input_report(1, SystemTime::UNIX_EPOCH, &descriptor, &mut reader);
        assert_eq!(report.pressed_buttons, vec![1, 3, 17]);
        assert_eq!(reader.button_requests, vec![(0x09, 0, 16), (0x09, 0, 5)]);

        // Too many pressed usages for the second capability's buffer: skipped there.
        reader.buttons.insert((0x09, 0), vec![1, 2, 3, 4, 5, 6]);
        let report = parse_input_report(2, SystemTime::UNIX_EPOCH, &descriptor, &mut reader);
        assert_eq!(report.pressed_buttons, vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn buttons_are_capped_at_one_hundred_twenty_eight() {
        let descriptor = InputDescriptor {
            values: vec![],
            buttons: vec![
                ButtonCapability {
                    usage_page: 0x09,
                    link_collection: 0,
                    usage_first: 1,
                    usage_last: 200,
                },
                ButtonCapability {
                    usage_page: 0x0A,
                    link_collection: 0,
                    usage_first: 1,
                    usage_last: 200,
                },
            ],
        };
        let mut reader = MapReader::default();
        reader.buttons.insert((0x09, 0), (1..=100).collect());
        reader.buttons.insert((0x0A, 0), (101..=200).collect());
        let report = parse_input_report(1, SystemTime::UNIX_EPOCH, &descriptor, &mut reader);
        assert_eq!(report.pressed_buttons.len(), MAX_PRESSED_BUTTONS);
        assert_eq!(report.pressed_buttons.first(), Some(&1));
        assert_eq!(report.pressed_buttons.last(), Some(&128));
    }

    #[test]
    fn button_capacity_matches_legacy_arithmetic() {
        assert_eq!(button_capacity(&button(1, 1)), 1);
        assert_eq!(button_capacity(&button(1, 21)), 21);
        assert_eq!(button_capacity(&button(1, 400)), 128);
        assert_eq!(button_capacity(&button(5, 4)), 0);
        assert_eq!(
            button_capacity(&button(5, 1)),
            128,
            "inverted range wraps like C#"
        );
    }
}
