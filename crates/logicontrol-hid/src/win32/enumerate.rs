// SPDX-License-Identifier: GPL-3.0-or-later

use super::handles::{DeviceInfoSet, PreparsedData, open_device, win32_code};
use super::hidp::caps;
use crate::api::{DriverInfo, HidDeviceInfo, HidEnumerator, HidError};
use crate::devprop::{
    MAX_PROPERTY_BYTES, decode_guid, decode_string, decode_string_list, utf16_until_nul,
};
use crate::guard::check_hardware_access;
use std::mem::{offset_of, size_of};
use uuid::Uuid;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_PropertyW, CM_Get_Device_ID_Size, CM_Get_Device_IDW, CM_Get_Parent,
    CR_BUFFER_SMALL, CR_SUCCESS, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA, SetupDiEnumDeviceInterfaces,
    SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceInterfaceDetailW,
};
use windows::Win32::Devices::HumanInterfaceDevice::{
    HIDD_ATTRIBUTES, HidD_GetAttributes, HidD_GetHidGuid,
};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_BusReportedDeviceDesc, DEVPKEY_Device_ContainerId, DEVPKEY_Device_DriverInfPath,
    DEVPKEY_Device_DriverProvider, DEVPKEY_Device_LocationPaths, DEVPKEY_Device_Service,
    DEVPROPTYPE,
};
use windows::Win32::Foundation::{DEVPROPKEY, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS};
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::core::{GUID, PCWSTR};

/// Upper bound on interface indices visited in one enumeration (bounded loop;
/// the legacy loop ran until `ERROR_NO_MORE_ITEMS`).
const MAX_INTERFACES: u32 = 4_096;
/// Largest `SP_DEVICE_INTERFACE_DETAIL_DATA_W` accepted, in bytes.
const MAX_INTERFACE_DETAIL_BYTES: u32 = 32 * 1024;
/// Instance ID buffer, in UTF-16 units (`MAX_DEVICE_ID_LEN` is 200).
const INSTANCE_ID_UNITS: usize = 512;

/// Lists present HID interfaces with SetupAPI and reads their attributes,
/// capabilities and devnode properties (port of `WindowsHidDeviceEnumerator`).
///
/// Devices are opened with zero desired access (attributes and capabilities
/// only). Interfaces that cannot be opened or queried are skipped, as in the
/// legacy enumerator. Only a failure to create the device information set is
/// reported as an error.
#[derive(Copy, Clone, Debug, Default)]
pub struct Win32HidEnumerator;

impl Win32HidEnumerator {
    /// Creates the enumerator. No device is touched until [`HidEnumerator::enumerate`].
    pub fn new() -> Self {
        Self
    }
}

