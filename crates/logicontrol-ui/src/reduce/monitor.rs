// SPDX-License-Identifier: GPL-3.0-or-later

//! The input monitor of the Input Test page.

use super::*;

pub(super) fn apply_snapshot(s: &mut AppState, snapshot: InputSnapshot) {
    s.input.last_sequence = snapshot.sequence;
    input::observe(&mut s.input.observations, &snapshot.axes);
    s.input.button_count = input::button_count(s.input.button_count, &snapshot.pressed_buttons);
    s.input.snapshot = Some(snapshot);
}

pub(super) fn monitor_wanted(s: &AppState) -> bool {
    s.connection.is_connected()
        && s.page == Page::InputTest
        && s.window.visible
        && s.input.start_allowed
        && s.overview.as_ref().is_some_and(|o| o.device_ready)
        && s.selected_wheel().is_some_and(|w| w.is_ready)
}

pub(super) fn reconcile_input(s: &mut AppState, fx: &mut Fx) {
    let wanted = monitor_wanted(s);
    match s.input.monitor.clone() {
        MonitorPhase::Stopped if wanted => {
            s.input.observations.clear();
            s.input.snapshot = None;
            s.input.last_sequence = 0;
            s.input.button_count = 0;
            let id = send(s, fx, Purpose::StartMonitor, Request::StartInputMonitor);
            s.input.monitor = MonitorPhase::Starting(id);
        }
        MonitorPhase::Starting(id) if !wanted => {
            s.pending.remove(&id);
            stop_monitor(s, fx);
        }
        MonitorPhase::Running if !wanted => stop_monitor(s, fx),
        _ => {}
    }
    let poll = s.input.monitor == MonitorPhase::Running;
    if poll != s.input.poll_timer_on {
        s.input.poll_timer_on = poll;
        if poll {
            start_timer(fx, TimerId::InputPoll);
        } else {
            fx.push(Effect::StopTimer(TimerId::InputPoll));
        }
    }
}

pub(super) fn stop_monitor(s: &mut AppState, fx: &mut Fx) {
    if let Some(id) = s.input.poll_in_flight.take() {
        s.pending.remove(&id);
    }
    s.input.monitor = if s.connection.is_connected() {
        let id = send(s, fx, Purpose::StopMonitor, Request::StopInputMonitor);
        MonitorPhase::Stopping(id)
    } else {
        MonitorPhase::Stopped
    };
}
