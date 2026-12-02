// SPDX-License-Identifier: GPL-3.0-or-later

//! Connection-evidence rules: which HID presentations belong to the same
//! physical wheel, and which native presentation a mode switch produced.
//!
//! Ported exactly from `BrokerDeviceManager.cs` (`SamePhysicalEvidence`,
//! `PhysicalWheelRecord.Matches`/`Absorb`, `Correlates`, `CorrelationMethod`,
//! `SelectRepresentative`, `PresentationRank`). The correlation and ambiguity
//! policy is device-safety logic and unchanged from legacy; the store alias
//! format ([`persistent_aliases`]) is this crate's own (the store is a clean
//! break). All string comparisons are case-insensitive like the legacy
//! `OrdinalIgnoreCase`.

use logicontrol_hid::HidDeviceInfo;
use logicontrol_protocol::catalog::{LOGITECH_VENDOR_ID, WheelDefinition, WheelIdentity};
use logicontrol_protocol::{CorrelationMethod, WheelModel, try_identify};
use uuid::Uuid;

/// Case-insensitive equality (`StringComparison.OrdinalIgnoreCase`).
pub fn eq_ignore_case(left: &str, right: &str) -> bool {
    left.chars()
        .flat_map(char::to_uppercase)
        .eq(right.chars().flat_map(char::to_uppercase))
}

fn key(value: &str) -> String {
    value.chars().flat_map(char::to_uppercase).collect()
}

/// `!string.IsNullOrWhiteSpace(value)`.
fn non_blank(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|text| !text.trim().is_empty())
}

fn locations_intersect(left: &HidDeviceInfo, right: &HidDeviceInfo) -> bool {
    left.location_paths
        .iter()
        .any(|a| right.location_paths.iter().any(|b| eq_ignore_case(a, b)))
}

fn same_parent(left: &HidDeviceInfo, right: &HidDeviceInfo) -> bool {
    match (
        non_blank(&left.parent_instance_id),
        &right.parent_instance_id,
    ) {
        (Some(a), Some(b)) => eq_ignore_case(a, b),
        _ => false,
    }
}

fn identify(device: &HidDeviceInfo) -> Option<WheelIdentity> {
    try_identify(device.vendor_id, device.product_id, device.version)
}

/// Whether two presentations are the same physical wheel (`SamePhysicalEvidence`).
///
/// Same revision and model are required. Then container ID, an intersecting
/// location path, or the same parent instance proves it. When both sides have
/// comparable strong evidence (both a container, or both location paths) that
/// did not match, they are different wheels. Otherwise the same parent or the
/// same instance ID is accepted as weak evidence.
pub fn same_physical_evidence(left: &HidDeviceInfo, right: &HidDeviceInfo) -> bool {
    if left.version != right.version {
        return false;
    }
    match (identify(left), identify(right)) {
        (Some(a), Some(b)) if a.model() == b.model() => {}
        _ => return false,
    }
    if left.container_id.is_some() && left.container_id == right.container_id
        || locations_intersect(left, right)
        || same_parent(left, right)
    {
        return true;
    }
    let comparable_strong = left.container_id.is_some() && right.container_id.is_some()
        || !left.location_paths.is_empty() && !right.location_paths.is_empty();
    if comparable_strong {
        return false;
    }
    same_parent(left, right) || eq_ignore_case(&left.instance_id, &right.instance_id)
}

/// Whether `candidate` is the presentation `source` re-enumerated as (`Correlates`).
pub fn correlates(source: &HidDeviceInfo, candidate: &HidDeviceInfo) -> bool {
    source.container_id.is_some() && candidate.container_id == source.container_id
        || locations_intersect(source, candidate)
        || same_parent(source, candidate)
}

/// Which evidence correlated `candidate` with `source` (`CorrelationMethod`).
/// Only meaningful when [`correlates`] is true.
pub fn correlation_method(source: &HidDeviceInfo, candidate: &HidDeviceInfo) -> CorrelationMethod {
    if source.container_id.is_some() && candidate.container_id == source.container_id {
        CorrelationMethod::ContainerId
    } else if locations_intersect(source, candidate) {
        CorrelationMethod::LocationPath
    } else {
        CorrelationMethod::ParentInstance
    }
}

