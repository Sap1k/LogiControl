// SPDX-License-Identifier: GPL-3.0-or-later

//! Startup, timers, the broker connection and the broker process.

use super::*;

pub(super) fn started(s: &mut AppState, startup: Startup, fx: &mut Fx) {
    s.started = true;
    s.now = startup.now;
    s.utc_offset = startup.utc_offset;
    s.user_name = startup.user_name;
    s.preferences = startup.preferences;
    s.window.visible = startup.window_visible;
    s.launch_at_sign_in.enabled = startup.launch_at_sign_in;
    s.host.auto_launch = startup.auto_launch;
    read_provider(s, fx);
    if s.window.visible {
        start_timer(fx, TimerId::Refresh);
        refresh_now(s, fx);
    }
}

pub(super) fn timer(s: &mut AppState, id: TimerId, fx: &mut Fx) {
    match id {
        TimerId::Refresh => {
            if !s.window.visible {
                fx.push(Effect::StopTimer(TimerId::Refresh));
                return;
            }
            s.refresh_ticks += 1;
            refresh_now(s, fx);
            if s.page == Page::Diagnostics && s.refresh_ticks.is_multiple_of(DIAGNOSTICS_POLL_TICKS)
            {
                fetch_diagnostics(s, fx);
            }
        }
        TimerId::InputPoll => {
            if s.input.monitor == MonitorPhase::Running
                && s.input.poll_in_flight.is_none()
                && s.connection.is_connected()
            {
                let after_sequence = s.input.last_sequence;
                let id = send(
                    s,
                    fx,
                    Purpose::InputPoll,
                    Request::InputSnapshot { after_sequence },
                );
                s.input.poll_in_flight = Some(id);
            }
        }
        TimerId::ForceRenew => force_renew(s, fx),
        TimerId::Validate => {
            if s.connection.is_connected()
                && let (Some(wheel), Some(editor)) = (s.workspace.wheel, &s.profile_editor)
            {
                let revision = editor.revision;
                let request = editor.draft.request(wheel, editor.id);
                send(
                    s,
                    fx,
                    Purpose::Validate { revision },
                    Request::ValidateProfile(request),
                );
            }
        }
        TimerId::PersistPreferences => fx.push(Effect::PersistPreferences(s.preferences.clone())),
    }
}

/// Single-flight overview poll. Passes the known revision so an unchanged
/// broker answers "not modified" and nothing is rebuilt.
pub(super) fn refresh_now(s: &mut AppState, fx: &mut Fx) {
    if s.refresh_in_flight.is_some() || !s.window.visible {
        return;
    }
    let if_changed_since = if s.connection.is_connected() {
        s.overview.as_ref().map(|o| o.revision)
    } else {
        None
    };
    let id = send(
        s,
        fx,
        Purpose::Refresh,
        Request::Overview { if_changed_since },
    );
    s.refresh_in_flight = Some(id);
}

pub(super) fn window_visible(s: &mut AppState, visible: bool, fx: &mut Fx) {
    let was = s.window.visible;
    s.window.visible = visible;
    if visible && !was {
        start_timer(fx, TimerId::Refresh);
        refresh_now(s, fx);
        read_provider(s, fx);
        if s.page == Page::Diagnostics {
            fetch_diagnostics(s, fx);
        }
    } else if !visible && was {
        fx.push(Effect::StopTimer(TimerId::Refresh));
    }
}

pub(super) fn is_transport(error: &ClientError) -> bool {
    !matches!(error, ClientError::Broker { .. })
}

/// Marks the broker reachable; on a re-attach reloads what the page shows.
pub(super) fn on_connected(s: &mut AppState, fx: &mut Fx) {
    if s.connection.is_connected() {
        return;
    }
    let was_lost = matches!(
        s.connection,
        Connection::Lost(_) | Connection::LaunchFailed(_)
    );
    s.connection = Connection::Connected;
    s.host.launching = false;
    s.host.stopping = false;
    s.input.start_allowed = true;
    dismiss(s, "connection");
    if was_lost {
        post(
            s,
            "connection",
            MessageKind::Success,
            "",
            strings::MSG_RECONNECTED,
            None,
        );
    }
    send(s, fx, Purpose::BrokerInfo, Request::BrokerInfo);
    match s.page {
        Page::Wheel | Page::Profiles => {
            load_profiles(s, fx);
            if s.page == Page::Profiles {
                send(
                    s,
                    fx,
                    Purpose::RecentApplications,
                    Request::RecentApplications,
                );
            }
        }
        Page::Diagnostics => fetch_diagnostics(s, fx),
        _ => {}
    }
}

