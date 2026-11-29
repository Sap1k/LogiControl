// SPDX-License-Identifier: GPL-3.0-or-later

//! Realistic [`HidDeviceInfo`] values for every supported wheel.
//!
//! The VID/PIDs come from the legacy `ClassicWheelCatalog.cs`; the revisions
//! from the legacy broker tests; the report lengths, location path and driver
//! binding from the recorded DFGT run in `docs/hardware-matrix.md`. They are
//! hard-coded here (instead of read from the protocol crate's catalog) so that
//! this module does not depend on the catalog's API.
//!
//! Only the DFGT values were observed on hardware. The G27, G25 and Driving
//! Force Pro devices reuse the DFGT report lengths and driver binding: an
//! assumption, fine for tests, not a hardware fact.
//!
//! ```
//! use logicontrol_hid::testing::devices::{self, Presentation};
//! use logicontrol_protocol::WheelModel;
//!
//! let compat = devices::wheel(WheelModel::G27, Presentation::Compatibility, "a").build();
//! assert_eq!((compat.product_id, compat.version), (0xC294, 0x1234));
//! let native = devices::native(WheelModel::G27, "a");
//! assert_eq!(native.product_id, 0xC29B);
//! assert_eq!(native.location_paths, compat.location_paths);
//! ```

use crate::api::{DriverInfo, HidDeviceInfo};
use logicontrol_protocol::model::WheelModel;
use uuid::Uuid;

/// Logitech's USB vendor ID.
pub const LOGITECH_VENDOR_ID: u16 = 0x046D;
/// The shared Driving Force compatibility presentation of every classic wheel.
pub const PID_COMPATIBILITY: u16 = 0xC294;
/// Driving Force Pro presentation (native for the DFP).
pub const PID_DRIVING_FORCE_PRO: u16 = 0xC298;
/// G25 presentation (native for the G25).
pub const PID_G25: u16 = 0xC299;
/// Driving Force GT native presentation.
pub const PID_DRIVING_FORCE_GT: u16 = 0xC29A;
/// G27 native presentation.
pub const PID_G27: u16 = 0xC29B;

/// DFGT revision observed on hardware (matcher `0xFF00` / `0x1300`).
pub const REVISION_DRIVING_FORCE_GT: u16 = 0x1326;
/// G27 revision used by the legacy tests (matcher `0xFFF0` / `0x1230`).
pub const REVISION_G27: u16 = 0x1234;
/// G25 revision used by the legacy tests (matcher `0xFF00` / `0x1200`).
pub const REVISION_G25: u16 = 0x1201;
/// Driving Force Pro revision used by the legacy tests (matcher `0xF000` / `0x1000`).
pub const REVISION_DRIVING_FORCE_PRO: u16 = 0x1001;
/// A C294 revision no catalog entry matches; such devices must stay read-only.
pub const REVISION_UNKNOWN: u16 = 0x2000;

/// Report lengths (input, output, feature) of the DFGT compatibility presentation.
pub const COMPATIBILITY_REPORT_LENGTHS: (u16, u16, u16) = (8, 8, 9);
/// Report lengths (input, output, feature) of the DFGT native presentation.
pub const NATIVE_REPORT_LENGTHS: (u16, u16, u16) = (9, 8, 132);

/// The USB location path recorded in the DFGT run (stable across re-enumeration).
pub const DEFAULT_LOCATION_PATH: &str = "PCIROOT(0)#PCI(0803)#PCI(0000)#USBROOT(0)#USB(2)";

/// The HID device interface class GUID, as it appears in interface paths.
const HID_INTERFACE_CLASS: &str = "{4d1e55b2-f16f-11cf-88cb-001111000030}";

/// The PID of a model's preferred (native) presentation.
pub const fn native_product_id(model: WheelModel) -> u16 {
    match model {
        WheelModel::DrivingForcePro => PID_DRIVING_FORCE_PRO,
        WheelModel::G25 => PID_G25,
        WheelModel::DrivingForceGT => PID_DRIVING_FORCE_GT,
        WheelModel::G27 => PID_G27,
    }
}