impl HidEnumerator for Win32HidEnumerator {
    fn enumerate(&self) -> Result<Vec<HidDeviceInfo>, HidError> {
        check_hardware_access()?;

        // SAFETY: HidD_GetHidGuid has no preconditions.
        let hid_guid = unsafe { HidD_GetHidGuid() };
        // SAFETY: `hid_guid` outlives the call; no enumerator string or window.
        let raw_set = unsafe {
            SetupDiGetClassDevsW(
                Some(&hid_guid),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        }
        .map_err(|error| HidError::Io(win32_code(&error)))?;
        // SAFETY: SetupDiGetClassDevsW succeeded; we own the set.
        let set = unsafe { DeviceInfoSet::new(raw_set) };

        let mut devices = Vec::new();
        for index in 0..MAX_INTERFACES {
            match enumerate_interface(&set, &hid_guid, index) {
                Interface::End => break,
                Interface::Skip => {}
                Interface::Device(device) => devices.push(*device),
            }
        }
        Ok(devices)
    }
}

enum Interface {
    End,
    Skip,
    Device(Box<HidDeviceInfo>),
}

fn enumerate_interface(set: &DeviceInfoSet, hid_guid: &GUID, index: u32) -> Interface {
    let mut interface = SP_DEVICE_INTERFACE_DATA {
        cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
        ..SP_DEVICE_INTERFACE_DATA::default()
    };
    // SAFETY: valid set and GUID; `interface` has its cbSize set.
    let found =
        unsafe { SetupDiEnumDeviceInterfaces(**set, None, hid_guid, index, &mut interface) };
    if let Err(error) = found {
        return if win32_code(&error) == ERROR_NO_MORE_ITEMS.0 {
            Interface::End
        } else {
            Interface::Skip
        };
    }

    let mut required = 0u32;
    // SAFETY: a size query: no detail buffer, valid out pointer for the size.
    let query = unsafe {
        SetupDiGetDeviceInterfaceDetailW(**set, &interface, None, 0, Some(&mut required), None)
    };
    let insufficient =
        matches!(&query, Err(error) if win32_code(error) == ERROR_INSUFFICIENT_BUFFER.0);
    if required == 0 || !insufficient || required > MAX_INTERFACE_DETAIL_BYTES {
        return Interface::Skip;
    }

    // A u32 buffer gives the 4-byte alignment SP_DEVICE_INTERFACE_DETAIL_DATA_W needs on x64.
    let header = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
    let words = (required as usize).max(header).div_ceil(size_of::<u32>());
    let mut buffer = vec![0u32; words];
    let detail = buffer
        .as_mut_ptr()
        .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
    // cbSize is the size of the fixed structure (8 on x64, 6 on x86, where the
    // windows crate declares it packed), derived from the real type.
    // SAFETY: `buffer` is at least `header` bytes and suitably aligned; the
    // write is unaligned-tolerant for the packed x86 layout.
    unsafe {
        std::ptr::addr_of_mut!((*detail).cbSize).write_unaligned(header as u32);
    }
    let mut devinfo = SP_DEVINFO_DATA {
        cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
        ..SP_DEVINFO_DATA::default()
    };
    // SAFETY: `detail` points to `required` writable bytes with cbSize set;
    // `devinfo` has its cbSize set.
    let filled = unsafe {
        SetupDiGetDeviceInterfaceDetailW(
            **set,
            &interface,
            Some(detail),
            required,
            None,
            Some(&mut devinfo),
        )
    };
    if filled.is_err() {
        return Interface::Skip;
    }

    let offset = offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath);
    let units = (required as usize).saturating_sub(offset) / size_of::<u16>();
    // SAFETY: the path starts `offset` (4) bytes into a u32-aligned buffer of
    // at least `required` bytes, so `units` u16 values are in bounds and aligned.
    let path_units = unsafe {
        std::slice::from_raw_parts(
            buffer.as_ptr().cast::<u8>().add(offset).cast::<u16>(),
            units,
        )
    };
    let path = utf16_until_nul(path_units);
    if path.trim().is_empty() {
        return Interface::Skip;
    }

    match read_device(set, &devinfo, path) {
        Some(device) => Interface::Device(Box::new(device)),
        None => Interface::Skip,
    }
}

fn read_device(
    set: &DeviceInfoSet,
    devinfo: &SP_DEVINFO_DATA,
    path: String,
) -> Option<HidDeviceInfo> {
    // Zero desired access: attributes and capabilities only, no I/O.
    let file = open_device(&path, 0, FILE_FLAGS_AND_ATTRIBUTES(0)).ok()?;
    let mut attributes = HIDD_ATTRIBUTES {
        Size: size_of::<HIDD_ATTRIBUTES>() as u32,
        ..HIDD_ATTRIBUTES::default()
    };
    // SAFETY: valid handle; `attributes` has its Size set.
    if !unsafe { HidD_GetAttributes(file.raw(), &mut attributes) } {
        return None;
    }
    let preparsed = PreparsedData::from_handle(&file).ok()?;
    let caps = caps(&preparsed).ok()?;
    drop(preparsed);
    drop(file);

    let instance_id = read_instance_id(set, devinfo);
    let devinst = devinfo.DevInst;
    let mut parent = 0u32;
    // SAFETY: valid out pointer; `devinst` came from SetupAPI.
    let parent =
        (unsafe { CM_Get_Parent(&mut parent, devinst, 0) } == CR_SUCCESS).then_some(parent);

    let container_id = read_guid(devinst, &DEVPKEY_Device_ContainerId)
        .or_else(|| parent.and_then(|p| read_guid(p, &DEVPKEY_Device_ContainerId)));
    let mut location_paths = read_string_list(devinst, &DEVPKEY_Device_LocationPaths);
    if location_paths.is_empty()
        && let Some(p) = parent
    {
        location_paths = read_string_list(p, &DEVPKEY_Device_LocationPaths);
    }

    Some(HidDeviceInfo {
        path,
        instance_id,
        vendor_id: attributes.VendorID,
        product_id: attributes.ProductID,
        version: attributes.VersionNumber,
        usage_page: caps.UsagePage,
        usage: caps.Usage,
        input_report_len: caps.InputReportByteLength,
        output_report_len: caps.OutputReportByteLength,
        feature_report_len: caps.FeatureReportByteLength,
        container_id,
        location_paths,
        parent_instance_id: parent.and_then(read_device_instance_id),
        bus_reported_description: read_string_with_parent(
            devinst,
            parent,
            &DEVPKEY_Device_BusReportedDeviceDesc,
        ),
        driver: DriverInfo {
            service: read_string_with_parent(devinst, parent, &DEVPKEY_Device_Service),
            provider: read_string_with_parent(devinst, parent, &DEVPKEY_Device_DriverProvider),
            inf_path: read_string_with_parent(devinst, parent, &DEVPKEY_Device_DriverInfPath),
        },
    })
}

