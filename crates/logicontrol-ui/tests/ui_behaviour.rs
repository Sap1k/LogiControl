// SPDX-License-Identifier: GPL-3.0-or-later

//! Component tests on Slint's headless testing backend
//! (`i_slint_backend_testing::init_no_event_loop`, one backend per test
//! thread). No window is opened, nothing is rendered, no hardware is used.
//! The window runs the real state machine against the in-memory broker of
//! each scenario, with requests executed synchronously on the test thread.

use std::cell::RefCell;
use std::rc::Rc;

use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use logicontrol_protocol::model::ForceTestDirection;
use logicontrol_ui::app::App;
use logicontrol_ui::fake::{FakeBroker, demo};
use logicontrol_ui::prefs::ThemeMode;
use logicontrol_ui::reduce::UiEvent;
use logicontrol_ui::scenario::{self, Execution, Scenario};
use logicontrol_ui::{
    AppState, ForceDirection, InputTestState, MainWindow, Page, ProfilesState, TuningActions,
    WheelState, strings,
};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, SharedString};

type Running = (App, FakeBroker);

/// Tall by default: elements outside the visible area of a ScrollView are not
/// instantiated or visited by the headless search API.
fn window(scenario: Scenario, page: Page) -> (MainWindow, Running) {
    window_sized(scenario, page, 2400.0)
}

fn window_sized(scenario: Scenario, page: Page, height: f32) -> (MainWindow, Running) {
    i_slint_backend_testing::init_no_event_loop();
    let ui = MainWindow::new().expect("create window");
    let running = scenario::launch(
        &ui,
        scenario,
        logicontrol_ui::present::page_from(page),
        ThemeMode::Light,
        Execution::Inline,
    )
    .expect("launch");
    ui.window().set_size(LogicalSize::new(1120.0, height));
    ui.show().expect("show");
    settle();
    (ui, running)
}

fn settle() {
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(50));
    slint::platform::update_timers_and_animations();
}

/// Nested `if`/`for` elements are instantiated lazily, when layout or
/// rendering first visits them. The testing backend does not render, so
/// evaluate every element's geometry until no new elements appear.
fn realize(ui: &MainWindow) {
    let mut count = 0;
    for _ in 0..8 {
        let all = i_slint_backend_testing::ElementQuery::from_root(ui)
            .match_descendants()
            .find_all();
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

fn find(ui: &MainWindow, label: &str, role: AccessibleRole) -> ElementHandle {
    realize(ui);
    ElementHandle::find_by_accessible_label(ui, label)
        .find(|e| e.accessible_role() == Some(role))
        .unwrap_or_else(|| panic!("no {role:?} labelled {label:?}"))
}

fn center(e: &ElementHandle) -> LogicalPosition {
    let p = e.absolute_position();
    let s = e.size();
    LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0)
}

fn click(ui: &MainWindow, at: LogicalPosition) {
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: at,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: at,
        button: PointerEventButton::Left,
    });
}

// ---- Verification 1: scroll-wheel behaviour of the stock Slider ---------------

#[test]
fn mouse_wheel_over_slider_scrolls_page_and_keeps_value() {
    // 1000 px tall: the range slider is on screen and the page still scrolls.
    let height = 1000.0;
    let (ui, _running) = window_sized(Scenario::Ready, Page::Wheel, height);
    let edits = Rc::new(RefCell::new(0));
    {
        let edits = edits.clone();
        ui.global::<TuningActions>()
            .on_value_changed(move |_, _, _| *edits.borrow_mut() += 1);
    }
    let slider = find(&ui, "Steering range", AccessibleRole::Slider);
    let value_before = slider.accessible_value();
    assert!(value_before.is_some());
    let y_before = slider.absolute_position().y;
    assert!(
        y_before + slider.size().height < height,
        "slider must be on screen for the test: y={y_before}"
    );

    for _ in 0..3 {
        ui.window().dispatch_event(WindowEvent::PointerMoved {
            position: center(&slider),
        });
        slider.scroll(0.0, -120.0);
        settle();
    }

    assert_eq!(
        slider.accessible_value(),
        value_before,
        "wheel changed the slider"
    );
    assert_eq!(*edits.borrow(), 0, "wheel emitted an edit");
    assert!(
        slider.absolute_position().y < y_before,
        "page did not scroll: {} -> {}",
        y_before,
        slider.absolute_position().y
    );
}