/// A revision (`bcdDevice`) that identifies `model`.
pub const fn revision(model: WheelModel) -> u16 {
    match model {
        WheelModel::DrivingForcePro => REVISION_DRIVING_FORCE_PRO,
        WheelModel::G25 => REVISION_G25,
        WheelModel::DrivingForceGT => REVISION_DRIVING_FORCE_GT,
        WheelModel::G27 => REVISION_G27,
    }
}

/// The catalog display name of `model`, used as the bus-reported description.
pub const fn display_name(model: WheelModel) -> &'static str {
    match model {
        WheelModel::DrivingForcePro => "Driving Force Pro",
        WheelModel::G25 => "G25 Racing Wheel",
        WheelModel::DrivingForceGT => "Driving Force GT",
        WheelModel::G27 => "G27 Racing Wheel",
    }
}

/// Which USB presentation a fake wheel shows.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum Presentation {
    /// `C294`, the Driving Force compatibility mode every wheel powers up in.
    Compatibility,
    /// The model's preferred native PID.
    Native,
    /// Any other PID (for example a G27 presenting as a G25).
    ProductId(u16),
}

/// A deterministic container ID derived from `seed` (FNV-1a, 128-bit).
pub fn stable_container_id(seed: &str) -> Uuid {
    const OFFSET: u128 = 0x6C62_272E_07BB_0142_62B8_2175_6295_C58D;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013B;
    let hash = seed.bytes().fold(OFFSET, |hash, byte| {
        (hash ^ u128::from(byte)).wrapping_mul(PRIME)
    });
    Uuid::from_u128(hash)
}

/// Builds [`HidDeviceInfo`] values. Start from [`wheel`] or [`HidDeviceBuilder::new`].
#[derive(Clone, Debug)]
pub struct HidDeviceBuilder {
    info: HidDeviceInfo,
}

impl HidDeviceBuilder {
    /// A Logitech joystick collection with the given VID/PID/revision and
    /// `suffix`-derived path, instance ID, parent and container. Report
    /// lengths follow [`COMPATIBILITY_REPORT_LENGTHS`] for `C294` and
    /// [`NATIVE_REPORT_LENGTHS`] otherwise.
    pub fn new(vendor_id: u16, product_id: u16, version: u16, suffix: &str) -> Self {
        let (input, output, feature) = if product_id == PID_COMPATIBILITY {
            COMPATIBILITY_REPORT_LENGTHS
        } else {
            NATIVE_REPORT_LENGTHS
        };
        Self {
            info: HidDeviceInfo {
                path: format!(
                    r"\\?\hid#vid_{vendor_id:04x}&pid_{product_id:04x}#{suffix}#{HID_INTERFACE_CLASS}"
                ),
                instance_id: format!(r"HID\VID_{vendor_id:04X}&PID_{product_id:04X}\{suffix}"),
                vendor_id,
                product_id,
                version,
                usage_page: 0x01,
                usage: 0x04,
                input_report_len: input,
                output_report_len: output,
                feature_report_len: feature,
                container_id: Some(stable_container_id(&format!(
                    "{vendor_id:04x}:{product_id:04x}:{suffix}"
                ))),
                location_paths: vec![DEFAULT_LOCATION_PATH.to_owned()],
                parent_instance_id: Some(format!(
                    r"USB\VID_{vendor_id:04X}&PID_{product_id:04X}\{suffix}"
                )),
                bus_reported_description: None,
                driver: DriverInfo {
                    service: Some("HidUsb".to_owned()),
                    provider: Some("Microsoft".to_owned()),
                    inf_path: Some("input.inf".to_owned()),
                },
            },
        }
    }

