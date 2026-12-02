// SPDX-License-Identifier: GPL-3.0-or-later

//! The wheel icon is the vector steering wheel (Segoe Fluent Icons has no
//! steering wheel; its E804 glyph is a car), drawn at the size the call site
//! asks for.

mod common;

use common::headless::{Running, launch, realize, step};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use logicontrol_ui::MainWindow;
use logicontrol_ui::prefs::ThemeMode;
use logicontrol_ui::scenario::Scenario;
use logicontrol_ui::ui::Page;
use slint::LogicalSize;

fn window(scenario: Scenario, page: Page) -> (MainWindow, Running) {
    let window = launch(scenario, page, ThemeMode::Dark, 1120.0, 1600.0);
    step(500);
    window
}

fn wheel_icons(ui: &MainWindow) -> Vec<ElementHandle> {
    realize(ui);
    ElementQuery::from_root(ui)
        .match_descendants()
        .match_type_name("SteeringWheelIcon")
        .find_all()
}

#[test]
fn the_wheel_navigation_item_shows_a_steering_wheel() {
    let (ui, _running) = window(Scenario::Ready, Page::Overview);
    realize(&ui);
    let tab = ElementHandle::find_by_accessible_label(&ui, "Wheel")
        .find(|e| e.accessible_role() == Some(AccessibleRole::Tab))
        .expect("Wheel navigation item");
    let icon = tab
        .query_descendants()
        .match_type_name("SteeringWheelIcon")
        .find_first()
        .expect("the Wheel item draws the steering wheel");
    assert_eq!(icon.size(), LogicalSize::new(16.0, 16.0));
    // Centred in its 40 px icon column, which sits 8 px into the item.
    let offset = icon.absolute_position().x - tab.absolute_position().x;
    assert_eq!(offset, 8.0 + (40.0 - 16.0) / 2.0);
}

#[test]
fn every_wheel_icon_is_drawn_at_its_requested_size() {
    let (ui, _running) = window(Scenario::Ready, Page::Wheel);
    let sizes: Vec<f32> = wheel_icons(&ui).iter().map(|e| e.size().width).collect();
    // Navigation (16 px) and the wheel list (20 px).
    assert!(sizes.contains(&16.0), "{sizes:?}");
    assert!(sizes.contains(&20.0), "{sizes:?}");
    for icon in wheel_icons(&ui) {
        let s = icon.size();
        assert_eq!(s.width, s.height, "square");
    }
}

#[test]
fn the_no_wheel_empty_state_shows_a_large_steering_wheel() {
    let (ui, _running) = window(Scenario::NoWheel, Page::Wheel);
    let sizes: Vec<f32> = wheel_icons(&ui).iter().map(|e| e.size().width).collect();
    // The empty state's large icon.
    assert!(sizes.contains(&40.0), "{sizes:?}");
}