/// Handles a transport failure. Reports each change of connection state once.
pub(super) fn connection_failed(s: &mut AppState, error: ClientError, fx: &mut Fx) {
    let next = match &error {
        ClientError::NotRunning => match &s.connection {
            _ if s.host.stopping => Connection::Stopped,
            Connection::LaunchFailed(f) => Connection::LaunchFailed(f.clone()),
            Connection::Connecting if s.host.launching => Connection::Connecting,
            Connection::Connected | Connection::Lost(_) => Connection::Lost(error.clone()),
            _ => Connection::Stopped,
        },
        ClientError::VersionMismatch {
            broker_major,
            broker_minor,
        } => Connection::VersionMismatch {
            major: *broker_major,
            minor: *broker_minor,
        },
        ClientError::ServerNotOwnedByUser => Connection::NotOwnedByUser,
        ClientError::Timeout | ClientError::Disconnected | ClientError::Protocol(_) => {
            match &s.connection {
                Connection::Lost(previous) => Connection::Lost(previous.clone()),
                _ => Connection::Lost(error.clone()),
            }
        }
        ClientError::Broker { .. } => return,
    };
    let changed = std::mem::discriminant(&next) != std::mem::discriminant(&s.connection);
    let was_connected = s.connection.is_connected();
    s.connection = next;
    if was_connected {
        teardown(s, fx);
    }
    if changed {
        match &s.connection {
            Connection::Lost(e) => {
                // Shown when the window is opened; while it is hidden the tray
                // tooltip and menu status line show the lost connection.
                let detail = strings::connection_lost_detail(e);
                post(
                    s,
                    "connection",
                    MessageKind::Error,
                    strings::STATUS_CONNECTION_LOST,
                    &detail,
                    None,
                )
            }
            Connection::VersionMismatch { major, minor } => post(
                s,
                "connection",
                MessageKind::Error,
                strings::STATUS_VERSION_MISMATCH,
                &strings::version_mismatch(*major, *minor),
                None,
            ),
            Connection::NotOwnedByUser => post(
                s,
                "connection",
                MessageKind::Error,
                strings::STATUS_NOT_OWNED,
                strings::STATUS_NOT_OWNED_DETAIL,
                None,
            ),
            Connection::Stopped => dismiss(s, "connection"),
            _ => {}
        }
    }
    if matches!(s.connection, Connection::Stopped) {
        s.host.stopping = false;
        if std::mem::take(&mut s.host.restart_after_stop) {
            launch_broker(s, fx);
        } else if s.host.auto_launch && !s.host.auto_launch_done {
            s.host.auto_launch_done = true;
            launch_broker(s, fx);
        }
    }
}

/// Everything that depended on the live connection ends.
pub(super) fn teardown(s: &mut AppState, fx: &mut Fx) {
    s.pending.clear();
    s.refresh_in_flight = None;
    s.workspace.set_loading = None;
    s.input.monitor = MonitorPhase::Stopped;
    s.input.poll_in_flight = None;
    s.diagnostics.snapshot_in_flight = None;
    s.diagnostics.events_in_flight = None;
    if std::mem::take(&mut s.diagnostics.events_stale) {
        s.diagnostics.events = None;
    }
    s.diagnostics.bundle_busy = false;
    s.diagnostics.bundle_snapshot = None;
    s.export_busy = false;
    s.after_save = None;
    s.confirm = None;
    let lost = strings::client_error(&ClientError::Disconnected).to_owned();
    if matches!(s.wheel_editor.save, SaveStatus::Saving(_)) {
        s.wheel_editor.save = SaveStatus::Failed(lost.clone());
    }
    if let Some(e) = &mut s.profile_editor
        && matches!(e.save, SaveStatus::Saving(_))
    {
        e.save = SaveStatus::Failed(lost.clone());
    }
    if let Some(flow) = &mut s.import
        && !matches!(flow.phase, ImportPhase::Preview)
    {
        flow.phase = ImportPhase::Preview;
        flow.error = Some(lost);
    }
    // The broker's lease ends the test anyway; still send the stop, it is harmless.
    force_stop(s, None, fx);
}

pub(super) fn launch_broker(s: &mut AppState, fx: &mut Fx) {
    if s.connection.is_connected() || s.host.launching {
        return;
    }
    s.host.launching = true;
    s.connection = Connection::Connecting;
    dismiss(s, "connection");
    dismiss(s, "launch");
    fx.push(Effect::LaunchBroker {
        soft_stop: s.preferences.enable_soft_stop,
    });
}

pub(super) fn stop_broker(s: &mut AppState, fx: &mut Fx) {
    if !s.connection.is_connected() {
        return;
    }
    force_stop(s, None, fx);
    s.host.stopping = true;
    fx.push(Effect::StopBroker);
}

pub(super) fn host_event(s: &mut AppState, event: HostEvent, fx: &mut Fx) {
    match event {
        HostEvent::BrokerStarted { started_by_us } => {
            s.host.launching = false;
            s.host.started_by_us = started_by_us;
            if !s.connection.is_connected() {
                s.connection = Connection::Connecting;
            }
            refresh_now(s, fx);
        }
        HostEvent::BrokerExited { .. } => {
            s.host.launching = false;
            s.host.started_by_us = false;
            connection_failed(s, ClientError::NotRunning, fx);
        }
        HostEvent::BrokerLaunchFailed(failure) => {
            s.host.launching = false;
            let was_connected = s.connection.is_connected();
            s.connection = Connection::LaunchFailed(failure);
            if was_connected {
                teardown(s, fx);
            }
            post(
                s,
                "launch",
                MessageKind::Error,
                strings::STATUS_LAUNCH_FAILED,
                strings::STATUS_LAUNCH_FAILED_DETAIL,
                Some(MessageAction::RetryLaunch),
            );
        }
        HostEvent::TrayUnavailable(detail) => post(
            s,
            "tray",
            MessageKind::Warning,
            strings::MSG_TRAY_UNAVAILABLE_TITLE,
            &strings::tray_unavailable(&detail),
            None,
        ),
        HostEvent::BrokerStopForced => post(
            s,
            "broker-stop",
            MessageKind::Warning,
            "",
            strings::MSG_BROKER_STOP_FORCED,
            None,
        ),
        HostEvent::BrokerStopFailed(detail) => {
            s.host.stopping = false;
            s.host.restart_after_stop = false;
            post(
                s,
                "broker-stop",
                MessageKind::Error,
                strings::MSG_BROKER_STOP_FAILED_TITLE,
                &strings::broker_stop_failed(&detail),
                None,
            );
        }
    }
}