fn read_instance_id(set: &DeviceInfoSet, devinfo: &SP_DEVINFO_DATA) -> String {
    let mut buffer = [0u16; INSTANCE_ID_UNITS];
    // SAFETY: valid set and devinfo; the binding passes the buffer's pointer and length.
    match unsafe { SetupDiGetDeviceInstanceIdW(**set, devinfo, Some(&mut buffer), None) } {
        Ok(()) => utf16_until_nul(&buffer),
        Err(_) => String::new(),
    }
}

fn read_device_instance_id(devinst: u32) -> Option<String> {
    let mut length = 0u32;
    // SAFETY: valid out pointer.
    if unsafe { CM_Get_Device_ID_Size(&mut length, devinst, 0) } != CR_SUCCESS {
        return None;
    }
    let length = usize::try_from(length).ok()?.min(INSTANCE_ID_UNITS);
    let mut buffer = vec![0u16; length + 1];
    // SAFETY: the binding passes the buffer's pointer and length.
    if unsafe { CM_Get_Device_IDW(devinst, &mut buffer, 0) } != CR_SUCCESS {
        return None;
    }
    Some(utf16_until_nul(&buffer[..length]))
}

/// Attempts at reading one property: the property can change size between the
/// size query and the read (for example while a device re-enumerates).
const PROPERTY_READ_ATTEMPTS: usize = 3;

/// `CM_Get_DevNode_PropertyW` in the two-call pattern (size query, then read).
///
/// If the property grew between the two calls (`CR_BUFFER_SMALL` on the read)
/// the read is retried with the new size, a bounded number of times; the
/// legacy enumerator treated that race as "absent". The returned length is
/// never more than the buffer, whatever the API reports.
fn read_property(devinst: u32, key: &DEVPROPKEY) -> Option<(u32, Vec<u8>)> {
    let mut property_type = DEVPROPTYPE::default();
    let mut size = 0u32;
    // SAFETY: a size query with no buffer; valid key and out pointers.
    let result =
        unsafe { CM_Get_DevNode_PropertyW(devinst, key, &mut property_type, None, &mut size, 0) };
    if result != CR_BUFFER_SMALL {
        return None;
    }
    for _ in 0..PROPERTY_READ_ATTEMPTS {
        if size == 0 || size > MAX_PROPERTY_BYTES {
            return None;
        }
        let mut buffer = vec![0u8; size as usize];
        let mut written = size;
        // SAFETY: `buffer` has `size` writable bytes, which is what `written` tells the API.
        let result = unsafe {
            CM_Get_DevNode_PropertyW(
                devinst,
                key,
                &mut property_type,
                Some(buffer.as_mut_ptr()),
                &mut written,
                0,
            )
        };
        match result {
            CR_SUCCESS => {
                buffer.truncate((written as usize).min(buffer.len()));
                return Some((property_type.0, buffer));
            }
            // Grew in the meantime: `written` now holds the required size.
            CR_BUFFER_SMALL if written > size => size = written,
            _ => return None,
        }
    }
    None
}

fn read_guid(devinst: u32, key: &DEVPROPKEY) -> Option<Uuid> {
    let (property_type, bytes) = read_property(devinst, key)?;
    decode_guid(property_type, &bytes)
}

fn read_string(devinst: u32, key: &DEVPROPKEY) -> Option<String> {
    let (property_type, bytes) = read_property(devinst, key)?;
    decode_string(property_type, &bytes)
}

fn read_string_list(devinst: u32, key: &DEVPROPKEY) -> Vec<String> {
    read_property(devinst, key)
        .map(|(property_type, bytes)| decode_string_list(property_type, &bytes))
        .unwrap_or_default()
}

fn read_string_with_parent(devinst: u32, parent: Option<u32>, key: &DEVPROPKEY) -> Option<String> {
    read_string(devinst, key).or_else(|| parent.and_then(|p| read_string(p, key)))
}