#[test]
fn keyboard_still_adjusts_the_slider() {
    let (ui, _running) = window(Scenario::Ready, Page::Wheel);
    let edits = Rc::new(RefCell::new(Vec::new()));
    {
        let edits = edits.clone();
        ui.global::<TuningActions>()
            .on_value_changed(move |_, field, value| edits.borrow_mut().push((field, value)));
    }
    let slider = find(&ui, "Overall strength", AccessibleRole::Slider);
    slider.invoke_accessible_increment_action();
    settle();
    let edits = edits.borrow();
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].1, 86, "85% + one step");
}

// ---- Hold-to-run button ------------------------------------------------------------

struct Holds {
    events: Rc<RefCell<Vec<(ForceDirection, bool)>>>,
}

fn record_holds(ui: &MainWindow) -> Holds {
    let events = Rc::new(RefCell::new(Vec::new()));
    let sink = events.clone();
    ui.global::<InputTestState>()
        .on_force_test_pressed(move |direction, pressed| {
            sink.borrow_mut().push((direction, pressed))
        });
    Holds { events }
}

impl Holds {
    fn take(&self) -> Vec<bool> {
        self.events.borrow_mut().drain(..).map(|(_, p)| p).collect()
    }
}

fn hold_left(ui: &MainWindow) -> ElementHandle {
    find(ui, "Hold to move left", AccessibleRole::Button)
}

fn press(ui: &MainWindow, at: LogicalPosition) {
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: at });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: at,
        button: PointerEventButton::Left,
    });
    settle();
}

#[test]
fn hold_button_reports_press_and_pointer_release() {
    let (ui, _running) = window(Scenario::DrivingForcePro, Page::InputTest);
    let holds = record_holds(&ui);
    let button = hold_left(&ui);
    let at = center(&button);
    press(&ui, at);
    assert_eq!(holds.take(), vec![true]);
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: at,
        button: PointerEventButton::Left,
    });
    settle();
    assert_eq!(holds.take(), vec![false]);
    assert!(holds.events.borrow().is_empty());
}

#[test]
fn hold_button_direction_is_reported() {
    let (ui, _running) = window(Scenario::DrivingForcePro, Page::InputTest);
    let holds = record_holds(&ui);
    let right = find(&ui, "Hold to move right", AccessibleRole::Button);
    press(&ui, center(&right));
    assert_eq!(
        holds.events.borrow().as_slice(),
        &[(ForceDirection::Right, true)]
    );
}

#[test]
fn hold_button_releases_when_pointer_leaves_the_button() {
    let (ui, _running) = window(Scenario::DrivingForcePro, Page::InputTest);
    let holds = record_holds(&ui);
    let button = hold_left(&ui);
    press(&ui, center(&button));
    let p = button.absolute_position();
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(p.x - 40.0, p.y - 40.0),
    });
    settle();
    assert_eq!(holds.take(), vec![true, false]);
}

#[test]
fn hold_button_releases_when_pointer_leaves_the_window() {
    let (ui, _running) = window(Scenario::DrivingForcePro, Page::InputTest);
    let holds = record_holds(&ui);
    press(&ui, center(&hold_left(&ui)));
    ui.window().dispatch_event(WindowEvent::PointerExited);
    settle();
    assert_eq!(holds.take(), vec![true, false]);
}

// ---- Verification 2: window deactivation reaches Slint as focus loss ---------------

#[test]
fn hold_button_releases_on_window_deactivation() {
    let (ui, _running) = window(Scenario::DrivingForcePro, Page::InputTest);
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    let holds = record_holds(&ui);
    press(&ui, center(&hold_left(&ui)));
    ui.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(false));
    settle();
    assert_eq!(holds.take(), vec![true, false]);
}

#[test]
fn hold_button_follows_space_key_and_ignores_auto_repeat() {
    let (ui, _running) = window(Scenario::DrivingForcePro, Page::InputTest);
    let holds = record_holds(&ui);
    let button = hold_left(&ui);
    let at = center(&button);
    // A click gives the button keyboard focus.
    press(&ui, at);
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: at,
        button: PointerEventButton::Left,
    });
    settle();
    assert_eq!(holds.take(), vec![true, false]);

    let space = SharedString::from(" ");
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: space.clone(),
    });
    ui.window().dispatch_event(WindowEvent::KeyPressRepeated {
        text: space.clone(),
    });
    ui.window().dispatch_event(WindowEvent::KeyPressRepeated {
        text: space.clone(),
    });
    settle();
    assert_eq!(holds.take(), vec![true], "auto-repeat must not re-press");
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: space });
    settle();
    assert_eq!(holds.take(), vec![false]);
}