/// Whether `device` is `definition`'s native presentation (`IsPreferredPresentationOf`).
/// Like the legacy check, the HID usage is not consulted.
pub fn is_preferred_presentation_of(device: &HidDeviceInfo, definition: &WheelDefinition) -> bool {
    device.vendor_id == LOGITECH_VENDOR_ID
        && device.product_id == definition.preferred_product_id()
        && definition.matches_revision(device.version)
}

/// An identified presentation.
#[derive(Clone, Debug)]
pub struct Presentation {
    /// The HID interface.
    pub device: HidDeviceInfo,
    /// Its catalog identity.
    pub identity: WheelIdentity,
}

/// Rank of a presentation: its index in the definition's presentation list
/// (later = more native). `-1` if absent (cannot happen for an identity).
fn presentation_rank(presentation: &Presentation) -> i32 {
    presentation
        .identity
        .definition
        .presentations
        .iter()
        .position(|value| value.product_id == presentation.device.product_id)
        .map_or(-1, |index| index as i32)
}

/// Picks the presentation that represents a physical wheel
/// (`SelectRepresentative`): the highest-ranked one; among equals the one at
/// `attached_path`; otherwise the first, flagged ambiguous.
pub fn select_representative<'a>(
    group: &'a [Presentation],
    attached_path: Option<&str>,
) -> (&'a Presentation, bool) {
    let best_rank = group.iter().map(presentation_rank).max().unwrap_or(-1);
    let best: Vec<&Presentation> = group
        .iter()
        .filter(|value| presentation_rank(value) == best_rank)
        .collect();
    if best.len() == 1 {
        return (best[0], false);
    }
    let attached: Vec<&Presentation> = best
        .iter()
        .copied()
        .filter(|value| attached_path.is_some_and(|path| eq_ignore_case(&value.device.path, path)))
        .collect();
    if attached.len() == 1 {
        (attached[0], false)
    } else {
        (best[0], true)
    }
}

/// Groups identified presentations into physical wheels (the grouping half of
/// `CreatePhysicalCandidates`). Input order is preserved inside groups.
pub fn group_presentations(presentations: Vec<Presentation>) -> Vec<Vec<Presentation>> {
    let mut groups: Vec<Vec<Presentation>> = Vec::new();
    for presentation in presentations {
        let matches: Vec<usize> = groups
            .iter()
            .enumerate()
            .filter(|(_, group)| {
                group
                    .iter()
                    .any(|existing| same_physical_evidence(&existing.device, &presentation.device))
            })
            .map(|(index, _)| index)
            .collect();
        let Some(&first) = matches.first() else {
            groups.push(vec![presentation]);
            continue;
        };
        groups[first].push(presentation);
        for &index in matches.iter().skip(1).rev() {
            let merged = groups.remove(index);
            groups[first].extend(merged);
        }
    }
    groups
}

/// Alias strings of a group for the store; the format is documented on
/// [`WheelIdentityRequest::aliases`](crate::link::WheelIdentityRequest::aliases).
pub fn persistent_aliases(group: &[Presentation]) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for presentation in group {
        if let Some(container) = presentation.device.container_id {
            all.push(format!("container:{}", container_text(container)));
        }
        for path in &presentation.device.location_paths {
            all.push(format!("location:{path}"));
        }
    }
    for presentation in group {
        if let Some(parent) = non_blank(&presentation.device.parent_instance_id) {
            all.push(format!("parent:{parent}"));
        }
    }
    let mut seen: Vec<String> = Vec::new();
    let mut result = Vec::new();
    for alias in all {
        let alias_key = key(&alias);
        if !seen.contains(&alias_key) {
            seen.push(alias_key);
            result.push(alias);
        }
    }
    result
}

/// A container ID as used in aliases: lowercase, hyphenated.
pub fn container_text(container: Uuid) -> String {
    container.hyphenated().to_string()
}

