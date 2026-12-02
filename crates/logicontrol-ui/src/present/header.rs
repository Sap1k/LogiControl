// SPDX-License-Identifier: GPL-3.0-or-later

//! The header, the confirmation dialog and the Overview page.

use super::*;

/// Broker status, status title, detail and kind shared by the header, the
/// Overview page and the Diagnostics health card.
pub fn status(s: &AppState) -> (BrokerStatus, String, String, MessageKind) {
    match &s.connection {
        Connection::Connecting => (
            BrokerStatus::Starting,
            strings::STATUS_STARTING.into(),
            strings::STATUS_STARTING_DETAIL.into(),
            MessageKind::Info,
        ),
        Connection::Stopped => (
            BrokerStatus::Stopped,
            strings::STATUS_STOPPED.into(),
            strings::STATUS_STOPPED_DETAIL.into(),
            MessageKind::Info,
        ),
        Connection::Lost(e) => (
            BrokerStatus::ConnectionLost,
            strings::STATUS_CONNECTION_LOST.into(),
            strings::connection_lost_detail(e),
            MessageKind::Warning,
        ),
        Connection::LaunchFailed(_) => (
            BrokerStatus::LaunchFailed,
            strings::STATUS_LAUNCH_FAILED.into(),
            strings::STATUS_LAUNCH_FAILED_DETAIL.into(),
            MessageKind::Error,
        ),
        Connection::VersionMismatch { major, minor } => (
            BrokerStatus::Incompatible,
            strings::STATUS_VERSION_MISMATCH.into(),
            strings::version_mismatch(*major, *minor),
            MessageKind::Error,
        ),
        Connection::NotOwnedByUser => (
            BrokerStatus::Incompatible,
            strings::STATUS_NOT_OWNED.into(),
            strings::STATUS_NOT_OWNED_DETAIL.into(),
            MessageKind::Error,
        ),
        Connection::Connected => {
            let Some(o) = &s.overview else {
                return (
                    BrokerStatus::Running,
                    strings::STATUS_LOADING.into(),
                    strings::STATUS_STARTING_DETAIL.into(),
                    MessageKind::Info,
                );
            };
            let (title, detail, kind) = if o.emergency_stop_latched {
                (
                    strings::STATUS_EMERGENCY_STOP.to_owned(),
                    strings::STATUS_EMERGENCY_STOP_DETAIL.to_owned(),
                    MessageKind::Error,
                )
            } else {
                match s.selected_wheel() {
                    Some(w) if w.is_ready => (
                        strings::wheel_ready(&w.display_name),
                        strings::STATUS_READY_DETAIL.to_owned(),
                        MessageKind::Success,
                    ),
                    Some(w) => (
                        strings::lifecycle_text(w.lifecycle_state).to_owned(),
                        strings::friendly_reason(w.lifecycle_reason).to_owned(),
                        MessageKind::Warning,
                    ),
                    None if o.wheels.iter().filter(|w| w.device_id.is_some()).count() > 1 => (
                        strings::STATUS_CHOOSE_WHEEL.to_owned(),
                        strings::STATUS_CHOOSE_WHEEL_DETAIL.to_owned(),
                        MessageKind::Warning,
                    ),
                    None => match o.wheels.iter().find(|w| w.device_id.is_some()) {
                        // One connected wheel that cannot be selected (for
                        // example an ambiguous identity): its own state.
                        Some(w) => (
                            strings::lifecycle_text(w.lifecycle_state).to_owned(),
                            strings::friendly_reason(w.lifecycle_reason).to_owned(),
                            MessageKind::Warning,
                        ),
                        None => (
                            strings::STATUS_NO_WHEEL.to_owned(),
                            strings::STATUS_NO_WHEEL_DETAIL.to_owned(),
                            MessageKind::Info,
                        ),
                    },
                }
            };
            (BrokerStatus::Running, title, detail, kind)
        }
    }
}

