// SPDX-License-Identifier: GPL-3.0-or-later

//! Safety-critical force-test and Emergency Stop rules: enablement, the
//! identity echo, renewal, one test per stop trigger, and "no automatic
//! retry after a failure".

mod common;

use common::*;
use logicontrol_client::ClientError;
use logicontrol_common::DeviceId;
use logicontrol_protocol::ipc::{ErrorKind, ResultCode};
use logicontrol_protocol::model::{ForceTestDirection, WheelIdentityStatus, WheelModel};
use logicontrol_ui::fake::{Call, FakeBroker, demo};
use logicontrol_ui::harness::Harness;
use logicontrol_ui::present::present;
use logicontrol_ui::reduce::{Effect, Request, SafetyRequest, TimerId, UiEvent};
use logicontrol_ui::state::*;
use logicontrol_ui::strings;

use HoldDirection::{Left, Right};

fn epoch(h: &Harness) -> i32 {
    h.state.force.release_epoch
}

// ---- Enablement -------------------------------------------------------------------

#[test]
fn enabled_only_for_a_selected_ready_unique_wheel_without_game_or_latch() {
    let h = input_page();
    assert_eq!(h.state.force_block(), None);
    assert!(present(&h.state).input.force_test_enabled);

    let blocked = |setup: &dyn Fn(&FakeBroker), expected: ForceBlock, text: &str| {
        let mut h = input_page();
        setup(h.fake());
        h.advance(1000);
        assert_eq!(h.state.force_block(), Some(expected));
        let view = present(&h.state);
        assert!(!view.input.force_test_enabled);
        assert_eq!(view.input.force_test_disabled_reason.as_str(), text);
    };
    blocked(
        &|f| f.add_provider_session("Game", r"C:\g.exe"),
        ForceBlock::GameConnected,
        strings::FORCE_DISABLED_GAME,
    );
    blocked(
        &|f| f.latch_emergency_stop(),
        ForceBlock::EmergencyStop,
        strings::FORCE_DISABLED_ESTOP,
    );
    blocked(
        &|f| f.disconnect_wheel(DFGT),
        ForceBlock::NoWheel,
        strings::FORCE_DISABLED_NO_WHEEL,
    );
    blocked(
        &|f| {
            f.select_manual(DeviceId::new(3));
            f.set_identity(DFGT, WheelIdentityStatus::Conflicting);
        },
        ForceBlock::IdentityConflict,
        strings::FORCE_DISABLED_CONFLICT,
    );
    blocked(
        &|f| f.set_running(false),
        ForceBlock::NotConnected,
        strings::FORCE_DISABLED_BROKER,
    );
}

#[test]
fn a_press_while_disabled_sends_nothing_and_bounces_the_button() {
    let mut h = input_page();
    h.fake().add_provider_session("Game", r"C:\g.exe");
    h.advance(1000);
    let before = epoch(&h);
    let fx = h.send(UiEvent::ForceTestPressed(Left, true));
    assert!(safety(&fx).is_empty());
    assert!(h.state.force.held.is_none());
    assert_ne!(epoch(&h), before);
}

// ---- Start, identity echo, renewal ----------------------------------------------------

#[test]
fn press_starts_at_once_with_the_displayed_identity_and_renews_every_100_ms() {
    let mut h = input_page();
    let fx = hold(&mut h, Left);
    let start = force_requests(&fx);
    assert_eq!(start.len(), 1);
    let r = start[0];
    assert_eq!(r.direction, ForceTestDirection::Left);
    assert_eq!(
        (
            r.wheel_configuration_id,
            r.model,
            r.vendor_id,
            r.product_id,
            r.revision
        ),
        (DFGT, WheelModel::DrivingForceGT, 0x046D, 0xC29A, 0x1326)
    );
    assert_eq!(
        present(&h.state).input.force_target.as_str(),
        strings::force_target(r.model, r.vendor_id, r.product_id, r.revision),
        "the echo matches what is shown"
    );
    assert!(has_timer_start(&fx, TimerId::ForceRenew));
    assert_eq!(h.fake().force_active(), Some(ForceTestDirection::Left));
    let fx = h.advance(100);
    assert_eq!(force_requests(&fx).len(), 1, "renewed");
    let fx = h.advance(300);
    assert_eq!(force_requests(&fx).len(), 3);
    assert!(h.state.force.held.is_some());
}

