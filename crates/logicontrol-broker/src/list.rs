// SPDX-License-Identifier: GPL-3.0-or-later

//! `list`: read-only enumeration of Logitech HID joysticks without a broker.
//!
//! It only enumerates (SetupAPI and HID attribute queries); no device is
//! opened for output and nothing is written. It honours the hardware guard
//! before touching any device API.

use crate::commands::Outcome;
use crate::exit::Exit;
use crate::format;
use logicontrol_hid::guard::FORBID_HID_ENV;
use logicontrol_hid::{HidDeviceInfo, HidEnumerator, HidError};
use logicontrol_protocol::WheelModel;
use logicontrol_protocol::catalog::{LOGITECH_VENDOR_ID, UsbPresentationMode, try_identify};
use serde::Serialize;

/// Printed when the guard forbids enumeration.
pub fn forbidden_list_message() -> String {
    format!(
        "error: hardware access is forbidden in this process ({FORBID_HID_ENV} is set); no HID \
         devices were enumerated."
    )
}

/// One listed device (JSON field names are camelCase).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedDevice {
    pub path: String,
    pub instance_id: String,
    pub vendor_id: u16,
    pub product_id: u16,
    /// USB `bcdDevice` (`HIDD_ATTRIBUTES.VersionNumber`).
    pub revision: u16,
    /// The physical model, when the catalog identifies it from PID *and* revision.
    pub model: Option<WheelModel>,
    pub model_name: Option<String>,
    /// The presentation (mode) the PID stands for, when identified.
    pub presentation: Option<String>,
    /// Whether the device already uses its native presentation.
    pub native_mode: Option<bool>,
    pub input_report_len: u16,
    pub output_report_len: u16,
    pub feature_report_len: u16,
    pub driver_service: Option<String>,
    pub driver_provider: Option<String>,
    pub driver_inf_path: Option<String>,
}

fn presentation_label(mode: UsbPresentationMode) -> &'static str {
    match mode {
        UsbPresentationMode::DrivingForceCompatibility => "Driving Force compatibility mode",
        UsbPresentationMode::DrivingForcePro => "Driving Force Pro mode",
        UsbPresentationMode::G25 => "G25 mode",
        UsbPresentationMode::DrivingForceGT => "Driving Force GT mode",
        UsbPresentationMode::G27 => "G27 mode",
    }
}

impl ListedDevice {
    fn from_info(device: &HidDeviceInfo) -> Self {
        let identity = try_identify(device.vendor_id, device.product_id, device.version);
        Self {
            path: device.path.clone(),
            instance_id: device.instance_id.clone(),
            vendor_id: device.vendor_id,
            product_id: device.product_id,
            revision: device.version,
            model: identity.map(|i| i.model()),
            model_name: identity.map(|i| i.definition.display_name.to_owned()),
            presentation: identity.map(|i| presentation_label(i.presentation.mode).to_owned()),
            native_mode: identity.map(|i| i.is_preferred_mode()),
            input_report_len: device.input_report_len,
            output_report_len: device.output_report_len,
            feature_report_len: device.feature_report_len,
            driver_service: device.driver.service.clone(),
            driver_provider: device.driver.provider.clone(),
            driver_inf_path: device.driver.inf_path.clone(),
        }
    }
}

/// Logitech (`046D`) Generic Desktop / Joystick interfaces, identified.
pub fn supported_looking(devices: &[HidDeviceInfo]) -> Vec<ListedDevice> {
    devices
        .iter()
        .filter(|device| device.vendor_id == LOGITECH_VENDOR_ID && device.is_joystick())
        .map(ListedDevice::from_info)
        .collect()
}

/// Text output.
pub fn devices_text(devices: &[ListedDevice]) -> String {
    if devices.is_empty() {
        return "No Logitech HID joysticks were found.\n".to_owned();
    }
    let rows: Vec<Vec<String>> = devices
        .iter()
        .map(|d| {
            vec![
                format!("{:04X}", d.product_id),
                format!("{:04X}", d.revision),
                d.model_name
                    .clone()
                    .unwrap_or_else(|| "unknown (read-only)".to_owned()),
                d.presentation.clone().unwrap_or_else(|| "-".to_owned()),
                format!(
                    "{}/{}/{}",
                    d.input_report_len, d.output_report_len, d.feature_report_len
                ),
                d.driver_service.clone().unwrap_or_else(|| "-".to_owned()),
            ]
        })
        .collect();
    let mut out = format::table(
        &[
            "PID",
            "REV",
            "MODEL",
            "PRESENTATION",
            "REPORTS I/O/F",
            "DRIVER",
        ],
        &rows,
    );
    for d in devices {
        out.push_str(&format!(
            "{:04X} {:04X}: {}\n",
            d.product_id, d.revision, d.path
        ));
    }
    out
}