pub(super) fn app(s: &AppState) -> AppView {
    let (broker_status, title, _, status_kind) = status(s);
    let latched = s
        .overview
        .as_ref()
        .is_some_and(|o| o.emergency_stop_latched)
        && s.connection.is_connected();
    let active_profile_text = match (&s.overview, s.connection.is_connected()) {
        (Some(o), true) => strings::active_profile(
            o.active_profile_name
                .as_deref()
                .unwrap_or(strings::WHEEL_DEFAULT),
        ),
        _ => String::new(),
    };
    AppView {
        page: s.page.into(),
        broker_status,
        status_text: ss(title),
        status_kind,
        active_profile_text: ss(active_profile_text),
        emergency_stop_latched: latched,
        // Emergency Stop is always clickable (harmless without a broker);
        // Reset needs a live connection.
        emergency_stop_available: !latched || s.connection.is_connected(),
        messages: s
            .messages
            .iter()
            .map(|m| InfoMessage {
                key: ss(&m.key),
                kind: m.kind.into(),
                title: ss(&m.title),
                text: ss(&m.text),
                action_label: ss(match m.action {
                    Some(st::MessageAction::RetryLaunch) => strings::RETRY,
                    Some(st::MessageAction::StartBroker) => strings::START_BROKER,
                    Some(st::MessageAction::OpenDiagnostics) => strings::OPEN_DIAGNOSTICS,
                    Some(st::MessageAction::SetupDetails) => strings::DETAILS,
                    None => "",
                }),
            })
            .collect(),
        confirm: confirm(s),
        confirm_details: confirm_details(s).iter().map(ss).collect(),
        confirm_details_expanded: s.confirm.as_ref().is_some_and(|c| c.details_expanded),
        busy: s.is_busy(),
        nav_collapsed: s.preferences.nav_collapsed,
        soft_stop_note: ss(soft_stop_note(s)),
    }
}

/// The note shown next to the soft-stop controls when the connected broker
/// runs without soft stop (the setting would have no effect).
pub fn soft_stop_note(s: &AppState) -> &'static str {
    let off =
        s.connection.is_connected() && s.broker_info.as_ref().is_some_and(|i| !i.soft_stop_enabled);
    if off { strings::SOFT_STOP_NOTE } else { "" }
}

pub(super) fn confirm(s: &AppState) -> ConfirmRequest {
    let Some(c) = &s.confirm else {
        return ConfirmRequest::default();
    };
    let (title, message, accept, alternate, cancel, destructive) = match &c.subject {
        st::ConfirmSubject::ResetEmergencyStop => (
            strings::CONFIRM_RESET_TITLE.to_owned(),
            strings::CONFIRM_RESET_MESSAGE.to_owned(),
            strings::CONFIRM_RESET_ACCEPT,
            "",
            strings::CONFIRM_RESET_CANCEL,
            true,
        ),
        st::ConfirmSubject::DeleteProfile { name, .. } => (
            strings::CONFIRM_DELETE_TITLE.to_owned(),
            strings::confirm_delete_profile(name),
            strings::DELETE,
            "",
            strings::CANCEL,
            true,
        ),
        st::ConfirmSubject::RemoveWheel { name, .. } => (
            strings::CONFIRM_REMOVE_TITLE.to_owned(),
            strings::confirm_remove_wheel(name),
            strings::REMOVE,
            "",
            strings::CANCEL,
            true,
        ),
        st::ConfirmSubject::StopBroker => (
            strings::CONFIRM_STOP_TITLE.to_owned(),
            strings::CONFIRM_STOP_MESSAGE.to_owned(),
            strings::CONFIRM_STOP_ACCEPT,
            "",
            strings::CONFIRM_STOP_CANCEL,
            true,
        ),
        st::ConfirmSubject::UnsavedChanges { .. } => (
            strings::CONFIRM_UNSAVED_TITLE.to_owned(),
            strings::CONFIRM_UNSAVED_MESSAGE.to_owned(),
            strings::SAVE,
            strings::DISCARD,
            strings::CANCEL,
            false,
        ),
        st::ConfirmSubject::RestartBroker { active_effects } => (
            strings::CONFIRM_RESTART_TITLE.to_owned(),
            if *active_effects {
                strings::CONFIRM_RESTART_MESSAGE_ACTIVE
            } else {
                strings::CONFIRM_RESTART_MESSAGE
            }
            .to_owned(),
            strings::CONFIRM_RESTART_ACCEPT,
            "",
            strings::CONFIRM_RESTART_CANCEL,
            *active_effects,
        ),
        st::ConfirmSubject::Setup(action) => match action {
            SetupAction::Install => (
                strings::CONFIRM_INSTALL_TITLE.to_owned(),
                strings::CONFIRM_INSTALL_MESSAGE.to_owned(),
                strings::CONFIRM_INSTALL_ACCEPT,
                "",
                strings::CANCEL,
                false,
            ),
            SetupAction::Repair => (
                strings::CONFIRM_REPAIR_TITLE.to_owned(),
                strings::CONFIRM_REPAIR_MESSAGE.to_owned(),
                strings::CONFIRM_REPAIR_ACCEPT,
                "",
                strings::CANCEL,
                false,
            ),
            SetupAction::Replace => (
                strings::CONFIRM_REPLACE_TITLE.to_owned(),
                strings::CONFIRM_REPLACE_MESSAGE.to_owned(),
                strings::CONFIRM_REPLACE_ACCEPT,
                "",
                strings::CANCEL,
                true,
            ),
            SetupAction::Uninstall => (
                strings::CONFIRM_UNINSTALL_TITLE.to_owned(),
                strings::CONFIRM_UNINSTALL_MESSAGE.to_owned(),
                strings::CONFIRM_UNINSTALL_ACCEPT,
                "",
                strings::CANCEL,
                true,
            ),
        },
    };
    ConfirmRequest {
        open: true,
        token: ss(&c.token),
        title: ss(title),
        message: ss(message),
        details: Default::default(),
        accept_label: ss(accept),
        alternate_label: ss(alternate),
        cancel_label: ss(cancel),
        destructive,
    }
}

