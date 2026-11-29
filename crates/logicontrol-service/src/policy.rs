// SPDX-License-Identifier: GPL-3.0-or-later

//! The coordinator's [`SettingsPolicy`] over the profile store.
//!
//! Runs on the 500 Hz runtime thread, so it only reads memory: the device
//! snapshot (a lock-free `ArcSwap` load) and the profile store's read path
//! (an `RwLock` held only to clone an `Arc`; the store never holds it across
//! disk I/O). Provider executable paths are normalised on the connection
//! thread before the session opens. No logging, no version lookups, no file
//! I/O happen here; `mark_used`, recent applications and diagnostics happen
//! on the event thread in response to `CoordinatorEvent`s.

use crate::service::DeviceView;
use logicontrol_engine::SettingsPolicy;
use logicontrol_protocol::RuntimeSettings;
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_store::ProfileStore;
use std::sync::Arc;

pub(crate) struct StorePolicy {
    store: Arc<ProfileStore>,
    devices: Arc<DeviceView>,
}

impl StorePolicy {
    pub fn new(store: Arc<ProfileStore>, devices: Arc<DeviceView>) -> Self {
        Self { store, devices }
    }
}

impl SettingsPolicy for StorePolicy {
    /// The owner's profile on the selected wheel, else that wheel's default.
    /// `None` (keep the current settings) when no wheel is selected.
    fn settings_for_owner(&mut self, executable_path: Option<&str>) -> Option<RuntimeSettings> {
        let snapshot = self.devices.snapshot();
        let wheel = snapshot.selected()?;
        if let Some(path) = executable_path
            && let Some((_, settings)) = self
                .store
                .resolve_for_executable(wheel.configuration_id, path)
        {
            return Some(settings);
        }
        self.store.default_runtime_settings(wheel.configuration_id)
    }

    /// The selected wheel's default.
    fn settings_when_unowned(&mut self) -> Option<RuntimeSettings> {
        let snapshot = self.devices.snapshot();
        let wheel = snapshot.selected()?;
        self.store.default_runtime_settings(wheel.configuration_id)
    }

    /// Refuses a range the selected wheel cannot be set to (Driving Force Pro:
    /// 200 and 900 only). Protocol-wide bounds were checked by the coordinator.
    fn admit(&mut self, settings: &RuntimeSettings) -> Result<(), ResultCode> {
        let snapshot = self.devices.snapshot();
        match snapshot.selected() {
            Some(wheel)
                if !wheel
                    .definition
                    .steering_range
                    .supports(settings.range_degrees) =>
            {
                Err(ResultCode::InvalidArgument)
            }
            _ => Ok(()),
        }
    }
}
