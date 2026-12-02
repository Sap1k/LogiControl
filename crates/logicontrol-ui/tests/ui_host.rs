// SPDX-License-Identifier: GPL-3.0-or-later

//! Headless UI tests for the host wiring: window deactivation through the
//! real window-event path, the provider card in each state, the provider and
//! soft-stop settings and the soft-stop note. Slint testing backend,
//! in-memory broker, no window, no hardware, no registry.

mod common;

use common::headless::{Running, launch, realize, step, try_find};
use i_slint_backend_testing::{AccessibleRole, ElementQuery};
use logicontrol_ui::host::window::{WindowTracker, handle_event};
use logicontrol_ui::prefs::ThemeMode;
use logicontrol_ui::reduce::UiEvent;
use logicontrol_ui::scenario::Scenario;
use logicontrol_ui::state::HoldDirection;
use logicontrol_ui::ui::{Page, ProviderState, ProviderStatus};
use logicontrol_ui::{MainWindow, strings};
use slint::ComponentHandle;
use slint::winit_030::winit::event::WindowEvent;

fn window(scenario: Scenario, page: Page) -> (MainWindow, Running) {
    let window = launch(scenario, page, ThemeMode::Light, 1120.0, 2400.0);
    step(50);
    window
}

fn has(ui: &MainWindow, label: &str, role: AccessibleRole) -> bool {
    try_find(ui, label, role).is_some()
}

fn text_containing(ui: &MainWindow, needle: &str) -> bool {
    realize(ui);
    ElementQuery::from_root(ui)
        .match_descendants()
        .find_all()
        .iter()
        .any(|e| e.accessible_label().is_some_and(|l| l.contains(needle)))
}

#[test]
fn window_deactivation_stops_a_held_force_test_through_the_window_hook() {
    // A ready wheel and no game: the force test is allowed.
    let (ui, (app, _fake)) = window(Scenario::FirstRun, Page::InputTest);
    app.dispatch(UiEvent::ForceTestPressed(HoldDirection::Left, true));
    assert!(app.state().force.held.is_some(), "hold started");
    let epoch = app.state().force.release_epoch;

    let mut tracker = WindowTracker::default();
    let dispatch = app.dispatcher();
    handle_event(
        &dispatch,
        &mut tracker,
        ui.window(),
        &WindowEvent::Focused(false),
    );

    assert!(
        app.state().force.held.is_none(),
        "deactivation stops the test"
    );
    assert_ne!(app.state().force.release_epoch, epoch, "buttons released");
    assert!(!app.state().window.active);
}

#[test]
fn provider_card_shows_the_right_action_for_each_state() {
    let cases = [
        (
            Scenario::FirstRun,
            ProviderStatus::NotInstalled,
            Some("Install"),
        ),
        (
            Scenario::ProviderRepair,
            ProviderStatus::NeedsRepair,
            Some("Repair"),
        ),
        (
            Scenario::ProviderForeign,
            ProviderStatus::Foreign,
            Some("Replace"),
        ),
        (
            Scenario::ProviderUnknown,
            ProviderStatus::Unknown,
            Some("Retry"),
        ),
        (Scenario::Ready, ProviderStatus::Installed, None),
    ];
    for (scenario, status, button) in cases {
        let (ui, _running) = window(scenario, Page::Overview);
        let g = ui.global::<ProviderState>();
        assert_eq!(g.get_status(), status, "{scenario:?}");
        assert!(
            has(&ui, "Force-feedback provider", AccessibleRole::Groupbox),
            "{scenario:?}: card shown"
        );
        assert!(text_containing(&ui, g.get_title().as_str()), "{scenario:?}");
        for name in ["Install", "Repair", "Replace", "Retry"] {
            assert_eq!(
                has(&ui, name, AccessibleRole::Button),
                Some(name) == button,
                "{scenario:?}: button {name}"
            );
        }
    }
}

#[test]
fn install_button_opens_the_confirmation_and_declining_is_calm() {
    let (ui, (app, _fake)) = window(Scenario::SetupDeclined, Page::Overview);
    let message = app
        .state()
        .messages
        .iter()
        .find(|m| m.key == "setup")
        .map(|m| m.text.clone())
        .unwrap();
    assert!(message.contains("Nothing was changed"));
    assert!(text_containing(&ui, "Nothing was changed"));
}

#[test]
fn confirmation_keeps_detail_behind_what_will_change() {
    let (ui, _running) = window(Scenario::InstallConfirm, Page::Overview);
    assert!(has(&ui, "What will change", AccessibleRole::Button));
    assert!(!text_containing(&ui, "Saves the current entries first"));
    let (ui, _running) = window(Scenario::InstallConfirmDetails, Page::Overview);
    assert!(text_containing(&ui, "Saves the current entries first"));
}

#[test]
fn setup_details_dialog_shows_the_structured_result() {
    let (ui, (app, _fake)) = window(Scenario::SetupResult, Page::Overview);
    assert!(text_containing(&ui, "Force feedback is set up."));
    assert!(has(&ui, "Close", AccessibleRole::Button));
    assert!(text_containing(&ui, "Written, 22 entries"));
    // The raw tool messages are only in the collapsed technical log.
    assert!(!app.state().provider.log_expanded);
    assert!(has(&ui, "Technical log", AccessibleRole::Button));
}

#[test]
fn settings_offers_uninstall_and_the_soft_stop_switch() {
    let (ui, _running) = window(Scenario::Ready, Page::Settings);
    assert!(has(&ui, "Uninstall", AccessibleRole::Button));
    assert!(has(&ui, "Repair", AccessibleRole::Button));
    assert!(has(
        &ui,
        "Enable experimental soft stop",
        AccessibleRole::Switch
    ));
}

#[test]
fn soft_stop_note_appears_in_the_tuning_editor_while_off() {
    let (ui, (app, _fake)) = window(Scenario::Ready, Page::Wheel);
    assert!(text_containing(&ui, strings::SOFT_STOP_NOTE));
    // Profiles editor too.
    app.dispatch(UiEvent::Navigate(logicontrol_ui::state::Page::Profiles));
    assert!(text_containing(&ui, strings::SOFT_STOP_NOTE));
}