/// Accumulated connection evidence of one physical wheel (`PhysicalWheelRecord`).
#[derive(Clone, Debug)]
pub struct PhysicalWheelRecord {
    /// The model every presentation of this wheel identifies as.
    pub model: WheelModel,
    /// The USB `bcdDevice` every presentation of this wheel reports.
    pub revision: u16,
    /// The store reported an alias conflict when the record was created.
    pub has_configuration_conflict: bool,
    container_ids: Vec<Uuid>,
    location_paths: Vec<String>,
    parent_instance_ids: Vec<String>,
    instance_ids: Vec<String>,
}

impl PhysicalWheelRecord {
    /// A record without evidence.
    pub fn new(model: WheelModel, revision: u16, has_configuration_conflict: bool) -> Self {
        Self {
            model,
            revision,
            has_configuration_conflict,
            container_ids: Vec::new(),
            location_paths: Vec::new(),
            parent_instance_ids: Vec::new(),
            instance_ids: Vec::new(),
        }
    }

    /// Whether `presentation` belongs to this wheel (`PhysicalWheelRecord.Matches`).
    pub fn matches(&self, presentation: &Presentation) -> bool {
        let device = &presentation.device;
        if self.model != presentation.identity.model() || self.revision != device.version {
            return false;
        }
        let parent_known = non_blank(&device.parent_instance_id)
            .is_some_and(|parent| self.parent_instance_ids.contains(&key(parent)));
        if device
            .container_id
            .is_some_and(|container| self.container_ids.contains(&container))
            || device
                .location_paths
                .iter()
                .any(|path| self.location_paths.contains(&key(path)))
            || parent_known
        {
            return true;
        }
        let comparable_strong = device.container_id.is_some() && !self.container_ids.is_empty()
            || !device.location_paths.is_empty() && !self.location_paths.is_empty();
        if comparable_strong {
            return false;
        }
        parent_known || self.instance_ids.contains(&key(&device.instance_id))
    }

