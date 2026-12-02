// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared helpers: requests, timers, messages, dialogs and the profile
//! checks the editor shows.

use super::*;
use logicontrol_protocol::profile_rules::{
    normalize_executable_path, normalize_name, same_executable,
};

pub(super) fn parse_config(key: &str) -> Option<ConfigurationId> {
    Uuid::parse_str(key).ok().map(ConfigurationId)
}

pub(super) fn send(s: &mut AppState, fx: &mut Fx, purpose: Purpose, request: Request) -> RequestId {
    let id = s.begin(purpose);
    fx.push(Effect::Request { id, request });
    id
}

pub(super) fn send_safety(s: &mut AppState, fx: &mut Fx, purpose: Purpose, request: SafetyRequest) {
    let id = s.begin(purpose);
    fx.push(Effect::Safety { id, request });
}

pub(super) fn start_timer(fx: &mut Fx, timer: TimerId) {
    fx.push(Effect::StartTimer(timer));
}

pub(super) fn persist(fx: &mut Fx) {
    start_timer(fx, TimerId::PersistPreferences);
}

/// Posts (or replaces) an info-bar message, newest first.
pub fn post(
    s: &mut AppState,
    key: &str,
    kind: MessageKind,
    title: &str,
    text: &str,
    action: Option<MessageAction>,
) {
    dismiss(s, key);
    s.messages.insert(
        0,
        Message {
            key: key.to_owned(),
            kind,
            title: title.to_owned(),
            text: text.to_owned(),
            action,
        },
    );
}

pub(super) fn dismiss(s: &mut AppState, key: &str) {
    s.messages.retain(|m| m.key != key);
}

pub(super) fn ask(s: &mut AppState, subject: ConfirmSubject) {
    let token = format!("confirm-{}", s.next_id);
    s.next_id += 1;
    s.confirm = Some(Confirmation {
        token,
        subject,
        details_expanded: false,
    });
}

pub(super) fn pick(s: &mut AppState, purpose: PickPurpose, fx: &mut Fx) {
    let token = s.next_id;
    s.next_id += 1;
    let kind = match purpose {
        PickPurpose::Executable => PickKind::Executable,
        PickPurpose::ImportFile => PickKind::ImportFile,
    };
    s.pick = Some((token, purpose));
    fx.push(Effect::PickFile { token, kind });
}

pub(super) fn save_file(
    s: &mut AppState,
    kind: SaveKind,
    name: String,
    bytes: Vec<u8>,
    fx: &mut Fx,
) {
    let token = s.next_id;
    s.next_id += 1;
    s.saving_file = Some((token, kind));
    fx.push(Effect::SaveFile {
        token,
        kind: match kind {
            SaveKind::ExportProfiles { .. } => SaveFileKind::ExportFile,
            SaveKind::SupportBundle { .. } => SaveFileKind::SupportBundle,
        },
        suggested_name: name,
        bytes,
    });
}

pub(super) fn apply_field(t: &mut WheelTuningSettings, field: TuningField, value: i32) {
    match field {
        TuningField::RangeDegrees => t.range_degrees = value,
        TuningField::MasterPercent => t.master_percent = value,
        TuningField::IdleCenteringPercent => t.idle_autocenter_percent = value,
        TuningField::SoftStopPercent => t.soft_stop_percent = value,
        TuningField::PeriodicPercent => t.periodic_percent = value,
        TuningField::SpringPercent => t.spring_percent = value,
        TuningField::DamperPercent => t.damper_percent = value,
        TuningField::FrictionPercent => t.friction_percent = value,
    }
}

/// Where a broker field name is shown in the profile editor.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum FieldTarget {
    Name,
    Executable,
    Settings,
    Other,
}

pub fn field_target(field: &str) -> FieldTarget {
    match field {
        "name" => FieldTarget::Name,
        "executablePath" => FieldTarget::Executable,
        f if f == "settings" || f.starts_with("settings.") => FieldTarget::Settings,
        _ => FieldTarget::Other,
    }
}

pub(super) fn issue(field: &str, kind: ErrorKind) -> ValidationIssue {
    ValidationIssue {
        field: field.to_owned(),
        kind,
        message: String::new(),
    }
}

/// Checks a tuning against the wheel model's catalog entry.
pub fn tuning_issue(
    tuning: &WheelTuningSettings,
    model: logicontrol_protocol::model::WheelModel,
) -> Option<ValidationIssue> {
    validate_tuning(tuning, catalog::definition(model))
        .err()
        .map(|e| match e.error_kind() {
            ErrorKind::RangeUnsupported => {
                issue("settings.rangeDegrees", ErrorKind::RangeUnsupported)
            }
            kind => issue("settings", kind),
        })
}

/// All issues of the open profile: local checks (immediate) merged with the
/// broker's last validation, without duplicates.
pub fn profile_issues(s: &AppState) -> Vec<ValidationIssue> {
    let Some(editor) = &s.profile_editor else {
        return Vec::new();
    };
    let d = &editor.draft;
    let mut issues = Vec::new();
    // The same rules the broker's store applies (`profile_rules`), so the
    // editor never accepts what the broker will refuse, or the reverse.
    if let Err(error) = normalize_name(&d.name) {
        issues.push(issue("name", error.error_kind()));
    }
    match normalize_executable_path(&d.executable_path) {
        Err(error) => issues.push(issue("executablePath", error.error_kind())),
        Ok(exe) => {
            let duplicate = s.profile_set().is_some_and(|set| {
                set.profiles
                    .iter()
                    .any(|p| Some(p.id) != editor.id && same_executable(&p.executable_path, &exe))
            });
            if duplicate {
                issues.push(issue("executablePath", ErrorKind::DuplicateExecutable));
            }
        }
    }
    if let Some(set) = s.profile_set()
        && let Some(i) = tuning_issue(&d.settings, set.model)
    {
        issues.push(i);
    }
    for b in &editor.broker_issues {
        // One message per editor field: a local check for the same field wins.
        let target = field_target(&b.field);
        if !issues.iter().any(|i| field_target(&i.field) == target) {
            issues.push(b.clone());
        }
    }
    issues
}

/// Whether the open profile can be saved now.
pub fn can_save_profile(s: &AppState) -> bool {
    s.connection.is_connected()
        && s.profile_editor
            .as_ref()
            .is_some_and(|e| !matches!(e.save, SaveStatus::Saving(_)) && e.is_dirty())
        && profile_issues(s).is_empty()
}

/// Validation problem of the wheel-default draft, if any.
pub fn wheel_default_issue(s: &AppState) -> Option<ValidationIssue> {
    let model = s.edited_wheel()?.model;
    tuning_issue(&s.wheel_editor.draft, model)
}