#[test]
fn hold_button_releases_on_escape_and_tab() {
    let (ui, _running) = window(Scenario::DrivingForcePro, Page::InputTest);
    let holds = record_holds(&ui);
    press(&ui, center(&hold_left(&ui)));
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    settle();
    assert_eq!(holds.take(), vec![true, false]);

    // Space down again (focus is still on the button), then Tab away.
    let space = SharedString::from(" ");
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: space });
    settle();
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Tab.into(),
    });
    settle();
    assert_eq!(holds.take(), vec![true, false]);
}

/// A window without the state machine, with the force test enabled, for
/// tests that write the hold buttons' Rust-owned properties directly (the
/// app would immediately write its own values back).
fn bare_input_window() -> MainWindow {
    i_slint_backend_testing::init_no_event_loop();
    let ui = MainWindow::new().expect("create window");
    logicontrol_ui::install_helpers(&ui);
    ui.global::<AppState>().set_current_page(Page::InputTest);
    let page = ui.global::<InputTestState>();
    page.set_content_state(logicontrol_ui::ContentState::Ready);
    page.set_force_test_enabled(true);
    ui.window().set_size(LogicalSize::new(1120.0, 2400.0));
    ui.show().expect("show");
    settle();
    ui
}

#[test]
fn hold_button_releases_when_rust_forces_it() {
    let ui = bare_input_window();
    let holds = record_holds(&ui);
    press(&ui, center(&hold_left(&ui)));
    let page = ui.global::<InputTestState>();
    page.set_force_release_epoch(page.get_force_release_epoch() + 1);
    settle();
    assert_eq!(holds.take(), vec![true, false]);
}

#[test]
fn hold_button_releases_when_disabled() {
    let ui = bare_input_window();
    let holds = record_holds(&ui);
    press(&ui, center(&hold_left(&ui)));
    ui.global::<InputTestState>().set_force_test_enabled(false);
    settle();
    assert_eq!(holds.take(), vec![true, false]);
}

#[test]
fn disabled_hold_button_never_presses() {
    // Ready: a game holds force feedback, so the test is disabled.
    let (ui, _running) = window(Scenario::Ready, Page::InputTest);
    let holds = record_holds(&ui);
    let button = hold_left(&ui);
    assert_eq!(button.accessible_enabled(), Some(false));
    assert_eq!(
        ui.global::<InputTestState>()
            .get_force_test_disabled_reason()
            .as_str(),
        strings::FORCE_DISABLED_GAME
    );
    press(&ui, center(&button));
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: " ".into() });
    settle();
    assert!(holds.take().is_empty());
}

// ---- Verification 7: @tr without bundled translations ---------------------------

#[test]
fn tr_without_translations_returns_source_text_with_arguments() {
    let (ui, _running) = window(Scenario::Ready, Page::InputTest);
    realize(&ui);
    // @tr("Overview") on the navigation rail.
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Overview")
            .next()
            .is_some()
    );
    // @tr("Button {} pressed", 3) in the button grid (the simulated wheel
    // holds buttons 3 and 9 at first).
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Button 3 pressed")
            .next()
            .is_some()
    );
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Button 4")
            .next()
            .is_some()
    );
}

// ---- Pages, states and the interface ----------------------------------------------

#[test]
fn every_page_builds_in_every_scenario() {
    let pages = [
        Page::Overview,
        Page::Wheel,
        Page::Profiles,
        Page::InputTest,
        Page::Diagnostics,
        Page::Settings,
    ];
    i_slint_backend_testing::init_no_event_loop();
    for scenario in Scenario::ALL {
        for page in pages {
            let ui = MainWindow::new().expect("create window");
            let _running = scenario::launch(
                &ui,
                scenario,
                logicontrol_ui::present::page_from(page),
                ThemeMode::Dark,
                Execution::Inline,
            )
            .expect("launch");
            assert_eq!(ui.global::<AppState>().get_current_page(), page);
            ui.window().set_size(LogicalSize::new(820.0, 560.0));
            ui.show().expect("show");
            settle();
            // The emergency stop is reachable on every page and state.
            let estop = ElementHandle::find_by_accessible_label(&ui, "Emergency stop")
                .chain(ElementHandle::find_by_accessible_label(
                    &ui,
                    "Reset Emergency Stop",
                ))
                .next();
            assert!(
                estop.is_some(),
                "{scenario:?} {page:?}: no emergency stop control"
            );
            ui.hide().expect("hide");
        }
    }
}

