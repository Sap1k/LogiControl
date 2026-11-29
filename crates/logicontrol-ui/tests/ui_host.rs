// SPDX-License-Identifier: GPL-3.0-or-later

//! Headless UI tests for the E3 wiring: window deactivation through the real
//! window-event path, the provider card in each state, the Settings
//! additions and the soft-stop note. Slint testing backend, in-memory
//! broker, no window, no hardware, no registry.

use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use logicontrol_ui::app::App;
use logicontrol_ui::fake::FakeBroker;
use logicontrol_ui::host::window::{WindowTracker, handle_event};
use logicontrol_ui::prefs::ThemeMode;
use logicontrol_ui::reduce::UiEvent;
use logicontrol_ui::scenario::{self, Execution, Scenario};
use logicontrol_ui::state::HoldDirection;
use logicontrol_ui::{MainWindow, Page, ProviderState, ProviderStatus, strings};
use slint::winit_030::winit::event::WindowEvent;
use slint::{ComponentHandle, LogicalSize};

fn window(scenario: Scenario, page: Page) -> (MainWindow, (App, FakeBroker)) {
    thread_local!(static INIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if !INIT.with(|i| i.replace(true)) {
        i_slint_backend_testing::init_no_event_loop();
    }
    let ui = MainWindow::new().expect("create window");
    let running = scenario::launch(
        &ui,
        scenario,
        logicontrol_ui::present::page_from(page),
        ThemeMode::Light,
        Execution::Inline,
    )
    .expect("launch");
    ui.window().set_size(LogicalSize::new(1120.0, 2400.0));
    ui.show().expect("show");
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(50));
    slint::platform::update_timers_and_animations();
    (ui, running)
}

fn realize(ui: &MainWindow) {
    let mut count = 0;
    for _ in 0..8 {
        let all = ElementQuery::from_root(ui).match_descendants().find_all();
        for e in &all {
            let _ = e.absolute_position();
            let _ = e.size();
        }
        if all.len() == count {
            break;
        }
        count = all.len();
    }
}

fn has(ui: &MainWindow, label: &str, role: AccessibleRole) -> bool {
    realize(ui);
    ElementHandle::find_by_accessible_label(ui, label).any(|e| e.accessible_role() == Some(role))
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
