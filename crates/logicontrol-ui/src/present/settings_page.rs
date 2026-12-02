// SPDX-License-Identifier: GPL-3.0-or-later

//! The Settings page.

use super::*;

pub(super) fn settings(s: &AppState) -> SettingsView {
    let running = s.connection.is_connected();
    SettingsView {
        enable_soft_stop: s.preferences.enable_soft_stop,
        launch_at_sign_in: s.launch_at_sign_in.enabled,
        launch_at_sign_in_error: ss(s.launch_at_sign_in.error.as_deref().unwrap_or("")),
        broker_running: running,
        broker_detail: ss(if running {
            strings::BROKER_RUNNING_DETAIL
        } else {
            strings::BROKER_STOPPED_DETAIL
        }),
        stop_broker_on_exit_only_if_started: s.preferences.stop_broker_on_exit
            == prefs::StopBrokerOnExit::OnlyIfStarted,
        theme_mode: s.preferences.theme_mode.into(),
        version_text: ss(strings::version(env!("CARGO_PKG_VERSION"))),
        license_text: ss(strings::LICENSE),
        project_url: ss(strings::PROJECT_URL),
        issues_url: ss(strings::ISSUES_URL),
    }
}