/// Runs `list`. `enumerator` is only called when `forbidden` is false.
pub fn run(
    json: bool,
    forbidden: bool,
    enumerator: impl FnOnce() -> Box<dyn HidEnumerator>,
) -> Outcome {
    if forbidden {
        return Outcome {
            stdout: String::new(),
            stderr: forbidden_list_message() + "\n",
            exit: Exit::HardwareForbidden,
        };
    }
    match enumerator().enumerate() {
        Ok(devices) => {
            let listed = supported_looking(&devices);
            Outcome {
                stdout: if json {
                    format::json(&listed)
                } else {
                    devices_text(&listed)
                },
                stderr: String::new(),
                exit: Exit::Ok,
            }
        }
        Err(HidError::Forbidden) => Outcome {
            stdout: String::new(),
            stderr: forbidden_list_message() + "\n",
            exit: Exit::HardwareForbidden,
        },
        Err(error) => Outcome {
            stdout: String::new(),
            stderr: format!("error: HID devices could not be enumerated: {error}.\n"),
            exit: Exit::InternalFailure,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logicontrol_hid::testing::{FakeEnumerator, devices};

    fn fake(list: Vec<HidDeviceInfo>) -> impl FnOnce() -> Box<dyn HidEnumerator> {
        move || Box::new(FakeEnumerator::with_devices(list))
    }

    #[test]
    fn forbidden_never_calls_the_enumerator() {
        let outcome = run(false, true, || panic!("must not enumerate"));
        assert_eq!(outcome.exit, Exit::HardwareForbidden);
        assert!(outcome.stderr.contains(FORBID_HID_ENV));
        assert!(outcome.stdout.is_empty());
    }

    #[test]
    fn a_forbidden_error_from_the_backend_maps_to_the_same_code() {
        let enumerator = FakeEnumerator::new();
        enumerator.fail_next(HidError::Forbidden);
        let outcome = run(false, false, move || Box::new(enumerator));
        assert_eq!(outcome.exit, Exit::HardwareForbidden);
        let enumerator = FakeEnumerator::new();
        enumerator.fail_next(HidError::AccessDenied);
        let outcome = run(false, false, move || Box::new(enumerator));
        assert_eq!(outcome.exit, Exit::InternalFailure);
        assert!(outcome.stderr.contains("access to the device was denied"));
    }

    #[test]
    fn only_logitech_joysticks_are_listed_and_identified() {
        let list = vec![
            devices::native(WheelModel::DrivingForceGT, "a"),
            devices::compatibility(WheelModel::G27, "b"),
            devices::unknown_compatibility("c"),
            devices::HidDeviceBuilder::new(0x045E, 0x0001, 1, "mouse").build(),
            devices::HidDeviceBuilder::new(0x046D, 0xC299, 0x1201, "kbd")
                .usage(0x01, 0x06)
                .build(),
        ];
        let listed = supported_looking(&list);
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0].model, Some(WheelModel::DrivingForceGT));
        assert_eq!(listed[0].native_mode, Some(true));
        assert_eq!(
            listed[0].presentation.as_deref(),
            Some("Driving Force GT mode")
        );
        assert_eq!(listed[1].model, Some(WheelModel::G27));
        assert_eq!(listed[1].native_mode, Some(false));
        assert_eq!(
            listed[1].presentation.as_deref(),
            Some("Driving Force compatibility mode")
        );
        assert_eq!(
            listed[2].model, None,
            "unknown C294 revisions stay unidentified"
        );
    }

    #[test]
    fn text_and_json_output() {
        let outcome = run(
            false,
            false,
            fake(vec![devices::native(WheelModel::DrivingForceGT, "a")]),
        );
        assert_eq!(outcome.exit, Exit::Ok);
        let lines: Vec<&str> = outcome.stdout.lines().collect();
        assert!(lines[0].starts_with("PID   REV   MODEL"));
        assert!(
            lines[1].starts_with("C29A  1326  Driving Force GT  Driving Force GT mode  9/8/132")
        );
        assert!(lines[2].starts_with("C29A 1326: "));

        let outcome = run(true, false, fake(vec![devices::unknown_compatibility("u")]));
        let value: serde_json::Value = serde_json::from_str(&outcome.stdout).unwrap();
        assert_eq!(value[0]["productId"], 0xC294);
        assert_eq!(value[0]["model"], serde_json::Value::Null);
        assert_eq!(value[0]["outputReportLen"], 8);

        let outcome = run(false, false, fake(Vec::new()));
        assert_eq!(outcome.stdout, "No Logitech HID joysticks were found.\n");
        let outcome = run(true, false, fake(Vec::new()));
        assert_eq!(outcome.stdout.trim(), "[]");
    }
}