    /// Adds `device`'s evidence (`PhysicalWheelRecord.Absorb`).
    pub fn absorb(&mut self, device: &HidDeviceInfo) {
        if let Some(container) = device.container_id
            && !self.container_ids.contains(&container)
        {
            self.container_ids.push(container);
        }
        for path in &device.location_paths {
            let path_key = key(path);
            if !self.location_paths.contains(&path_key) {
                self.location_paths.push(path_key);
            }
        }
        if let Some(parent) = non_blank(&device.parent_instance_id) {
            let parent_key = key(parent);
            if !self.parent_instance_ids.contains(&parent_key) {
                self.parent_instance_ids.push(parent_key);
            }
        }
        let instance_key = key(&device.instance_id);
        if !self.instance_ids.contains(&instance_key) {
            self.instance_ids.push(instance_key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logicontrol_hid::DriverInfo;

    fn device(pid: u16, suffix: &str) -> HidDeviceInfo {
        HidDeviceInfo {
            path: format!("path-{suffix}"),
            instance_id: format!("HID\\{suffix}"),
            vendor_id: 0x046D,
            product_id: pid,
            version: 0x1326,
            usage_page: 1,
            usage: 4,
            input_report_len: 8,
            output_report_len: 8,
            feature_report_len: 9,
            container_id: None,
            location_paths: Vec::new(),
            parent_instance_id: None,
            bus_reported_description: None,
            driver: DriverInfo::default(),
        }
    }

    fn presentation(device: HidDeviceInfo) -> Presentation {
        let identity = identify(&device).unwrap();
        Presentation { device, identity }
    }

    #[test]
    fn case_insensitive_comparison() {
        assert!(eq_ignore_case("Path-A", "pATH-a"));
        assert!(!eq_ignore_case("path-a", "path-b"));
        assert!(!eq_ignore_case("path-a", "path-ab"));
    }

    #[test]
    fn strong_evidence_that_disagrees_separates_wheels() {
        let mut a = device(0xC29A, "a");
        let mut b = device(0xC29A, "b");
        a.container_id = Some(Uuid::from_u128(1));
        b.container_id = Some(Uuid::from_u128(2));
        a.instance_id = "same".into();
        b.instance_id = "SAME".into();
        assert!(!same_physical_evidence(&a, &b));
        b.container_id = None;
        // No comparable strong evidence: the weak instance-ID fallback applies.
        assert!(same_physical_evidence(&a, &b));
    }

    #[test]
    fn different_revision_or_model_is_never_the_same_wheel() {
        let a = device(0xC29A, "a");
        let mut b = a.clone();
        b.version = 0x1327;
        assert!(same_physical_evidence(&a, &a.clone()));
        assert!(!same_physical_evidence(&a, &b));
        let mut unknown = a.clone();
        unknown.version = 0x2000;
        assert!(!same_physical_evidence(&unknown, &unknown.clone()));
    }

    #[test]
    fn aliases_follow_the_legacy_layout() {
        let mut a = device(0xC294, "a");
        a.container_id = Some(Uuid::from_u128(0xABCD));
        a.location_paths = vec!["LOC(1)".into(), "loc(1)".into()];
        a.parent_instance_id = Some("USB\\P".into());
        let mut b = device(0xC29A, "b");
        b.location_paths = vec!["LOC(2)".into()];
        b.parent_instance_id = Some("  ".into());
        let aliases = persistent_aliases(&[presentation(a), presentation(b)]);
        assert_eq!(
            aliases,
            vec![
                "container:00000000-0000-0000-0000-00000000abcd".to_owned(),
                "location:LOC(1)".to_owned(),
                "location:LOC(2)".to_owned(),
                "parent:USB\\P".to_owned(),
            ]
        );
    }

    #[test]
    fn grouping_merges_bridged_groups() {
        let mut a = device(0xC29A, "a");
        a.location_paths = vec!["L1".into()];
        a.container_id = Some(Uuid::from_u128(1));
        let mut b = device(0xC29A, "b");
        b.location_paths = vec!["L2".into()];
        b.container_id = Some(Uuid::from_u128(2));
        let mut bridge = device(0xC294, "c");
        bridge.location_paths = vec!["L1".into(), "L2".into()];
        let groups =
            group_presentations(vec![presentation(a), presentation(b), presentation(bridge)]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].len(), 3);
    }

    #[test]
    fn representative_prefers_native_then_attached_path() {
        let compat = presentation(device(0xC294, "c"));
        let native = presentation(device(0xC29A, "n"));
        let group = vec![compat.clone(), native.clone()];
        let (chosen, ambiguous) = select_representative(&group, None);
        assert_eq!(chosen.device.path, "path-n");
        assert!(!ambiguous);
        let twins = vec![native.clone(), presentation(device(0xC29A, "m"))];
        assert!(select_representative(&twins, None).1);
        let (chosen, ambiguous) = select_representative(&twins, Some("PATH-M"));
        assert_eq!(chosen.device.path, "path-m");
        assert!(!ambiguous);
    }

    #[test]
    fn correlation_methods() {
        let mut source = device(0xC294, "s");
        let mut native = device(0xC29A, "n");
        source.parent_instance_id = Some("P".into());
        native.parent_instance_id = Some("p".into());
        assert!(correlates(&source, &native));
        assert_eq!(
            correlation_method(&source, &native),
            CorrelationMethod::ParentInstance
        );
        source.location_paths = vec!["L".into()];
        native.location_paths = vec!["l".into()];
        assert_eq!(
            correlation_method(&source, &native),
            CorrelationMethod::LocationPath
        );
        source.container_id = Some(Uuid::from_u128(5));
        native.container_id = Some(Uuid::from_u128(5));
        assert_eq!(
            correlation_method(&source, &native),
            CorrelationMethod::ContainerId
        );
    }

    #[test]
    fn record_matching_uses_accumulated_evidence() {
        let mut first = device(0xC29A, "a");
        first.container_id = Some(Uuid::from_u128(9));
        first.parent_instance_id = Some("USB\\X".into());
        let mut record = PhysicalWheelRecord::new(WheelModel::DrivingForceGT, 0x1326, false);
        record.absorb(&first);
        let mut other = device(0xC29A, "b");
        other.container_id = Some(Uuid::from_u128(10));
        assert!(!record.matches(&presentation(other.clone())));
        other.parent_instance_id = Some("usb\\x".into());
        assert!(record.matches(&presentation(other)));
    }
}
