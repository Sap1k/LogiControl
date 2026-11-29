// SPDX-License-Identifier: GPL-3.0-or-later

//! The read-only view of the device lifecycle that the service maps to
//! `control::WheelControlInfo` (legacy `BrokerWheelCandidate`, `State`,
//! `LastTransitionReason`, `IsDeviceReady`, `IsAutomaticSelection`).

use crate::correlation::eq_ignore_case;
use logicontrol_common::{ConfigurationId, DeviceId};
use logicontrol_hid::DriverInfo;
use logicontrol_protocol::catalog::WheelDefinition;
use logicontrol_protocol::{DeviceLifecycleState, WheelModel};

/// One physical wheel the broker currently sees (at most
/// [`MAXIMUM_CANDIDATES`](logicontrol_protocol::catalog::MAXIMUM_CANDIDATES)).
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct WheelCandidate {
    /// Process-lifetime ID of the physical wheel (never zero).
    pub device_id: DeviceId,
    /// Persistent configuration resolved by the store.
    pub configuration_id: ConfigurationId,
    /// The wheel's catalog definition.
    pub definition: &'static WheelDefinition,
    /// The physical model.
    pub model: WheelModel,
    /// Catalog display name.
    pub display_name: &'static str,
    /// USB vendor ID of the representative presentation.
    pub vendor_id: u16,
    /// USB `bcdDevice`.
    pub version_number: u16,
    /// The PID the wheel currently presents (a mode, not a model).
    pub presented_product_id: u16,
    /// Interface path of the representative presentation.
    pub device_path: String,
    /// The device lifecycle state when selected, `Observed` otherwise.
    pub lifecycle_state: DeviceLifecycleState,
    /// The last transition reason when selected, `"observed"` otherwise.
    pub lifecycle_reason: String,
    /// This wheel is the selected one.
    pub is_selected: bool,
    /// Selected and ready for effect output.
    pub is_ready: bool,
    /// The wheel's evidence matched several records or saved configurations;
    /// it stays read-only.
    pub has_identity_conflict: bool,
    /// Smallest supported range in degrees.
    pub minimum_range_degrees: i32,
    /// Largest supported range in degrees.
    pub maximum_range_degrees: i32,
    /// Non-empty when only these ranges are supported (Driving Force Pro: 200 and 900).
    pub discrete_ranges: &'static [i32],
    /// Driver binding of the representative presentation.
    pub driver: DriverInfo,
    /// `HIDP_CAPS.InputReportByteLength`.
    pub input_report_len: u16,
    /// `HIDP_CAPS.OutputReportByteLength`.
    pub output_report_len: u16,
    /// `HIDP_CAPS.FeatureReportByteLength`.
    pub feature_report_len: u16,
}

/// Everything the service reads from the device lifecycle. Immutable; a new
/// value is published whenever anything in it changes.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct DeviceSnapshot {
    /// Increases by one with every published change. Starts at 1.
    pub revision: u64,
    /// The device lifecycle state.
    pub lifecycle_state: DeviceLifecycleState,
    /// Legacy reason string of the last transition (for example
    /// `"managed-broker-output-ready"`, `"selection-required"`).
    pub lifecycle_reason: String,
    /// No wheel is pinned: the only present wheel is used automatically.
    pub automatic_selection: bool,
    /// The selected wheel, [`DeviceId::AUTOMATIC`] when none. May name a wheel
    /// that is absent (a pinned wheel that was unplugged).
    pub selected_device: DeviceId,
    /// The selected wheel is attached and ready for effect output.
    pub ready: bool,
    /// Interface path of the attached native presentation, also while not ready.
    pub attached_device_path: Option<String>,
    /// Present physical wheels, ordered by device ID.
    pub candidates: Vec<WheelCandidate>,
}

impl DeviceSnapshot {
    /// The snapshot before the first scan.
    pub fn initial() -> Self {
        Self {
            revision: 1,
            lifecycle_state: DeviceLifecycleState::Absent,
            lifecycle_reason: "initial".to_owned(),
            automatic_selection: true,
            selected_device: DeviceId::AUTOMATIC,
            ready: false,
            attached_device_path: None,
            candidates: Vec::new(),
        }
    }

    /// The selected candidate, when it is present.
    pub fn selected(&self) -> Option<&WheelCandidate> {
        self.candidates
            .iter()
            .find(|candidate| candidate.is_selected)
    }

    /// The candidate with `device_id`.
    pub fn candidate(&self, device_id: DeviceId) -> Option<&WheelCandidate> {
        self.candidates
            .iter()
            .find(|candidate| candidate.device_id == device_id)
    }

    /// Whether a DirectInput provider may bind to `device_path` (legacy
    /// `CanBindPath`): the device is ready, a wheel is selected and the path
    /// equals the attached native interface path, ignoring case.
    pub fn can_bind(&self, device_path: &str) -> bool {
        if device_path.trim().is_empty() || !self.ready || self.selected_device.is_automatic() {
            return false;
        }
        self.attached_device_path
            .as_deref()
            .is_some_and(|path| eq_ignore_case(path, device_path))
    }

    /// Equality ignoring [`revision`](Self::revision).
    pub(crate) fn same_content(&self, other: &Self) -> bool {
        self.lifecycle_state == other.lifecycle_state
            && self.lifecycle_reason == other.lifecycle_reason
            && self.automatic_selection == other.automatic_selection
            && self.selected_device == other.selected_device
            && self.ready == other.ready
            && self.attached_device_path == other.attached_device_path
            && self.candidates == other.candidates
    }
}

impl Default for DeviceSnapshot {
    fn default() -> Self {
        Self::initial()
    }
}