    /// Sets the interface path.
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.info.path = path.into();
        self
    }

    /// Sets the device instance ID.
    pub fn instance_id(mut self, instance_id: impl Into<String>) -> Self {
        self.info.instance_id = instance_id.into();
        self
    }

    /// Sets the presented PID (report lengths are not changed).
    pub fn product_id(mut self, product_id: u16) -> Self {
        self.info.product_id = product_id;
        self
    }

    /// Sets `HIDD_ATTRIBUTES.VersionNumber` (`bcdDevice`).
    pub fn version(mut self, version: u16) -> Self {
        self.info.version = version;
        self
    }

    /// Sets the top-level usage page and usage.
    pub fn usage(mut self, usage_page: u16, usage: u16) -> Self {
        self.info.usage_page = usage_page;
        self.info.usage = usage;
        self
    }

    /// Sets the input, output and feature report lengths in bytes.
    pub fn report_lengths(mut self, input: u16, output: u16, feature: u16) -> Self {
        self.info.input_report_len = input;
        self.info.output_report_len = output;
        self.info.feature_report_len = feature;
        self
    }

    /// Sets the container ID.
    pub fn container(mut self, container: Option<Uuid>) -> Self {
        self.info.container_id = container;
        self
    }

    /// Sets the location paths.
    pub fn location_paths<I, S>(mut self, paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.info.location_paths = paths.into_iter().map(Into::into).collect();
        self
    }

    /// Sets the parent devnode instance ID.
    pub fn parent_instance_id(mut self, parent: Option<String>) -> Self {
        self.info.parent_instance_id = parent;
        self
    }

    /// Sets the bus-reported device description.
    pub fn bus_reported_description(mut self, description: Option<String>) -> Self {
        self.info.bus_reported_description = description;
        self
    }

    /// Sets the driver details.
    pub fn driver(mut self, driver: DriverInfo) -> Self {
        self.info.driver = driver;
        self
    }

    /// Finishes the device.
    pub fn build(self) -> HidDeviceInfo {
        self.info
    }
}

/// A builder for `model` in `presentation`. The same `suffix` across
/// presentations models the same physical wheel: the location path is shared
/// (the correlation evidence the legacy broker relies on), while path,
/// instance ID and container ID differ per PID, as observed on hardware.
pub fn wheel(model: WheelModel, presentation: Presentation, suffix: &str) -> HidDeviceBuilder {
    let product_id = match presentation {
        Presentation::Compatibility => PID_COMPATIBILITY,
        Presentation::Native => native_product_id(model),
        Presentation::ProductId(pid) => pid,
    };
    HidDeviceBuilder::new(LOGITECH_VENDOR_ID, product_id, revision(model), suffix)
        .bus_reported_description(Some(display_name(model).to_owned()))
}

/// `model` in its compatibility (`C294`) presentation.
pub fn compatibility(model: WheelModel, suffix: &str) -> HidDeviceInfo {
    wheel(model, Presentation::Compatibility, suffix).build()
}

/// `model` in its native presentation.
pub fn native(model: WheelModel, suffix: &str) -> HidDeviceInfo {
    wheel(model, Presentation::Native, suffix).build()
}

/// A `C294` device whose revision matches no supported wheel.
pub fn unknown_compatibility(suffix: &str) -> HidDeviceInfo {
    HidDeviceBuilder::new(
        LOGITECH_VENDOR_ID,
        PID_COMPATIBILITY,
        REVISION_UNKNOWN,
        suffix,
    )
    .build()
}

