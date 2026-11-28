// SPDX-License-Identifier: GPL-3.0-or-later

//! `HidP_*` wrappers: capabilities, the input descriptor and the field reader
//! used by [`crate::input::parse_input_report`].

use super::handles::PreparsedData;
use crate::api::HidError;
use crate::calibration::{
    STEERING_LINK_COLLECTION, STEERING_USAGE, STEERING_USAGE_PAGE, steering_bounds,
};
use crate::input::{ButtonCapability, InputDescriptor, ReportFieldReader, ValueCapability};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HIDP_BUTTON_CAPS, HIDP_CAPS, HIDP_STATUS_SUCCESS, HIDP_VALUE_CAPS, HidP_GetButtonCaps,
    HidP_GetCaps, HidP_GetSpecificValueCaps, HidP_GetUsageValue, HidP_GetUsages, HidP_GetValueCaps,
    HidP_Input, PHIDP_PREPARSED_DATA,
};
use windows::Win32::Foundation::NTSTATUS;

fn status_error(function: &str, status: NTSTATUS) -> HidError {
    HidError::InvalidData(format!(
        "{function} failed with HID status 0x{:08X}",
        status.0 as u32
    ))
}

/// `HidP_GetCaps`.
pub(crate) fn caps(preparsed: &PreparsedData) -> Result<HIDP_CAPS, HidError> {
    let mut caps = HIDP_CAPS::default();
    // SAFETY: `preparsed` is valid for its lifetime and `caps` is a valid out pointer.
    let status = unsafe { HidP_GetCaps(preparsed.raw(), &mut caps) };
    if status == HIDP_STATUS_SUCCESS {
        Ok(caps)
    } else {
        Err(status_error("HidP_GetCaps", status))
    }
}

/// Reads a C `BOOLEAN` member without materialising a Rust `bool`, so that a
/// value other than 0/1 written by hid.dll cannot be undefined behaviour.
///
/// # Safety
/// `field` must point to a readable byte.
unsafe fn read_boolean(field: *const bool) -> bool {
    // SAFETY: guaranteed readable by the caller; read as a plain byte.
    unsafe { field.cast::<u8>().read() != 0 }
}

/// Reads every input value capability.
fn value_caps(preparsed: &PreparsedData, count: u16) -> Result<Vec<HIDP_VALUE_CAPS>, HidError> {
    let mut length = count;
    let mut caps = vec![HIDP_VALUE_CAPS::default(); usize::from(count)];
    if count > 0 {
        // SAFETY: `caps` has room for `length` entries; HidP writes at most
        // that many and updates `length`.
        let status = unsafe {
            HidP_GetValueCaps(HidP_Input, caps.as_mut_ptr(), &mut length, preparsed.raw())
        };
        if status != HIDP_STATUS_SUCCESS {
            return Err(status_error("HidP_GetValueCaps", status));
        }
    }
    caps.truncate(usize::from(length.min(count)));
    Ok(caps)
}

/// Reads every input button capability.
fn button_caps(preparsed: &PreparsedData, count: u16) -> Result<Vec<HIDP_BUTTON_CAPS>, HidError> {
    let mut length = count;
    let mut caps = vec![HIDP_BUTTON_CAPS::default(); usize::from(count)];
    if count > 0 {
        // SAFETY: `caps` has room for `length` entries; HidP writes at most
        // that many and updates `length`.
        let status = unsafe {
            HidP_GetButtonCaps(HidP_Input, caps.as_mut_ptr(), &mut length, preparsed.raw())
        };
        if status != HIDP_STATUS_SUCCESS {
            return Err(status_error("HidP_GetButtonCaps", status));
        }
    }
    caps.truncate(usize::from(length.min(count)));
    Ok(caps)
}

/// Converts the device's HIDP capabilities into the pure [`InputDescriptor`].
pub(crate) fn input_descriptor(
    preparsed: &PreparsedData,
    caps: &HIDP_CAPS,
) -> Result<InputDescriptor, HidError> {
    let values = value_caps(preparsed, caps.NumberInputValueCaps)?
        .iter()
        .map(|cap| {
            // SAFETY: `cap` is a live element; IsRange is a BOOLEAN byte.
            let is_range = unsafe { read_boolean(std::ptr::addr_of!(cap.IsRange)) };
            // SAFETY: both union variants consist of plain u16 fields, so
            // either interpretation is a valid value; IsRange selects the meaningful one.
            let (first, last) = unsafe {
                if is_range {
                    (cap.Anonymous.Range.UsageMin, cap.Anonymous.Range.UsageMax)
                } else {
                    (cap.Anonymous.NotRange.Usage, cap.Anonymous.NotRange.Usage)
                }
            };
            ValueCapability {
                usage_page: cap.UsagePage,
                link_collection: cap.LinkCollection,
                usage_first: first,
                usage_last: last,
                bit_size: cap.BitSize,
                logical_minimum: cap.LogicalMin,
                logical_maximum: cap.LogicalMax,
            }
        })
        .collect();

    let buttons = button_caps(preparsed, caps.NumberInputButtonCaps)?
        .iter()
        .map(|cap| {
            // SAFETY: `cap` is a live element; IsRange is a BOOLEAN byte.
            let is_range = unsafe { read_boolean(std::ptr::addr_of!(cap.IsRange)) };
            // SAFETY: both union variants consist of plain u16 fields.
            let (first, last) = unsafe {
                if is_range {
                    (cap.Anonymous.Range.UsageMin, cap.Anonymous.Range.UsageMax)
                } else {
                    (cap.Anonymous.NotRange.Usage, cap.Anonymous.NotRange.Usage)
                }
            };
            ButtonCapability {
                usage_page: cap.UsagePage,
                link_collection: cap.LinkCollection,
                usage_first: first,
                usage_last: last,
            }
        })
        .collect();

    Ok(InputDescriptor { values, buttons })
}