#[test]
fn force_requests_use_the_safety_worker() {
    let mut h = input_page();
    let fx = hold(&mut h, Right);
    assert!(fx.iter().any(|e| matches!(e, Effect::Safety { .. })));
    assert!(
        !requests(&fx)
            .iter()
            .any(|r| matches!(r, Request::ResetEmergencyStop))
    );
}

// ---- One test per stop trigger ---------------------------------------------------------

#[test]
fn stops_on_release() {
    let mut h = input_page();
    hold(&mut h, Left);
    let e = epoch(&h);
    let fx = h.send(UiEvent::ForceTestPressed(Left, false));
    assert_stopped(&h, &fx, e);
    assert_eq!(h.fake().force_active(), None);
}

#[test]
fn release_of_the_other_button_is_ignored() {
    let mut h = input_page();
    hold(&mut h, Left);
    let fx = h.send(UiEvent::ForceTestPressed(Right, false));
    assert!(safety(&fx).is_empty());
    assert!(h.state.force.held.is_some());
}

#[test]
fn stops_on_any_error_reply_and_does_not_retry() {
    let mut h = input_page();
    hold(&mut h, Left);
    h.fake().fail_next(
        Call::SetForceTest,
        ClientError::Broker {
            code: ResultCode::Conflict,
            kind: ErrorKind::ProviderActive,
            field: None,
            message: String::new(),
        },
        1,
    );
    let e = epoch(&h);
    let fx = h.advance(100);
    assert_stopped(&h, &fx, e);
    assert_eq!(
        h.state.force.last_error.as_deref(),
        Some(strings::error_kind_text(ErrorKind::ProviderActive))
    );
    assert_eq!(
        present(&h.state).input.force_error.as_str(),
        strings::error_kind_text(ErrorKind::ProviderActive)
    );
    let fx = h.advance(1000);
    assert!(force_requests(&fx).is_empty(), "no automatic retry");
    assert!(h.state.force.held.is_none());
    // Pressing again is the only way to restart.
    hold(&mut h, Left);
    assert!(h.state.force.last_error.is_none());
}

#[test]
fn a_failed_start_is_not_retried() {
    let mut h = input_page();
    h.fake().fail_next(
        Call::SetForceTest,
        ClientError::Broker {
            code: ResultCode::InvalidArgument,
            kind: ErrorKind::ForceTestIdentityMismatch,
            field: Some("model".into()),
            message: String::new(),
        },
        1,
    );
    let fx = h.send(UiEvent::ForceTestPressed(Left, true));
    assert!(h.state.force.held.is_none());
    assert!(
        force_requests(&fx)
            .iter()
            .any(|r| r.direction == ForceTestDirection::Stop)
    );
    let fx = h.advance(500);
    assert!(force_requests(&fx).is_empty());
}

#[test]
fn direction_change_stops_then_starts_the_new_direction() {
    let mut h = input_page();
    hold(&mut h, Left);
    let e = epoch(&h);
    let fx = h.send(UiEvent::ForceTestPressed(Right, true));
    let dirs: Vec<_> = force_requests(&fx).iter().map(|r| r.direction).collect();
    assert_eq!(
        dirs,
        vec![ForceTestDirection::Stop, ForceTestDirection::Right]
    );
    assert_eq!(h.state.force.held.unwrap().direction, Right);
    assert_eq!(epoch(&h), e, "the newly pressed button is not released");
    assert_eq!(h.fake().force_active(), Some(ForceTestDirection::Right));
}

#[test]
fn stops_on_navigation_away() {
    let mut h = input_page();
    hold(&mut h, Left);
    let e = epoch(&h);
    let fx = go(&mut h, Page::Overview);
    assert_stopped(&h, &fx, e);
}

#[test]
fn stops_on_window_deactivation() {
    let mut h = input_page();
    hold(&mut h, Left);
    let e = epoch(&h);
    let fx = h.send(UiEvent::WindowActiveChanged(false));
    assert_stopped(&h, &fx, e);
    let fx = h.send(UiEvent::ForceTestPressed(Left, true));
    assert!(safety(&fx).is_empty(), "no new hold while inactive");
}

#[test]
fn stops_on_window_hide() {
    let mut h = input_page();
    hold(&mut h, Left);
    let e = epoch(&h);
    let fx = h.send(UiEvent::WindowVisibilityChanged(false));
    assert_stopped(&h, &fx, e);
}

#[test]
fn stops_on_window_close() {
    let mut h = input_page();
    hold(&mut h, Left);
    let e = epoch(&h);
    let fx = h.send(UiEvent::WindowCloseRequested);
    assert_stopped(&h, &fx, e);
    assert!(fx.contains(&Effect::HideWindow));
}

