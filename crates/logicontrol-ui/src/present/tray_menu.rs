// SPDX-License-Identifier: GPL-3.0-or-later

//! The notification-area icon and its menu.

use super::*;

/// The notification-area icon: tooltip and menu state.
pub fn tray(s: &AppState) -> TrayView {
    let (_, title, _, _) = status(s);
    let connected = s.connection.is_connected();
    let latched = connected
        && s.overview
            .as_ref()
            .is_some_and(|o| o.emergency_stop_latched);
    let profile = match (&s.overview, connected) {
        (Some(o), true) => strings::active_profile(
            o.active_profile_name
                .as_deref()
                .unwrap_or(strings::WHEEL_DEFAULT),
        ),
        _ => String::new(),
    };
    TrayView {
        tooltip: ss(strings::tray_tooltip(&title)),
        status_text: ss(&title),
        profile_text: ss(profile),
        broker_running: connected,
        can_start: !connected && !s.host.launching,
        can_stop: connected && !s.host.stopping,
        latched,
        can_reset: latched,
    }
}
