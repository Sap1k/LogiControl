// SPDX-License-Identifier: GPL-3.0-or-later

//! `GetOverview`: assembled from memory only, with a revision that changes
//! exactly when any other field changes.
//!
//! Sources, none of which costs a runtime command or a disk access: the
//! device snapshot (lock-free), the profile store's in-memory document, the
//! cached runtime status (see `service`), the runtime telemetry counters,
//! the product-name cache filled by the event thread, and the store warning.
//!
//! The revision is computed by comparison: each request builds the overview
//! with revision 0 and compares it with the last one built; when anything
//! differs the revision is incremented. Equality is therefore exact by
//! construction, and a client passing `ifChangedSince` gets an empty reply
//! while nothing changed. (The telemetry summary is part of the overview, so
//! while effects play the tick counter changes and so does the revision.)

use crate::service::{RuntimeView, Service};
use logicontrol_common::lock;
use logicontrol_devices::{DeviceSnapshot, WheelCandidate};
use logicontrol_protocol::catalog::definition;
use logicontrol_protocol::control::{
    Overview, TelemetrySummary, WheelControlInfo, WheelTuningSettings,
};
use logicontrol_protocol::{DeviceLifecycleState, LifecycleReason, WheelIdentityStatus};
use logicontrol_store::file_name;

#[derive(Default)]
pub(crate) struct OverviewTracker {
    revision: u64,
    last: Option<Overview>,
}

impl OverviewTracker {
    /// Stamps `overview` (built with revision 0) with the current revision,
    /// incrementing it when the content differs from the last one seen.
    fn stamp(&mut self, mut overview: Overview) -> Overview {
        overview.revision = 0;
        if self.last.as_ref() != Some(&overview) {
            self.revision += 1;
            self.last = Some(overview.clone());
        }
        overview.revision = self.revision;
        overview
    }
}

fn connected_wheel(candidate: &WheelCandidate) -> WheelControlInfo {
    WheelControlInfo {
        configuration_id: candidate.configuration_id,
        device_id: Some(candidate.device_id),
        model: candidate.definition.model,
        display_name: candidate.definition.display_name.to_owned(),
        vendor_id: candidate.vendor_id,
        presented_product_id: candidate.presented_product_id,
        version_number: candidate.version_number,
        device_path: candidate.device_path.clone(),
        lifecycle_state: candidate.lifecycle_state,
        lifecycle_reason: candidate.lifecycle_reason,
        is_selected: candidate.is_selected,
        is_ready: candidate.is_ready,
        minimum_range_degrees: candidate.definition.minimum_range_degrees(),
        maximum_range_degrees: candidate.definition.maximum_range_degrees(),
        discrete_ranges: candidate
            .definition
            .steering_range
            .discrete_degrees
            .to_vec(),
        driver_service: candidate.driver.service.clone(),
        driver_provider: candidate.driver.provider.clone(),
        driver_inf_path: candidate.driver.inf_path.clone(),
        input_report_len: candidate.input_report_len,
        output_report_len: candidate.output_report_len,
        feature_report_len: candidate.feature_report_len,
        identity_status: if candidate.has_identity_conflict {
            WheelIdentityStatus::Conflicting
        } else {
            WheelIdentityStatus::Confirmed
        },
    }
}

/// The overview content (revision 0).
fn build(service: &Service, snapshot: &DeviceSnapshot, view: &RuntimeView) -> Overview {
    let mut wheels: Vec<WheelControlInfo> =
        snapshot.candidates.iter().map(connected_wheel).collect();
    for saved in service.store.wheel_configurations() {
        if wheels
            .iter()
            .any(|wheel| wheel.configuration_id == saved.configuration_id)
        {
            continue;
        }
        let wheel_definition = definition(saved.model);
        wheels.push(WheelControlInfo {
            configuration_id: saved.configuration_id,
            device_id: None,
            model: saved.model,
            display_name: saved.display_name.clone(),
            vendor_id: logicontrol_protocol::catalog::LOGITECH_VENDOR_ID,
            presented_product_id: 0,
            version_number: saved.version_number,
            device_path: String::new(),
            lifecycle_state: DeviceLifecycleState::Absent,
            lifecycle_reason: LifecycleReason::Saved,
            is_selected: false,
            is_ready: false,
            minimum_range_degrees: wheel_definition.minimum_range_degrees(),
            maximum_range_degrees: wheel_definition.maximum_range_degrees(),
            discrete_ranges: wheel_definition.steering_range.discrete_degrees.to_vec(),
            driver_service: None,
            driver_provider: None,
            driver_inf_path: None,
            input_report_len: 0,
            output_report_len: 0,
            feature_report_len: 0,
            identity_status: if saved.has_identity_conflict {
                WheelIdentityStatus::Conflicting
            } else {
                WheelIdentityStatus::Confirmed
            },
        });
    }

    let selected = snapshot.selected();
    let active_configuration_id = selected.map(|wheel| wheel.configuration_id);
    let executable = view.owner_executable.clone();
    let profile = match (active_configuration_id, executable.as_deref()) {
        (Some(configuration), Some(path)) => {
            service.store.resolve_for_executable(configuration, path)
        }
        _ => None,
    };
    let application_name = executable.as_deref().map(|path| {
        lock(&service.application_names)
            .get(path)
            .filter(|name| !name.is_empty())
            .cloned()
            .unwrap_or_else(|| file_name(path).to_owned())
    });
    let remembered_soft_stop = profile
        .as_ref()
        .map(|(info, _)| info.settings.soft_stop_percent)
        .or_else(|| {
            active_configuration_id
                .and_then(|configuration| service.store.default_settings(configuration))
                .map(|settings| settings.soft_stop_percent)
        })
        .unwrap_or(WheelTuningSettings::DEFAULT_SOFT_STOP_PERCENT);
    let telemetry = service.runtime.handle().telemetry();
    let write_failures = telemetry.output.map_or(0, |output| output.write_failures);

    Overview {
        revision: 0,
        device_ready: snapshot.ready,
        emergency_stop_latched: view.status.emergency_stop_latched
            || service
                .host_latched
                .load(std::sync::atomic::Ordering::SeqCst),
        has_active_effects: view.status.has_active_effects,
        provider_session_count: view.status.session_count,
        downloaded_effect_count: view.status.downloaded_effect_count,
        pinned_device_id: snapshot.pinned_device,
        active_configuration_id,
        lifecycle_state: snapshot.lifecycle_state,
        lifecycle_reason: snapshot.lifecycle_reason,
        active_executable_path: executable,
        active_application_name: application_name,
        active_profile_name: profile.map(|(info, _)| info.name),
        active_settings: WheelTuningSettings::from_runtime_settings(
            &view.settings,
            remembered_soft_stop,
        ),
        wheels,
        telemetry: TelemetrySummary {
            ticks: telemetry.ticks,
            missed_deadlines: telemetry.missed_deadlines,
            write_failures,
        },
        store_warning: service.store.store_warning(),
    }
}

/// The current overview with its revision.
pub(crate) fn current(service: &Service) -> Overview {
    let snapshot = service.devices.snapshot();
    let view = service.runtime.view();
    let overview = build(service, &snapshot, &view);
    lock(&service.overview).stamp(overview)
}
