// SPDX-License-Identifier: GPL-3.0-or-later

//! Output report framing.
//!
//! A Logitech command is seven bytes. On the wire it is preceded by the report
//! ID byte (zero for the unnumbered reports every supported wheel uses) and
//! padded with zeros to exactly `HIDP_CAPS.OutputReportByteLength`.

use crate::api::{HidDeviceInfo, HidError};
use logicontrol_protocol::model::{HidReportLayout, LogitechCommand};

/// The shortest output report that can carry a report ID byte plus a command.
pub const MIN_COMMAND_REPORT_LEN: usize = LogitechCommand::LENGTH + 1;

/// Frames `command` behind `report_id`, zero-padded to `output_report_len` bytes.
///
/// Fails with [`HidError::InvalidReportLength`] (`expected` = the minimum)
/// when `output_report_len < MIN_COMMAND_REPORT_LEN`.
pub fn format_command(
    command: &LogitechCommand,
    report_id: u8,
    output_report_len: usize,
) -> Result<Vec<u8>, HidError> {
    if output_report_len < MIN_COMMAND_REPORT_LEN {
        return Err(HidError::InvalidReportLength {
            expected: MIN_COMMAND_REPORT_LEN,
            actual: output_report_len,
        });
    }

    let mut report = vec![0u8; output_report_len];
    report[0] = report_id;
    report[1..MIN_COMMAND_REPORT_LEN].copy_from_slice(command.bytes());
    Ok(report)
}

/// [`format_command`] with report ID zero.
pub fn format_unnumbered_command(
    command: &LogitechCommand,
    output_report_len: usize,
) -> Result<Vec<u8>, HidError> {
    format_command(command, 0, output_report_len)
}

/// Frames `command` for a wheel's [`HidReportLayout`].
///
/// The layout must be valid and carry a seven-byte command payload.
pub fn format_for_layout(
    command: &LogitechCommand,
    layout: &HidReportLayout,
) -> Result<Vec<u8>, HidError> {
    if !layout.is_valid() || layout.command_payload_len != LogitechCommand::LENGTH {
        return Err(HidError::InvalidData(format!(
            "unsupported report layout {layout:?}"
        )));
    }
    format_command(command, layout.report_id, layout.output_report_len)
}

/// Frames `command` for `layout` and checks that the result has exactly the
/// device's `output_report_len`.
pub fn format_for_device(
    command: &LogitechCommand,
    layout: &HidReportLayout,
    device: &HidDeviceInfo,
) -> Result<Vec<u8>, HidError> {
    let report = format_for_layout(command, layout)?;
    check_report_length(&report, device.output_report_len)?;
    Ok(report)
}

/// Checks `report.len() == output_report_len`, the rule every transport enforces.
pub fn check_report_length(report: &[u8], output_report_len: u16) -> Result<(), HidError> {
    let expected = usize::from(output_report_len);
    if report.len() == expected {
        Ok(())
    } else {
        Err(HidError::InvalidReportLength {
            expected,
            actual: report.len(),
        })
    }
}