/// The device shape the legacy broker tests used (`Snapshot(productId, suffix,
/// container)`): path `path-{suffix}`, DFGT revision, reports 8/8/9, location
/// `PCIROOT(0)#USBROOT(0)#USB(2)`.
pub fn legacy_test_device(product_id: u16, suffix: &str, container: Uuid) -> HidDeviceInfo {
    HidDeviceBuilder::new(
        LOGITECH_VENDOR_ID,
        product_id,
        REVISION_DRIVING_FORCE_GT,
        suffix,
    )
    .path(format!("path-{suffix}"))
    .instance_id(format!(r"HID\VID_046D&PID_{product_id:04X}\{suffix}"))
    .report_lengths(8, 8, 9)
    .container(Some(container))
    .location_paths(["PCIROOT(0)#USBROOT(0)#USB(2)"])
    .parent_instance_id(Some(format!(r"USB\VID_046D&PID_{product_id:04X}\{suffix}")))
    .driver(DriverInfo::default())
    .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_model_has_compatibility_and_native_devices() {
        for model in WheelModel::ALL {
            let compat = compatibility(model, "w");
            let native = native(model, "w");
            assert_eq!(compat.vendor_id, LOGITECH_VENDOR_ID);
            assert_eq!(compat.product_id, PID_COMPATIBILITY);
            assert_eq!(native.product_id, native_product_id(model));
            assert_eq!(compat.version, native.version);
            assert_eq!(compat.location_paths, native.location_paths);
            assert_ne!(compat.path, native.path);
            assert_ne!(compat.container_id, native.container_id);
            assert!(compat.is_joystick() && native.is_joystick());
            assert_eq!(compat.output_report_len, 8);
            assert_eq!(native.output_report_len, 8);
            assert_eq!(
                (
                    compat.input_report_len,
                    compat.output_report_len,
                    compat.feature_report_len
                ),
                COMPATIBILITY_REPORT_LENGTHS
            );
            assert_eq!(
                (
                    native.input_report_len,
                    native.output_report_len,
                    native.feature_report_len
                ),
                NATIVE_REPORT_LENGTHS
            );
        }
    }

    #[test]
    fn revisions_satisfy_the_catalog_matchers() {
        // (mask, value) pairs copied from ClassicWheelCatalog.cs.
        let matchers = [
            (WheelModel::DrivingForceGT, 0xFF00, 0x1300),
            (WheelModel::G27, 0xFFF0, 0x1230),
            (WheelModel::G25, 0xFF00, 0x1200),
            (WheelModel::DrivingForcePro, 0xF000, 0x1000),
        ];
        for (model, mask, value) in matchers {
            assert_eq!(revision(model) & mask, value, "{model:?}");
        }
        // The unknown revision matches none of them.
        assert!(
            matchers
                .iter()
                .all(|(_, mask, value)| REVISION_UNKNOWN & mask != *value)
        );
    }

    #[test]
    fn paths_and_ids_are_derived_from_the_suffix() {
        let device = native(WheelModel::DrivingForceGT, "7&abc&0&0000");
        assert_eq!(
            device.path,
            r"\\?\hid#vid_046d&pid_c29a#7&abc&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}"
        );
        assert_eq!(device.instance_id, r"HID\VID_046D&PID_C29A\7&abc&0&0000");
        assert_eq!(
            device.parent_instance_id.as_deref(),
            Some(r"USB\VID_046D&PID_C29A\7&abc&0&0000")
        );
        assert_eq!(
            device.bus_reported_description.as_deref(),
            Some("Driving Force GT")
        );
        assert_eq!(device, native(WheelModel::DrivingForceGT, "7&abc&0&0000"));
    }

    #[test]
    fn container_ids_are_stable_and_distinct() {
        assert_eq!(stable_container_id("a"), stable_container_id("a"));
        assert_ne!(stable_container_id("a"), stable_container_id("b"));
    }

    #[test]
    fn legacy_test_device_matches_the_broker_test_snapshot() {
        let container = Uuid::from_u128(1);
        let device = legacy_test_device(0xC29A, "native", container);
        assert_eq!(device.path, "path-native");
        assert_eq!(device.instance_id, r"HID\VID_046D&PID_C29A\native");
        assert_eq!(device.version, 0x1326);
        assert_eq!(
            (
                device.input_report_len,
                device.output_report_len,
                device.feature_report_len
            ),
            (8, 8, 9)
        );
        assert_eq!(device.container_id, Some(container));
        assert_eq!(device.location_paths, vec!["PCIROOT(0)#USBROOT(0)#USB(2)"]);
    }

    #[test]
    fn unknown_c294_uses_the_unknown_revision() {
        let device = unknown_compatibility("u");
        assert_eq!(device.product_id, PID_COMPATIBILITY);
        assert_eq!(device.version, REVISION_UNKNOWN);
    }
}
