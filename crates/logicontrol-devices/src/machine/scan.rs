// SPDX-License-Identifier: GPL-3.0-or-later

//! Scanning: which present presentations are which physical wheels (the
//! candidate registry), and which of them is used.

use super::DeviceMachine;
use super::state::{AfterDetach, Candidate, Step, WheelRecord};
use crate::correlation::{
    PhysicalWheelRecord, Presentation, group_presentations, persistent_aliases,
    select_representative,
};
use crate::link::WheelIdentityRequest;
use logicontrol_common::{ConfigurationId, DeviceId, Micros, Severity};
use logicontrol_hid::{HidDeviceInfo, HidError};
use logicontrol_protocol::catalog::{
    COMPATIBILITY_PRODUCT_ID, LOGITECH_VENDOR_ID, MAXIMUM_CANDIDATES,
};
use logicontrol_protocol::{LifecycleReason, try_identify};
use std::collections::HashSet;

impl DeviceMachine {
    pub(super) fn on_scanned(&mut self, now: Micros, result: Result<Vec<HidDeviceInfo>, HidError>) {
        match self.take_step() {
            Some(Step::Scanning) => match result {
                Ok(devices) => self.evaluate_scan(now, devices),
                Err(error) => {
                    // The scan ends; the next notification or timer scans
                    // again. (The legacy manager let the exception escape
                    // and stopped managing devices altogether.)
                    self.diagnostics.record(
                        Severity::Warning,
                        "wheel-lifecycle",
                        format!("HID enumeration failed: {error}"),
                    );
                    self.end_transition();
                }
            },
            Some(Step::AwaitingNative {
                target, started, ..
            }) => self.on_native_poll(now, target, started, result),
            _ => self.end_transition(),
        }
    }

    /// Logs each present compatibility presentation whose revision the
    /// catalog does not know, once while it stays present. Such a
    /// presentation never becomes a candidate, so it is never opened.
    fn log_read_only(&mut self, devices: &[HidDeviceInfo]) {
        let present: HashSet<(String, u16)> = devices
            .iter()
            .map(|d| (d.path.to_ascii_uppercase(), d.version))
            .collect();
        self.logged_read_only.retain(|key| present.contains(key));
        for device in devices {
            if device.product_id != COMPATIBILITY_PRODUCT_ID
                || try_identify(device.vendor_id, device.product_id, device.version).is_some()
            {
                continue;
            }
            if self
                .logged_read_only
                .insert((device.path.to_ascii_uppercase(), device.version))
            {
                self.diagnostics.record(
                    Severity::Warning,
                    "wheel-identity",
                    format!(
                        "Read-only presentation {:04X} revision {:04X}: unknown-c294-revision",
                        device.product_id, device.version
                    ),
                );
            }
        }
    }

    fn evaluate_scan(&mut self, now: Micros, devices: Vec<HidDeviceInfo>) {
        let logitech: Vec<HidDeviceInfo> = devices
            .into_iter()
            .filter(|d| d.vendor_id == LOGITECH_VENDOR_ID && d.is_joystick())
            .collect();
        self.log_read_only(&logitech);
        self.candidates = self.create_candidates(logitech);
        let candidates = &self.candidates;
        self.attempts
            .retain(|id, _| candidates.iter().any(|c| c.id == *id));
        let automatic = self.pinned.is_none();
        let count = self.candidates.len();
        let selected = match self.pinned {
            None if count == 1 => self.candidates.first().cloned(),
            None => None,
            Some(pinned) => self.candidates.iter().find(|c| c.id == pinned).cloned(),
        };
        match selected {
            None => {
                self.selected = self.pinned;
                let reason = if count > 1 && automatic {
                    LifecycleReason::SelectionRequired
                } else if !automatic {
                    LifecycleReason::SelectedDeviceAbsent
                } else {
                    LifecycleReason::DeviceAbsent
                };
                self.detach_then(now, reason, AfterDetach::NoSelection { automatic, count });
            }
            Some(candidate) if candidate.ambiguous => {
                self.detach_then(
                    now,
                    LifecycleReason::AmbiguousPhysicalCorrelation,
                    AfterDetach::Ambiguous,
                );
            }
            Some(candidate) => {
                self.selected = Some(candidate.id);
                let other = self
                    .attachment
                    .as_ref()
                    .is_some_and(|a| a.device != candidate.id);
                if other {
                    self.detach_then(
                        now,
                        LifecycleReason::SelectionChanged,
                        AfterDetach::ContinueWith(candidate),
                    );
                } else {
                    self.proceed(now, candidate);
                }
            }
        }
    }