#[test]
fn driving_force_pro_range_is_a_two_option_segmented_control() {
    let (ui, _running) = window(Scenario::DrivingForcePro, Page::Wheel);
    let edits = Rc::new(RefCell::new(Vec::new()));
    {
        let edits = edits.clone();
        ui.global::<TuningActions>()
            .on_value_changed(move |_, field, value| edits.borrow_mut().push((field, value)));
    }
    realize(&ui);
    let options: Vec<_> = ElementHandle::find_by_accessible_label(&ui, "Steering range")
        .filter(|e| e.accessible_role() == Some(AccessibleRole::TabList))
        .collect();
    assert_eq!(options.len(), 1, "one segmented range control");
    assert!(
        !ElementHandle::find_by_accessible_label(&ui, "Steering range")
            .any(|e| e.accessible_role() == Some(AccessibleRole::Slider)),
        "no continuous range slider for the Driving Force Pro"
    );
    let nine_hundred = find(&ui, "900°", AccessibleRole::Tab);
    assert_eq!(nine_hundred.accessible_checked(), Some(false));
    nine_hundred.invoke_accessible_default_action();
    settle();
    assert_eq!(edits.borrow().len(), 1);
    assert_eq!(edits.borrow()[0].1, 900);
}

#[test]
fn typed_range_is_parsed_and_snapped_in_rust() {
    let (ui, _running) = window(Scenario::Ready, Page::Wheel);
    let edits = Rc::new(RefCell::new(Vec::new()));
    {
        let edits = edits.clone();
        ui.global::<TuningActions>()
            .on_value_changed(move |_, _, value| edits.borrow_mut().push(value));
    }
    let entry = find(&ui, "Steering range", AccessibleRole::TextInput);
    entry.set_accessible_value("455°");
    click(&ui, center(&entry));
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    settle();
    assert_eq!(edits.borrow().as_slice(), &[460]);
}

#[test]
fn wheel_rows_update_in_place() {
    let (ui, (app, fake)) = window(Scenario::Ready, Page::Wheel);
    let rows = app.models().wheels.vec_model();
    let before = slint::Model::row_count(&*rows);
    assert!(slint::Model::row_data(&*rows, 0).expect("row").active);
    // The wheel is unplugged; the next refresh updates its row in place.
    fake.disconnect_wheel(demo::DFGT_CONFIG);
    app.dispatch(UiEvent::RefreshRequested);
    settle();
    assert_eq!(
        slint::Model::row_count(&*rows),
        before,
        "list must not be rebuilt"
    );
    let row = slint::Model::row_data(&*rows, 0).expect("row");
    assert!(!row.connected && !row.active);
    // The model the UI shows is still the same Rc.
    let shown = ui.global::<WheelState>().get_wheels();
    assert_eq!(slint::Model::row_count(&shown), before);
    assert!(!slint::Model::row_data(&shown, 0).expect("row").connected);
}

#[test]
fn reset_emergency_stop_goes_through_confirmation() {
    let (ui, (_app, fake)) = window(Scenario::EmergencyStop, Page::Overview);
    let app = ui.global::<AppState>();
    assert!(app.get_emergency_stop_latched());
    find(&ui, "Reset Emergency Stop", AccessibleRole::Button).invoke_accessible_default_action();
    settle();
    assert!(app.get_confirm().open, "confirmation dialog opened");
    assert!(fake.emergency_stop_latched(), "not reset before confirming");
    assert!(app.get_emergency_stop_latched());
    // A stale token is ignored.
    app.invoke_confirm_accepted("confirm-0".into());
    settle();
    assert!(app.get_confirm().open);
    assert!(fake.emergency_stop_latched());
    app.invoke_confirm_accepted(app.get_confirm().token);
    settle();
    assert!(!app.get_confirm().open);
    assert!(!fake.emergency_stop_latched());
    assert!(!app.get_emergency_stop_latched());
}

