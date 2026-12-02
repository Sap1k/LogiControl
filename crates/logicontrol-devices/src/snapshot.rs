// SPDX-License-Identifier: GPL-3.0-or-later

//! The read-only view of the device lifecycle that the service maps to the
//! control overview (`control::Overview` and its `WheelControlInfo` entries).

use logicontrol_common::{ConfigurationId, DeviceId};
use logicontrol_hid::DriverInfo;
use logicontrol_protocol::catalog::WheelDefinition;
use logicontrol_protocol::{DeviceLifecycleState, LifecycleReason};
use std::ops::Deref;

/// One physical wheel the broker currently sees (at most
/// [`MAXIMUM_CANDIDATES`](logicontrol_protocol::catalog::MAXIMUM_CANDIDATES)).
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct WheelCandidate {
    /// Process-lifetime ID of the physical wheel.
    pub device_id: DeviceId,
    /// Persistent configuration resolved by the store when the wheel was
    /// first seen.
    pub configuration_id: ConfigurationId,
    /// The wheel's catalog definition: model, display name, supported ranges.
    pub definition: &'static WheelDefinition,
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
    /// The last transition reason when selected, [`LifecycleReason::Observed`] otherwise.
    pub lifecycle_reason: LifecycleReason,
    /// This wheel is the selected one.
    pub is_selected: bool,
    /// Selected and ready for effect output.
    pub is_ready: bool,
    /// The wheel's evidence matched several records or saved configurations;
    /// it stays read-only.
    pub has_identity_conflict: bool,
    /// Driver binding of the representative presentation.
    pub driver: DriverInfo,
    /// `HIDP_CAPS.InputReportByteLength`.
    pub input_report_len: u16,
    /// `HIDP_CAPS.OutputReportByteLength`.
    pub output_report_len: u16,
    /// `HIDP_CAPS.FeatureReportByteLength`.
    pub feature_report_len: u16,
}

/// Everything the service reads from the device lifecycle, apart from the
/// revision that numbers its changes.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct DeviceStatus {
    /// The device lifecycle state.
    pub lifecycle_state: DeviceLifecycleState,
    /// Why the last transition happened.
    pub lifecycle_reason: LifecycleReason,
    /// The wheel the user selected; `None` for automatic selection (the only
    /// present wheel is used).
    pub pinned_device: Option<DeviceId>,
    /// The selected wheel, `None` when none. May name a wheel that is absent
    /// (a pinned wheel that was unplugged).
    pub selected_device: Option<DeviceId>,
    /// The selected wheel is attached and ready for effect output.
    pub ready: bool,
    /// Interface path of the attached native presentation, also while not ready.
    pub attached_device_path: Option<String>,
    /// Present physical wheels, ordered by device ID.
    pub candidates: Vec<WheelCandidate>,
}

impl DeviceStatus {
    /// The status before the first scan.
    pub fn initial() -> Self {
        Self {
            lifecycle_state: DeviceLifecycleState::Absent,
            lifecycle_reason: LifecycleReason::Initial,
            pinned_device: None,
            selected_device: None,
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
    /// equals the attached native interface path, ignoring ASCII case
    /// (interface paths are ASCII).
    pub fn can_bind(&self, device_path: &str) -> bool {
        if device_path.trim().is_empty() || !self.ready || self.selected_device.is_none() {
            return false;
        }
        self.attached_device_path
            .as_deref()
            .is_some_and(|path| path.eq_ignore_ascii_case(device_path))
    }
}

/// A [`DeviceStatus`] with its revision. Immutable; a new value with the next
/// revision is published whenever the status changes. Dereferences to the
/// status.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct DeviceSnapshot {
    /// Increases by one with every published change. Starts at 1.
    pub revision: u64,
    /// The status at this revision.
    pub status: DeviceStatus,
}

impl DeviceSnapshot {
    /// The snapshot before the first scan (revision 1).
    pub fn initial() -> Self {
        Self {
            revision: 1,
            status: DeviceStatus::initial(),
        }
    }
}

impl Default for DeviceSnapshot {
    fn default() -> Self {
        Self::initial()
    }
}

impl Deref for DeviceSnapshot {
    type Target = DeviceStatus;

    fn deref(&self) -> &DeviceStatus {
        &self.status
    }
}
