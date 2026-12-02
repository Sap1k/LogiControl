// SPDX-License-Identifier: GPL-3.0-or-later

//! The Wheel page.

use super::*;

pub(super) fn content_base(s: &AppState) -> Option<ContentState> {
    match &s.connection {
        Connection::Connecting => Some(ContentState::Loading),
        Connection::Connected if s.overview.is_none() => Some(ContentState::Loading),
        Connection::Connected => None,
        _ => Some(ContentState::BrokerStopped),
    }
}

/// Maps a wheel record to its list row.
pub fn wheel_row(info: &WheelControlInfo) -> WheelRow {
    let connected = info.device_id.is_some();
    let conflict = info.identity_status == WheelIdentityStatus::Conflicting;
    let (status, status_kind) = if conflict {
        (strings::WHEEL_CONFLICT, MessageKind::Error)
    } else if connected && info.is_ready {
        (strings::WHEEL_CONNECTED_READY, MessageKind::Success)
    } else if connected {
        (
            strings::lifecycle_text(info.lifecycle_state),
            MessageKind::Warning,
        )
    } else {
        (strings::WHEEL_SAVED_DISCONNECTED, MessageKind::Info)
    };
    let opt = |value: &Option<String>| ss(value.as_deref().unwrap_or(strings::NOT_AVAILABLE));
    WheelRow {
        key: ss(info.configuration_id.to_string()),
        display_name: ss(&info.display_name),
        status_text: ss(status),
        status_kind,
        connected,
        ready: info.is_ready,
        active: info.is_selected,
        identity_conflict: conflict,
        model_name: ss(strings::model_name(info.model)),
        presented_pid: ss(if info.presented_product_id == 0 {
            strings::NOT_AVAILABLE.to_owned()
        } else {
            strings::hex_id(info.presented_product_id)
        }),
        revision: ss(if info.version_number == 0 {
            strings::NOT_AVAILABLE.to_owned()
        } else {
            strings::revision(info.version_number)
        }),
        driver_service: opt(&info.driver_service),
        driver_provider: opt(&info.driver_provider),
        driver_inf: opt(&info.driver_inf_path),
        input_report: ss(strings::report_bytes(info.input_report_len)),
        output_report: ss(strings::report_bytes(info.output_report_len)),
        feature_report: ss(strings::report_bytes(info.feature_report_len)),
        device_path: ss(&info.device_path),
    }
}

pub fn tuning(t: &WheelTuningSettings) -> TuningValues {
    TuningValues {
        range_degrees: t.range_degrees,
        master_percent: t.master_percent,
        idle_centering_percent: t.idle_autocenter_percent,
        soft_stop_enabled: t.soft_stop_enabled,
        soft_stop_percent: t.soft_stop_percent,
        periodic_percent: t.periodic_percent,
        spring_percent: t.spring_percent,
        damper_percent: t.damper_percent,
        friction_percent: t.friction_percent,
    }
}

pub fn limits(wheel: Option<&WheelControlInfo>) -> Limits {
    match wheel {
        Some(w) => Limits {
            min: w.minimum_range_degrees,
            max: w.maximum_range_degrees,
            step: 10,
            discrete: w.discrete_ranges.clone(),
            labels: w
                .discrete_ranges
                .iter()
                .map(|r| ss(strings::degrees(*r)))
                .collect(),
        },
        None => Limits {
            min: 40,
            max: 900,
            step: 10,
            ..Limits::default()
        },
    }
}

pub(super) fn editable(s: &AppState) -> bool {
    s.connection.is_connected()
        && s.edited_wheel()
            .is_some_and(|w| w.identity_status == WheelIdentityStatus::Confirmed)
}

pub(super) fn saved_text(status: &SaveStatus) -> SharedString {
    ss(if *status == SaveStatus::Saved {
        strings::SAVED
    } else {
        ""
    })
}

pub(super) fn wheel(s: &AppState) -> WheelView {
    let content_state = content_base(s).unwrap_or(if s.wheels().is_empty() {
        ContentState::NoWheel
    } else {
        ContentState::Ready
    });
    let edited = s.edited_wheel();
    let edited_index = s
        .workspace
        .wheel
        .and_then(|id| s.wheels().iter().position(|w| w.configuration_id == id))
        .map_or(-1, |i| i as i32);
    let connected = edited.is_some_and(|w| w.device_id.is_some());
    let o = s.overview.as_ref();
    let editor = &s.wheel_editor;
    let issue = reduce::wheel_default_issue(s);
    let apply_on_save = edited.is_some_and(|w| w.is_selected && w.is_ready)
        && o.is_some_and(|o| o.provider_session_count == 0);
    WheelView {
        content_state,
        wheels: s.wheels().iter().map(wheel_row).collect(),
        edited_index,
        edited_is_active: edited.is_some_and(|w| w.is_selected),
        selection_automatic: o.is_none_or(|o| o.pinned_device_id.is_none()),
        can_remove: s.connection.is_connected() && edited.is_some() && !connected,
        remove_hint: ss(if !s.connection.is_connected() {
            strings::REMOVE_HINT_BROKER
        } else if connected {
            strings::REMOVE_HINT_CONNECTED
        } else {
            strings::REMOVE_HINT_DISCONNECTED
        }),
        identity_warning: ss(strings::IDENTITY_WARNING),
        details_expanded: s.workspace.details_expanded,
        tuning: tuning(&editor.draft),
        limits: limits(edited),
        editor: EditorStatus {
            enabled: editable(s) && editor.loaded.is_some(),
            dirty: editor.is_dirty(),
            busy: matches!(editor.save, SaveStatus::Saving(_)),
            apply_on_save,
            can_save: issue.is_none(),
            saved_text: saved_text(&editor.save),
            error_text: ss(match (&editor.save, &issue) {
                (SaveStatus::Failed(t), _) => t.clone(),
                (_, Some(i)) => strings::error_kind_text(i.kind).to_owned(),
                _ => String::new(),
            }),
        },
        advanced_expanded: s.preferences.advanced_expanded,
    }
}