/// The steering axis logical bounds, read like the legacy monitor
/// (`HidP_GetSpecificValueCaps` for Generic Desktop / X in link collection 0,
/// first match).
pub(crate) fn steering_logical_bounds(preparsed: &PreparsedData) -> Result<(u32, u32), HidError> {
    let caps = caps(preparsed)?;
    let count = caps.NumberInputValueCaps;
    if count == 0 {
        return Err(HidError::InvalidData(
            "the HID descriptor has no input value capabilities".to_owned(),
        ));
    }
    let mut length = count;
    let mut values = vec![HIDP_VALUE_CAPS::default(); usize::from(count)];
    // SAFETY: `values` has room for `length` entries; HidP writes at most that
    // many and updates `length`.
    let status = unsafe {
        HidP_GetSpecificValueCaps(
            HidP_Input,
            Some(STEERING_USAGE_PAGE),
            Some(STEERING_LINK_COLLECTION),
            Some(STEERING_USAGE),
            values.as_mut_ptr(),
            &mut length,
            preparsed.raw(),
        )
    };
    if status != HIDP_STATUS_SUCCESS || length == 0 {
        return Err(HidError::InvalidData(format!(
            "the HID descriptor does not expose a steering X-axis value capability (status 0x{:08X})",
            status.0 as u32
        )));
    }
    let steering = &values[0];
    steering_bounds(steering.LogicalMin, steering.LogicalMax)
}

/// Reads the steering value from one input report.
pub(crate) fn steering_value(preparsed: &PreparsedData, report: &[u8]) -> Result<u32, HidError> {
    let mut value = 0u32;
    // SAFETY: `preparsed` is valid, `value` is a valid out pointer, and the
    // binding passes `report`'s pointer and length.
    let status = unsafe {
        HidP_GetUsageValue(
            HidP_Input,
            STEERING_USAGE_PAGE,
            Some(STEERING_LINK_COLLECTION),
            STEERING_USAGE,
            &mut value,
            preparsed.raw(),
            report,
        )
    };
    if status == HIDP_STATUS_SUCCESS {
        Ok(value)
    } else {
        Err(status_error("HidP_GetUsageValue", status))
    }
}

/// [`ReportFieldReader`] over `HidP_GetUsageValue` / `HidP_GetUsages`.
pub(crate) struct HidpFieldReader<'a> {
    pub(crate) preparsed: PHIDP_PREPARSED_DATA,
    pub(crate) report: &'a mut [u8],
}

impl ReportFieldReader for HidpFieldReader<'_> {
    fn usage_value(&mut self, usage_page: u16, link_collection: u16, usage: u16) -> Option<u32> {
        let mut value = 0u32;
        // SAFETY: the preparsed data outlives this reader, `value` is a valid
        // out pointer, and the binding passes the report's pointer and length.
        let status = unsafe {
            HidP_GetUsageValue(
                HidP_Input,
                usage_page,
                Some(link_collection),
                usage,
                &mut value,
                self.preparsed,
                self.report,
            )
        };
        (status == HIDP_STATUS_SUCCESS).then_some(value)
    }

    fn pressed_usages(
        &mut self,
        usage_page: u16,
        link_collection: u16,
        capacity: usize,
    ) -> Option<Vec<u16>> {
        let mut usages = vec![0u16; capacity];
        let mut length = u32::try_from(capacity).ok()?;
        // SAFETY: `usages` has room for `length` entries; HidP writes at most
        // that many and updates `length`. The report slice is valid.
        let status = unsafe {
            HidP_GetUsages(
                HidP_Input,
                usage_page,
                Some(link_collection),
                usages.as_mut_ptr(),
                &mut length,
                self.preparsed,
                self.report,
            )
        };
        if status != HIDP_STATUS_SUCCESS {
            return None;
        }
        usages.truncate((length as usize).min(capacity));
        Some(usages)
    }
}