#[test]
fn stops_on_exit() {
    let mut h = input_page();
    hold(&mut h, Left);
    let e = epoch(&h);
    let fx = h.send(UiEvent::ExitRequested);
    assert_stopped(&h, &fx, e);
    assert!(requests(&fx).contains(&Request::StopInputMonitor));
    assert!(fx.iter().any(|e| matches!(e, Effect::Exit { .. })));
}

#[test]
fn stops_on_wheel_selection_change_by_the_user() {
    let mut h = input_page();
    hold(&mut h, Left);
    let e = epoch(&h);
    let fx = h.send(UiEvent::UseAutomaticSelection);
    assert_stopped(&h, &fx, e);
}

#[test]
fn stops_when_the_overview_shows_another_selected_wheel() {
    let fake = logicontrol_ui::scenario::Scenario::DrivingForcePro.broker();
    // Both wheels connected and ready; the DFP is selected manually.
    let mut h = harness_with(fake);
    h.fake().select_manual(DeviceId::new(5));
    go(&mut h, Page::InputTest);
    h.advance(20);
    hold(&mut h, Left);
    assert_eq!(h.state.force.held.unwrap().target.wheel, DFP);
    let e = epoch(&h);
    h.fake().select_manual(None);
    h.fake().disconnect_wheel(DFP);
    let fx = h.advance(1000);
    assert_stopped(&h, &fx, e);
}

#[test]
fn stops_on_emergency_stop() {
    let mut h = input_page();
    hold(&mut h, Left);
    let e = epoch(&h);
    let fx = h.send(UiEvent::EmergencyStop);
    assert_stopped(&h, &fx, e);
    assert!(safety(&fx).contains(&SafetyRequest::EmergencyStop));
    assert!(h.fake().emergency_stop_latched());
    assert!(h.state.overview.as_ref().unwrap().emergency_stop_latched);
}

#[test]
fn stops_on_disconnect() {
    let mut h = input_page();
    hold(&mut h, Left);
    let e = epoch(&h);
    h.fake().set_running(false);
    let fx = h.advance(100);
    assert_stopped(&h, &fx, e);
}

#[test]
fn stops_when_a_provider_session_appears() {
    let mut h = input_page();
    hold(&mut h, Left);
    let e = epoch(&h);
    h.fake().add_provider_session("Game", r"C:\g.exe");
    // The renewal is refused (ProviderActive) or the next refresh shows the
    // session; either way the hold ends.
    let fx = h.advance(1000);
    assert_stopped(&h, &fx, e);
    assert_eq!(h.state.force_block(), Some(ForceBlock::GameConnected));
}

#[test]
fn stops_when_the_overview_shows_a_provider_session() {
    let mut h = input_page();
    h.hold_safety = true;
    h.send(UiEvent::ForceTestPressed(Left, true));
    let e = epoch(&h);
    h.fake().add_provider_session("Game", r"C:\g.exe");
    let fx = h.send(UiEvent::RefreshRequested);
    assert_stopped(&h, &fx, e);
}

#[test]
fn stops_when_the_wheel_is_no_longer_ready() {
    let mut h = input_page();
    h.hold_safety = true;
    h.send(UiEvent::ForceTestPressed(Left, true));
    let e = epoch(&h);
    h.fake().disconnect_wheel(DFGT);
    let fx = h.send(UiEvent::RefreshRequested);
    assert_stopped(&h, &fx, e);
}

#[test]
fn stops_when_the_overview_shows_a_latch() {
    let mut h = input_page();
    h.hold_safety = true;
    h.send(UiEvent::ForceTestPressed(Left, true));
    let e = epoch(&h);
    h.fake().latch_emergency_stop();
    let fx = h.send(UiEvent::RefreshRequested);
    assert_stopped(&h, &fx, e);
}

#[test]
fn stops_when_a_renewal_is_answered_after_the_next_one_was_sent() {
    let mut h = input_page();
    h.hold_safety = true;
    h.send(UiEvent::ForceTestPressed(Left, true));
    h.advance(100); // renewal 1 sent while the start is unanswered
    let e = epoch(&h);
    let fx = h.release_safety();
    assert!(h.state.force.held.is_none(), "late answer stops the test");
    assert_eq!(
        h.state.force.last_error.as_deref(),
        Some(strings::FORCE_STOPPED_LATE)
    );
    assert_ne!(epoch(&h), e);
    assert!(has_timer_stop(&fx, TimerId::ForceRenew));
}

