// SPDX-License-Identifier: GPL-3.0-or-later

//! The real UI state machine against the real broker service, hosted
//! in-process by `logicontrol_service::testing` with the synthetic fake
//! wheel, a temp data directory and a unique IPC instance, over real named
//! pipes through `PipeControlClient`. No hardware, no production pipe names,
//! nothing outside the temp directory.

use logicontrol_client::{ControlApi, PipeControlClient};
use logicontrol_service::testing::TestBroker;
use logicontrol_ui::connection;
use logicontrol_ui::harness::Harness;
use logicontrol_ui::reduce::{PickKind, PickOutcome, UiEvent};
use logicontrol_ui::state::{Connection, Page, TuningTarget};

/// The broker with the synthetic Driving Force GT attached and ready.
fn start_broker() -> TestBroker {
    TestBroker::synthetic()
}

/// The reducer, started, with its requests run synchronously on the real
/// pipe clients built by the UI's own factories; host effects are recorded.
fn started(broker: &TestBroker) -> Harness<PipeControlClient> {
    let instance = Some(&broker.instance);
    let mut h = Harness::with_clients(
        connection::main_client(instance).unwrap(),
        connection::safety_client(instance).unwrap(),
    );
    h.start();
    h
}

fn accept(h: &mut Harness<PipeControlClient>) {
    let token = h.confirm_token().expect("confirmation");
    h.send(UiEvent::ConfirmAccepted(token));
}

#[test]
fn overview_shows_the_synthetic_wheel_ready_and_a_profile_saves() {
    let broker = start_broker();
    let mut d = started(&broker);
    assert_eq!(d.state.connection, Connection::Connected);
    let wheel = d.state.selected_wheel().expect("a selected wheel").clone();
    assert!(wheel.is_ready, "{wheel:?}");
    assert!(d.state.broker_info.as_ref().is_some_and(|i| i.fake_hid));

    // Create and save a profile through the editor.
    d.send(UiEvent::Navigate(Page::Profiles));
    assert!(d.state.profile_set().is_some(), "profile set loaded");
    d.send(UiEvent::NewProfile);
    d.send(UiEvent::BrowseExecutable);
    let token = d
        .last_pick(PickKind::Executable)
        .expect("executable picker requested");
    d.send(UiEvent::FilePicked {
        token,
        outcome: PickOutcome::Executable {
            path: r"C:\Games\Integration\integration.exe".into(),
            product_name: Some("Integration Rally".into()),
            publisher: Some("Example".into()),
        },
    });
    d.send(UiEvent::Save(TuningTarget::Profile));
    let editor = d.state.profile_editor.as_ref().expect("editor");
    assert!(editor.id.is_some(), "saved: {:?}", editor.save);

    // The broker stored it.
    let mut check = PipeControlClient::connect(Some(&broker.instance)).unwrap();
    let set = check.profiles(wheel.configuration_id).unwrap();
    assert!(
        set.profiles.iter().any(
            |p| p.name == "Integration Rally" && p.executable_path.ends_with("integration.exe")
        )
    );
}

#[test]
fn emergency_stop_and_confirmed_reset() {
    let broker = start_broker();
    let mut d = started(&broker);
    d.send(UiEvent::EmergencyStop);
    d.send(UiEvent::RefreshRequested);
    assert!(
        d.state
            .overview
            .as_ref()
            .is_some_and(|o| o.emergency_stop_latched),
        "latched"
    );
    d.send(UiEvent::ResetEmergencyStopRequested);
    assert!(d.state.confirm.is_some(), "reset needs a confirmation");
    accept(&mut d);
    d.send(UiEvent::RefreshRequested);
    assert!(
        d.state
            .overview
            .as_ref()
            .is_some_and(|o| !o.emergency_stop_latched),
        "reset"
    );
}
