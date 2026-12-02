// SPDX-License-Identifier: GPL-3.0-or-later

//! The overview and the wheel the pages work on.

use super::*;

pub(super) fn apply_overview(s: &mut AppState, overview: Overview, fx: &mut Fx) {
    let was_latched = s
        .overview
        .as_ref()
        .is_some_and(|o| o.emergency_stop_latched);
    let latched = overview.emergency_stop_latched;
    s.overview = Some(overview);
    if latched && !was_latched {
        post(
            s,
            "estop",
            MessageKind::Error,
            strings::MSG_EMERGENCY_TITLE,
            strings::MSG_EMERGENCY_TEXT,
            None,
        );
    } else if !latched && was_latched {
        dismiss(s, "estop");
    }

    // The edited wheel disappeared (removed elsewhere): its drafts go with it.
    if let Some(id) = s.workspace.wheel
        && s.wheel(id).is_none()
    {
        if s.any_dirty() {
            post(
                s,
                "wheel",
                MessageKind::Warning,
                "",
                strings::MSG_WHEEL_GONE_DISCARDED,
                None,
            );
        }
        clear_workspace(s);
    }
    pick_workspace_wheel(s, fx);

    // Confirmations whose subject is gone are cancelled.
    let cancel = match s.confirm.as_ref().map(|c| &c.subject) {
        Some(ConfirmSubject::RemoveWheel { wheel, .. }) => {
            s.wheel(*wheel).is_none_or(|w| w.device_id.is_some())
        }
        Some(ConfirmSubject::ResetEmergencyStop) => !latched,
        _ => false,
    };
    if cancel {
        s.confirm = None;
    }
}

pub(super) fn clear_workspace(s: &mut AppState) {
    if let Some(id) = s.workspace.set_loading.take() {
        s.pending.remove(&id);
    }
    s.workspace.wheel = None;
    s.workspace.set = None;
    s.workspace.switching = false;
    s.workspace.selected_profile = None;
    s.wheel_editor = WheelDefaultEditor::default();
    s.profile_editor = None;
    if let Some(Confirmation {
        subject: ConfirmSubject::DeleteProfile { .. } | ConfirmSubject::UnsavedChanges { .. },
        ..
    }) = &s.confirm
    {
        s.confirm = None;
    }
}

/// Picks the wheel to edit when none is: the active wheel, else the first.
pub(super) fn pick_workspace_wheel(s: &mut AppState, fx: &mut Fx) {
    if s.workspace.wheel.is_some() {
        return;
    }
    let id = s
        .selected_wheel()
        .or_else(|| s.wheels().first())
        .map(|w| w.configuration_id);
    if let Some(id) = id {
        s.workspace.wheel = Some(id);
        if matches!(s.page, Page::Wheel | Page::Profiles) {
            load_profiles(s, fx);
        }
    }
}

pub(super) fn use_wheel(s: &mut AppState, id: Option<ConfigurationId>, fx: &mut Fx) {
    let Some(wheel) = id.and_then(|id| s.wheel(id)) else {
        return;
    };
    let Some(device) = wheel.device_id else {
        return;
    };
    if !s.connection.is_connected() {
        return;
    }
    force_stop(s, None, fx);
    send(
        s,
        fx,
        Purpose::SelectWheel,
        Request::SelectWheel {
            device: Some(device),
        },
    );
}