#[test]
fn stops_when_a_result_of_an_older_hold_arrives() {
    let mut h = input_page();
    h.hold_safety = true;
    h.send(UiEvent::ForceTestPressed(Left, true));
    h.send(UiEvent::ForceTestPressed(Left, false));
    h.send(UiEvent::ForceTestPressed(Left, true));
    let generation = h.state.force.generation;
    assert!(h.state.force.held.is_some());
    // The first hold's start is answered now (older generation).
    let held = h.held_safety();
    let Some(Effect::Safety { id, .. }) = held.first() else {
        panic!()
    };
    let id = *id;
    let fx = h.send(UiEvent::Completed {
        id,
        result: Ok(logicontrol_ui::reduce::Response::ForceTest(
            logicontrol_protocol::control::ForceTestLease { lease_ms: 350 },
        )),
    });
    assert!(h.state.force.held.is_none());
    assert_eq!(h.state.force.generation, generation);
    assert!(
        force_requests(&fx)
            .iter()
            .any(|r| r.direction == ForceTestDirection::Stop)
    );
}

#[test]
fn stops_when_renewals_go_unanswered() {
    let mut h = input_page();
    h.hold_safety = true;
    h.send(UiEvent::ForceTestPressed(Left, true));
    let e = epoch(&h);
    let fx = h.advance(300);
    assert!(h.state.force.held.is_none());
    assert_eq!(
        h.state.force.last_error.as_deref(),
        Some(strings::FORCE_STOPPED_NO_ANSWER)
    );
    assert_ne!(epoch(&h), e);
    assert!(has_timer_stop(&fx, TimerId::ForceRenew));
}

// ---- Emergency Stop ---------------------------------------------------------------------

#[test]
fn emergency_stop_is_sent_even_without_a_connection() {
    let fake = FakeBroker::demo();
    fake.set_running(false);
    let mut h = harness_with(fake);
    assert!(present(&h.state).app.emergency_stop_available);
    let fx = h.send(UiEvent::EmergencyStop);
    assert_eq!(safety(&fx), vec![SafetyRequest::EmergencyStop]);
    assert!(
        h.state.messages.iter().any(|m| m.key == "estop"),
        "the failure is reported"
    );
}

#[test]
fn emergency_stop_state_comes_from_the_overview() {
    let mut h = demo_harness();
    h.fake().latch_emergency_stop();
    h.advance(1000);
    let view = present(&h.state);
    assert!(view.app.emergency_stop_latched);
    assert_eq!(
        view.app.status_text.as_str(),
        strings::STATUS_EMERGENCY_STOP
    );
}

#[test]
fn reset_needs_an_explicit_confirmation() {
    let mut h = demo_harness();
    h.send(UiEvent::EmergencyStop);
    assert!(h.fake().emergency_stop_latched());
    let fx = h.send(UiEvent::ResetEmergencyStopRequested);
    assert!(
        requests(&fx).is_empty(),
        "the request only opens the dialog"
    );
    let token = h.confirm_token().unwrap();
    assert!(matches!(
        h.state.confirm.as_ref().unwrap().subject,
        ConfirmSubject::ResetEmergencyStop
    ));
    h.send(UiEvent::ConfirmCancelled(token));
    assert!(h.fake().emergency_stop_latched());
    h.send(UiEvent::ResetEmergencyStopRequested);
    let token = h.confirm_token().unwrap();
    let fx = h.send(UiEvent::ConfirmAccepted(token));
    assert!(requests(&fx).contains(&Request::ResetEmergencyStop));
    assert!(!h.fake().emergency_stop_latched());
    assert!(!h.state.overview.as_ref().unwrap().emergency_stop_latched);
}

#[test]
fn emergency_stop_preempts_queued_force_requests() {
    use logicontrol_ui::worker::Mailbox;
    let mut m = Mailbox::default();
    let renew = SafetyRequest::ForceTest(logicontrol_protocol::control::ForceTestRequest {
        wheel_configuration_id: demo::DFGT_CONFIG,
        direction: ForceTestDirection::Left,
        model: WheelModel::DrivingForceGT,
        vendor_id: 0x046D,
        product_id: 0xC29A,
        revision: 0x1326,
    });
    m.push(1, renew);
    assert_eq!(m.push(2, SafetyRequest::EmergencyStop), vec![1]);
    assert_eq!(m.pop(), Some((2, SafetyRequest::EmergencyStop)));
}