    /// Groups the identified presentations into physical wheels and matches
    /// each with the registry, registering wheels seen for the first time.
    fn create_candidates(&mut self, devices: Vec<HidDeviceInfo>) -> Vec<Candidate> {
        let mut seen = HashSet::new();
        let mut presentations = Vec::new();
        for device in &devices {
            if !seen.insert(device.path.to_ascii_uppercase()) {
                continue;
            }
            if let Some(identity) =
                try_identify(device.vendor_id, device.product_id, device.version)
            {
                presentations.push(Presentation {
                    device: device.clone(),
                    identity,
                });
            }
        }
        let attached_path = self.attachment.as_ref().map(|a| a.path.clone());
        let mut discovered: Vec<Candidate> = Vec::new();
        for group in group_presentations(presentations) {
            let Some(first) = group.first() else {
                continue;
            };
            let matches: Vec<(DeviceId, ConfigurationId, bool)> = self
                .registry
                .iter()
                .filter(|(_, record)| group.iter().any(|p| record.evidence.matches(p)))
                .map(|(id, record)| {
                    (
                        *id,
                        record.configuration,
                        record.evidence.has_configuration_conflict,
                    )
                })
                .collect();
            let registry_ambiguous = matches.len() > 1;
            let mut ambiguous =
                registry_ambiguous || matches.iter().any(|(_, _, conflict)| *conflict);
            let (id, configuration) = match matches.first() {
                Some(&(id, configuration, _)) => (id, configuration),
                None => {
                    let id = DeviceId::from(self.next_device);
                    self.next_device = self.next_device.saturating_add(1);
                    let definition = first.identity.definition;
                    let resolution = self.resolver.resolve(&WheelIdentityRequest {
                        model: definition.model,
                        revision: first.device.version,
                        display_name: definition.display_name,
                        aliases: persistent_aliases(&group),
                    });
                    self.registry.insert(
                        id,
                        WheelRecord {
                            configuration: resolution.configuration,
                            evidence: PhysicalWheelRecord::new(
                                definition.model,
                                first.device.version,
                                resolution.conflict,
                            ),
                        },
                    );
                    ambiguous |= resolution.conflict;
                    (id, resolution.configuration)
                }
            };
            if !registry_ambiguous
                && (matches.is_empty() || !ambiguous)
                && let Some(record) = self.registry.get_mut(&id)
            {
                for presentation in &group {
                    record.evidence.absorb(&presentation.device);
                }
            }
            let (representative, endpoint_ambiguous) =
                select_representative(&group, attached_path.as_deref());
            if let Some(existing) = discovered.iter_mut().find(|c| c.id == id) {
                // Two groups that match the same record are one wheel with
                // contradicting evidence: it is listed once, read-only. (The
                // legacy manager listed the same device ID twice.)
                existing.ambiguous = true;
                continue;
            }
            discovered.push(Candidate {
                id,
                configuration,
                device: representative.device.clone(),
                identity: representative.identity,
                ambiguous: ambiguous || endpoint_ambiguous,
            });
        }
        discovered.sort_by_key(|c| c.id);
        discovered.truncate(MAXIMUM_CANDIDATES);
        discovered
    }
}
