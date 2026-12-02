// SPDX-License-Identifier: GPL-3.0-or-later

//! Helpers shared by the tests: the reducer and scenario helpers here (pure:
//! no Slint backend, no threads, no wall clock) and the headless Slint
//! helpers in [`headless`].

#![allow(dead_code)]

pub mod headless;

use logicontrol_protocol::control::ForceTestRequest;
use logicontrol_protocol::model::ForceTestDirection;
use logicontrol_ui::fake::{FakeBroker, demo};
use logicontrol_ui::harness::Harness;
use logicontrol_ui::reduce::{Effect, Request, SafetyRequest, TimerId, UiEvent};
use logicontrol_ui::state::{Connection, HoldDirection, Page};

/// The demo broker, started and connected.
pub fn demo_harness() -> Harness {
    let h = Harness::demo();
    assert_eq!(h.state.connection, Connection::Connected);
    h
}

pub fn harness_with(fake: FakeBroker) -> Harness {
    let mut h = Harness::new(fake);
    h.start();
    h
}

pub fn requests(fx: &[Effect]) -> Vec<Request> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Request { request, .. } => Some(request.clone()),
            _ => None,
        })
        .collect()
}

pub fn safety(fx: &[Effect]) -> Vec<SafetyRequest> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Safety { request, .. } => Some(*request),
            _ => None,
        })
        .collect()
}

pub fn force_requests(fx: &[Effect]) -> Vec<ForceTestRequest> {
    safety(fx)
        .into_iter()
        .filter_map(|r| match r {
            SafetyRequest::ForceTest(f) => Some(f),
            SafetyRequest::EmergencyStop => None,
        })
        .collect()
}

pub fn count_overview(fx: &[Effect]) -> usize {
    requests(fx)
        .iter()
        .filter(|r| matches!(r, Request::Overview { .. }))
        .count()
}

pub fn has_timer_start(fx: &[Effect], timer: TimerId) -> bool {
    fx.iter()
        .any(|e| matches!(e, Effect::StartTimer(t) if *t == timer))
}

pub fn has_timer_stop(fx: &[Effect], timer: TimerId) -> bool {
    fx.iter()
        .any(|e| matches!(e, Effect::StopTimer(t) if *t == timer))
}

pub fn go(h: &mut Harness, page: Page) -> Vec<Effect> {
    h.send(UiEvent::Navigate(page))
}

/// On the Input Test page with the Driving Force GT ready and no game.
pub fn input_page() -> Harness {
    let mut h = demo_harness();
    go(&mut h, Page::InputTest);
    h.advance(20);
    assert!(h.state.input.snapshot.is_some(), "monitor running");
    h
}

/// Presses a hold button; asserts the test started.
pub fn hold(h: &mut Harness, direction: HoldDirection) -> Vec<Effect> {
    let fx = h.send(UiEvent::ForceTestPressed(direction, true));
    assert!(h.state.force.held.is_some(), "hold started");
    fx
}

/// Asserts `fx` stopped a held test: a stop request, the renew timer
/// stopped, and the buttons forced back to released.
pub fn assert_stopped(h: &Harness, fx: &[Effect], epoch_before: i32) {
    assert!(h.state.force.held.is_none(), "held state cleared");
    let stops = force_requests(fx)
        .into_iter()
        .filter(|r| r.direction == ForceTestDirection::Stop)
        .count();
    assert_eq!(stops, 1, "one stop request: {fx:?}");
    assert!(has_timer_stop(fx, TimerId::ForceRenew));
    assert!(
        h.state.force.release_epoch != epoch_before,
        "release epoch bumped"
    );
}

pub const DFGT: logicontrol_common::ConfigurationId = demo::DFGT_CONFIG;
pub const G27: logicontrol_common::ConfigurationId = demo::G27_CONFIG;
pub const DFP: logicontrol_common::ConfigurationId = demo::DFP_CONFIG;
