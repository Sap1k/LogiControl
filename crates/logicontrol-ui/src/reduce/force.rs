// SPDX-License-Identifier: GPL-3.0-or-later

//! The force test and Emergency Stop.

use super::*;

pub(super) fn force_request(target: ForceTarget, direction: ForceTestDirection) -> SafetyRequest {
    SafetyRequest::ForceTest(ForceTestRequest {
        wheel_configuration_id: target.wheel,
        direction,
        model: target.model,
        vendor_id: target.vendor_id,
        product_id: target.product_id,
        revision: target.revision,
    })
}

/// Whether a held test may continue in the current state.
pub(super) fn force_allowed(s: &AppState, hold: &Hold) -> bool {
    s.force_block().is_none()
        && s.page == Page::InputTest
        && s.window.visible
        && s.window.active
        && s.selected_wheel().map(ForceTarget::of) == Some(hold.target)
}

pub(super) fn force_press(s: &mut AppState, direction: HoldDirection, fx: &mut Fx) {
    if let Some(h) = s.force.held {
        if h.direction == direction {
            return;
        }
        // Direction change: stop first, then start the new direction. The
        // release epoch is not bumped here: that would also release the
        // button that was just pressed.
        force_stop_inner(s, None, false, fx);
    }
    let target = s.selected_wheel().map(ForceTarget::of);
    let allowed = s.force_block().is_none()
        && s.page == Page::InputTest
        && s.window.visible
        && s.window.active;
    let Some(target) = target.filter(|_| allowed) else {
        // Not allowed: bounce the button back to released.
        s.force.release_epoch = s.force.release_epoch.wrapping_add(1);
        return;
    };
    s.force.generation += 1;
    s.force.last_error = None;
    s.force.held = Some(Hold {
        direction,
        target,
        last_sent: 0,
        last_acked: None,
    });
    let generation = s.force.generation;
    send_safety(
        s,
        fx,
        Purpose::ForceTest {
            generation,
            index: 0,
        },
        force_request(target, direction.wire()),
    );
    start_timer(fx, TimerId::ForceRenew);
}

pub(super) fn force_renew(s: &mut AppState, fx: &mut Fx) {
    let Some(hold) = s.force.held else {
        fx.push(Effect::StopTimer(TimerId::ForceRenew));
        return;
    };
    let acked = hold.last_acked.map_or(0, |a| a + 1);
    if hold.last_sent + 1 - acked >= MAX_UNACKED_RENEWALS {
        force_stop(s, Some(strings::FORCE_STOPPED_NO_ANSWER.to_owned()), fx);
        return;
    }
    let index = hold.last_sent + 1;
    if let Some(h) = &mut s.force.held {
        h.last_sent = index;
    }
    let generation = s.force.generation;
    send_safety(
        s,
        fx,
        Purpose::ForceTest { generation, index },
        force_request(hold.target, hold.direction.wire()),
    );
}

pub(super) fn force_result(
    s: &mut AppState,
    generation: u64,
    index: u32,
    r: Result<Response, ClientError>,
    fx: &mut Fx,
) {
    let Some(hold) = s.force.held else {
        return;
    };
    if generation != s.force.generation {
        // A result from an older hold arriving while a new one is held: the
        // UI can no longer vouch for the order of events, so stop.
        if r.is_ok() {
            force_stop(s, Some(strings::FORCE_STOPPED_LATE.to_owned()), fx);
        }
        return;
    }
    match r {
        Ok(_) if index < hold.last_sent => {
            // A newer renewal was already sent before this one was answered:
            // the round trip exceeded the renew interval.
            force_stop(s, Some(strings::FORCE_STOPPED_LATE.to_owned()), fx);
        }
        Ok(_) => {
            if let Some(h) = &mut s.force.held {
                h.last_acked = Some(index);
            }
        }
        Err(e) => {
            // No automatic retry: the user must press again.
            force_stop(s, Some(strings::client_error(&e).to_owned()), fx);
        }
    }
}

/// Stops a held test: sends `stop`, stops renewing and forces the buttons
/// back to released. Does nothing when no test is held.
pub(super) fn force_stop(s: &mut AppState, error: Option<String>, fx: &mut Fx) {
    force_stop_inner(s, error, true, fx);
}

pub(super) fn force_stop_inner(
    s: &mut AppState,
    error: Option<String>,
    release: bool,
    fx: &mut Fx,
) {
    let Some(hold) = s.force.held.take() else {
        return;
    };
    fx.push(Effect::StopTimer(TimerId::ForceRenew));
    if release {
        s.force.release_epoch = s.force.release_epoch.wrapping_add(1);
    }
    s.force.last_error = error;
    send_safety(
        s,
        fx,
        Purpose::ForceStop,
        force_request(hold.target, ForceTestDirection::Stop),
    );
}

pub(super) fn emergency_stop(s: &mut AppState, fx: &mut Fx) {
    force_stop(s, None, fx);
    // Always sent, even when the connection looks down: it is harmless.
    send_safety(s, fx, Purpose::EmergencyStop, SafetyRequest::EmergencyStop);
}
