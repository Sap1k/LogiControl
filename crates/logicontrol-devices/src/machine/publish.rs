// SPDX-License-Identifier: GPL-3.0-or-later

//! The snapshot the machine publishes after every event that changed it.

use super::{DeviceAction, DeviceMachine};
use crate::snapshot::{DeviceSnapshot, DeviceStatus, WheelCandidate};
use logicontrol_protocol::{DeviceLifecycleState, LifecycleReason};

impl DeviceMachine {
    fn status(&self) -> DeviceStatus {
        let ready = self.ready();
        let candidates = self
            .candidates
            .iter()
            .map(|c| {
                let selected = Some(c.id) == self.selected;
                WheelCandidate {
                    device_id: c.id,
                    configuration_id: c.configuration,
                    definition: c.identity.definition,
                    vendor_id: c.device.vendor_id,
                    version_number: c.device.version,
                    presented_product_id: c.device.product_id,
                    device_path: c.device.path.clone(),
                    lifecycle_state: if selected {
                        self.state
                    } else {
                        DeviceLifecycleState::Observed
                    },
                    lifecycle_reason: if selected {
                        self.reason
                    } else {
                        LifecycleReason::Observed
                    },
                    is_selected: selected,
                    is_ready: selected && ready,
                    has_identity_conflict: c.ambiguous,
                    driver: c.device.driver.clone(),
                    input_report_len: c.device.input_report_len,
                    output_report_len: c.device.output_report_len,
                    feature_report_len: c.device.feature_report_len,
                }
            })
            .collect();
        DeviceStatus {
            lifecycle_state: self.state,
            lifecycle_reason: self.reason,
            pinned_device: self.pinned,
            selected_device: self.selected,
            ready,
            attached_device_path: self.attachment.as_ref().map(|a| a.path.clone()),
            candidates,
        }
    }

    /// Publishes the next snapshot revision when the status changed, ahead
    /// of the first answer in the actions of this event.
    pub(super) fn publish_if_changed(&mut self) {
        let status = self.status();
        if status == self.snapshot.status {
            return;
        }
        self.snapshot = DeviceSnapshot {
            revision: self.snapshot.revision + 1,
            status,
        };
        // The snapshot must be visible before any requester is answered:
        // a caller woken by its reply reads the snapshot next.
        let first_reply = self
            .out
            .iter()
            .position(|action| {
                matches!(
                    action,
                    DeviceAction::Reply { .. } | DeviceAction::ApplySettings { .. }
                )
            })
            .unwrap_or(self.out.len());
        self.out.insert(first_reply, DeviceAction::Publish);
    }
}