// ---- Wiring to the state machine ----------------------------------------------------

#[test]
fn typing_a_too_long_name_shows_the_inline_error() {
    let (ui, _running) = window(Scenario::Ready, Page::Profiles);
    let entry = find(&ui, "Profile name", AccessibleRole::TextInput);
    click(&ui, center(&entry));
    settle();
    let p = ui.global::<ProfilesState>();
    assert_eq!(p.get_editor().name_error.as_str(), "");
    for _ in 0..130 {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: "x".into() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: "x".into() });
    }
    settle();
    let editor = p.get_editor();
    assert!(editor.name.chars().count() > 128, "{}", editor.name);
    assert_eq!(editor.name_error.as_str(), strings::NAME_TOO_LONG);
    assert!(!p.get_editor_status().can_save, "Save is blocked");
    realize(&ui);
    assert!(
        ElementHandle::find_by_accessible_label(&ui, strings::NAME_TOO_LONG)
            .next()
            .is_some(),
        "the inline error is on screen"
    );
}

#[test]
fn holding_and_releasing_drives_the_broker_force_test() {
    let (ui, (_app, fake)) = window(Scenario::DrivingForcePro, Page::InputTest);
    let button = hold_left(&ui);
    let at = center(&button);
    press(&ui, at);
    assert_eq!(fake.force_active(), Some(ForceTestDirection::Left));
    assert_eq!(
        ui.global::<InputTestState>()
            .get_force_status_text()
            .as_str(),
        strings::FORCE_HOLDING_LEFT
    );
    // Renewals while held (100 ms timer).
    for _ in 0..3 {
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(100));
        slint::platform::update_timers_and_animations();
    }
    assert!(
        fake.force_log().len() >= 3,
        "renewed: {}",
        fake.force_log().len()
    );
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: at,
        button: PointerEventButton::Left,
    });
    settle();
    assert_eq!(fake.force_active(), None);
    assert_eq!(
        fake.force_log().last().map(|r| r.direction),
        Some(ForceTestDirection::Stop)
    );
    assert_eq!(
        ui.global::<InputTestState>()
            .get_force_status_text()
            .as_str(),
        ""
    );
}

#[test]
fn navigating_away_while_holding_stops_the_test() {
    let (ui, (_app, fake)) = window(Scenario::DrivingForcePro, Page::InputTest);
    press(&ui, center(&hold_left(&ui)));
    assert_eq!(fake.force_active(), Some(ForceTestDirection::Left));
    ui.global::<AppState>().invoke_navigate(Page::Overview);
    settle();
    assert_eq!(fake.force_active(), None);
    assert_eq!(ui.global::<AppState>().get_current_page(), Page::Overview);
}

#[test]
fn unsaved_changes_prompt_offers_save_discard_and_cancel() {
    let (ui, _running) = window(Scenario::Ready, Page::Wheel);
    let slider = find(&ui, "Overall strength", AccessibleRole::Slider);
    slider.invoke_accessible_increment_action();
    settle();
    assert!(ui.global::<WheelState>().get_editor().dirty);
    let app = ui.global::<AppState>();
    app.invoke_navigate(Page::Overview);
    settle();
    let confirm = app.get_confirm();
    assert!(confirm.open);
    assert_eq!(confirm.alternate_label.as_str(), strings::DISCARD);
    assert_eq!(app.get_current_page(), Page::Wheel, "not left yet");
    find(&ui, strings::DISCARD, AccessibleRole::Button).invoke_accessible_default_action();
    settle();
    assert!(!app.get_confirm().open);
    assert_eq!(app.get_current_page(), Page::Overview);
}

// ---- Page entrance ----------------------------------------------------------

/// A page fades in when it is shown. 50 ms into the 250 ms entrance its
/// content is partly transparent; once the entrance is over it is opaque.
#[test]
fn a_page_fades_in_when_it_is_shown() {
    let (ui, _running) = window(Scenario::Ready, Page::Overview);
    let refresh = find(&ui, "Refresh", AccessibleRole::Button);
    let during = refresh.computed_opacity();
    assert!(
        during > 0.0 && during < 1.0,
        "the page should still be fading in, opacity {during}"
    );
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(400));
    slint::platform::update_timers_and_animations();
    assert_eq!(refresh.computed_opacity(), 1.0);
}