/// The "What will change" bullets of the open confirmation (setup actions
/// only; empty otherwise).
pub fn confirm_details(s: &AppState) -> Vec<String> {
    let mut lines = match s.confirm.as_ref().map(|c| &c.subject) {
        Some(st::ConfirmSubject::Setup(action)) => strings::confirm_setup_details(
            *action,
            s.provider
                .status
                .as_ref()
                .map_or(&[][..], |p| p.foreign.as_slice()),
        ),
        _ => Vec::new(),
    };
    // Rows are keyed by their text: drop repeats.
    let mut seen = std::collections::HashSet::new();
    lines.retain(|l| seen.insert(l.clone()));
    lines
}

pub(super) fn overview(s: &AppState) -> OverviewView {
    let (_, title, detail, status_kind) = status(s);
    let launch_failure = match &s.connection {
        Connection::LaunchFailed(f) => LaunchFailure {
            executable_path: ss(&f.executable_path),
            exit_code: ss(f.exit_code.map(strings::exit_code).unwrap_or_default()),
            error_text: ss(&f.error),
        },
        _ => LaunchFailure::default(),
    };
    let live = s.overview.as_ref().filter(|_| s.connection.is_connected());
    let session = match live {
        Some(o) => SessionInfo {
            application: ss(o
                .active_application_name
                .as_deref()
                .filter(|n| !n.trim().is_empty())
                .unwrap_or(strings::NO_GAME)),
            profile: ss(o
                .active_profile_name
                .as_deref()
                .unwrap_or(strings::WHEEL_DEFAULT)),
            steering_range: ss(strings::degrees(o.active_settings.range_degrees)),
            overall_strength: ss(strings::percent(o.active_settings.master_percent)),
            game_active: o.provider_session_count > 0,
        },
        None => SessionInfo {
            application: ss(strings::NO_GAME),
            profile: ss(strings::WHEEL_DEFAULT),
            steering_range: ss(strings::NOT_AVAILABLE),
            overall_strength: ss(strings::NOT_AVAILABLE),
            game_active: false,
        },
    };
    let automatic = live.is_none_or(|o| o.pinned_device_id.is_none());
    let wheel_name = s
        .selected_wheel()
        .filter(|_| live.is_some())
        .map(|w| w.display_name.clone())
        .unwrap_or_default();
    let detail_text = if automatic {
        strings::selection_automatic(if wheel_name.is_empty() {
            strings::NONE_YET
        } else {
            &wheel_name
        })
    } else {
        strings::selection_manual(&wheel_name)
    };
    OverviewView {
        status_title: ss(title),
        status_detail: ss(detail),
        status_kind,
        launch_failure,
        session,
        selection_automatic: automatic,
        active_wheel_name: ss(wheel_name),
        selection_detail: ss(detail_text),
    }
}