/// The check every transport (real or fake) applies before sending: the
/// device must have an output report and `report` must have exactly its length.
pub fn validate_output_report(report: &[u8], device: &HidDeviceInfo) -> Result<(), HidError> {
    if device.output_report_len == 0 {
        return Err(HidError::InvalidData(
            "the HID collection has no output report".to_owned(),
        ));
    }
    check_report_length(report, device.output_report_len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::DriverInfo;

    fn command(bytes: [u8; 7]) -> LogitechCommand {
        LogitechCommand(bytes)
    }

    fn snapshot() -> HidDeviceInfo {
        HidDeviceInfo {
            path: "test-path".to_owned(),
            instance_id: "USB\\VID_046D&PID_C294\\TEST".to_owned(),
            vendor_id: 0x046D,
            product_id: 0xC294,
            version: 0x1301,
            usage_page: 0x01,
            usage: 0x04,
            input_report_len: 16,
            output_report_len: 8,
            feature_report_len: 7,
            container_id: None,
            location_paths: Vec::new(),
            parent_instance_id: None,
            bus_reported_description: None,
            driver: DriverInfo::default(),
        }
    }

    // A device snapshot keeps its output report length, revision and joystick usage.
    #[test]
    fn snapshot_preserves_report_metadata() {
        let snapshot = snapshot();
        assert_eq!(snapshot.output_report_len, 8);
        assert_eq!(snapshot.version, 0x1301);
        assert!(snapshot.is_joystick());
    }

    // An unnumbered report is the zero report ID, the command and zero padding;
    // a report too short for the command is refused.
    #[test]
    fn unnumbered_report_is_framed_and_short_report_is_rejected() {
        let command = command([0xF8, 0x0A, 0, 0, 0, 0, 0]);
        let report = format_unnumbered_command(&command, 10).unwrap();
        assert_eq!(report, vec![0, 0xF8, 0x0A, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            format_unnumbered_command(&command, 7),
            Err(HidError::InvalidReportLength {
                expected: 8,
                actual: 7
            })
        );
    }

    // A non-zero report ID only replaces the first byte; the command layout is unchanged.
    #[test]
    fn explicit_report_id_is_represented_without_changing_command_layout() {
        let command = command([0xF8, 0x01, 0, 0, 0, 0, 0]);
        let report = format_command(&command, 3, 9).unwrap();
        assert_eq!(report, vec![3, 0xF8, 0x01, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn classic_layout_frames_eight_bytes() {
        // Golden vectors from BrokerDeviceManagerTests (DFGT native init and switch).
        let cases: [([u8; 7], [u8; 8]); 4] = [
            ([0xF3, 0, 0, 0, 0, 0, 0], [0, 0xF3, 0, 0, 0, 0, 0, 0]),
            (
                [0xF8, 0x81, 0x84, 0x03, 0, 0, 0],
                [0, 0xF8, 0x81, 0x84, 0x03, 0, 0, 0],
            ),
            ([0xF8, 0x0A, 0, 0, 0, 0, 0], [0, 0xF8, 0x0A, 0, 0, 0, 0, 0]),
            (
                [0xF8, 0x09, 0x03, 0x01, 0, 0, 0],
                [0, 0xF8, 0x09, 0x03, 0x01, 0, 0, 0],
            ),
        ];
        for (input, expected) in cases {
            let report =
                format_for_layout(&command(input), &HidReportLayout::CLASSIC_UNNUMBERED).unwrap();
            assert_eq!(report, expected.to_vec());
        }
    }

    #[test]
    fn exact_minimum_length_is_accepted() {
        let report = format_unnumbered_command(&command([1, 2, 3, 4, 5, 6, 7]), 8).unwrap();
        assert_eq!(report, vec![0, 1, 2, 3, 4, 5, 6, 7]);
    }

    #[test]
    fn invalid_layouts_are_rejected() {
        let c = command([0xF8, 0x0A, 0, 0, 0, 0, 0]);
        let short_payload = HidReportLayout {
            output_report_len: 8,
            report_id: 0,
            command_payload_len: 6,
        };
        assert!(matches!(
            format_for_layout(&c, &short_payload),
            Err(HidError::InvalidData(_))
        ));
        let too_short = HidReportLayout {
            output_report_len: 7,
            report_id: 0,
            command_payload_len: 7,
        };
        assert!(matches!(
            format_for_layout(&c, &too_short),
            Err(HidError::InvalidData(_))
        ));
    }

    #[test]
    fn device_length_must_match_layout_length() {
        let c = command([0xF8, 0x0A, 0, 0, 0, 0, 0]);
        let device = snapshot();
        assert_eq!(
            format_for_device(&c, &HidReportLayout::CLASSIC_UNNUMBERED, &device)
                .unwrap()
                .len(),
            8
        );
        let mut long = device.clone();
        long.output_report_len = 9;
        assert_eq!(
            format_for_device(&c, &HidReportLayout::CLASSIC_UNNUMBERED, &long),
            Err(HidError::InvalidReportLength {
                expected: 9,
                actual: 8
            })
        );
    }

    #[test]
    fn report_length_check() {
        assert_eq!(check_report_length(&[0; 8], 8), Ok(()));
        assert_eq!(
            check_report_length(&[0; 7], 8),
            Err(HidError::InvalidReportLength {
                expected: 8,
                actual: 7
            })
        );
        assert_eq!(check_report_length(&[], 0), Ok(()));
    }

    #[test]
    fn output_validation_rejects_devices_without_output_report() {
        let mut device = snapshot();
        assert_eq!(validate_output_report(&[0; 8], &device), Ok(()));
        assert!(validate_output_report(&[0; 9], &device).is_err());
        device.output_report_len = 0;
        assert!(matches!(
            validate_output_report(&[], &device),
            Err(HidError::InvalidData(_))
        ));
    }
}
