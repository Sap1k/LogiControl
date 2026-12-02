// SPDX-License-Identifier: GPL-3.0-or-later

//! State changes that must animate in the real window, checked on Slint's
//! headless testing backend with mock time: the element's geometry is read
//! part-way through the motion duration and at its end.
//!
//! A still screenshot cannot show any of this; these tests are the only
//! automated evidence that the motion plays.

mod common;

use common::headless::{Running, click, find, launch, step};
use i_slint_backend_testing::{AccessibleRole, ElementHandle};
use logicontrol_ui::MainWindow;
use logicontrol_ui::prefs::ThemeMode;
use logicontrol_ui::scenario::Scenario;
use logicontrol_ui::ui::{AppState, Page, Theme};
use slint::ComponentHandle;

const NAV_WIDTH: f32 = 240.0;
const NAV_WIDTH_COMPACT: f32 = 64.0;

fn window(width: f32) -> (MainWindow, Running) {
    let window = launch(
        Scenario::Ready,
        Page::Overview,
        ThemeMode::Light,
        width,
        900.0,
    );
    step(50);
    window
}

fn rail_width(ui: &MainWindow) -> f32 {
    find(ui, "Navigation", AccessibleRole::TabList).size().width
}

#[test]
fn navigation_rail_collapse_and_expand_animate_the_width() {
    let (ui, _running) = window(1120.0);
    // No animation on start-up: the rail is already at its width.
    assert_eq!(rail_width(&ui), NAV_WIDTH);
    step(300);

    click(
        &ui,
        &find(&ui, "Collapse navigation", AccessibleRole::Button),
    );
    step(1);
    step(80);
    let middle = rail_width(&ui);
    assert!(
        middle > NAV_WIDTH_COMPACT && middle < NAV_WIDTH,
        "collapse is not animated: width {middle} half-way through"
    );
    step(300);
    assert_eq!(rail_width(&ui), NAV_WIDTH_COMPACT);
    assert!(ui.global::<AppState>().get_nav_collapsed());

    click(&ui, &find(&ui, "Expand navigation", AccessibleRole::Button));
    step(1);
    step(80);
    let middle = rail_width(&ui);
    assert!(
        middle > NAV_WIDTH_COMPACT && middle < NAV_WIDTH,
        "expand is not animated: width {middle} half-way through"
    );
    step(300);
    assert_eq!(rail_width(&ui), NAV_WIDTH);
}

#[test]
fn page_content_follows_the_rail_while_it_moves() {
    let (ui, _running) = window(1120.0);
    let title = || find(&ui, "Overview", AccessibleRole::Text);
    step(300);
    let offset = title().absolute_position().x - rail_width(&ui);

    click(
        &ui,
        &find(&ui, "Collapse navigation", AccessibleRole::Button),
    );
    step(1);
    step(80);
    // The page title keeps its distance from the rail's edge at every frame.
    let rail = rail_width(&ui);
    assert!(rail > NAV_WIDTH_COMPACT && rail < NAV_WIDTH);
    let close = |a: f32, b: f32| (a - b).abs() < 0.5;
    assert!(close(title().absolute_position().x - rail, offset));
    step(300);
    assert!(close(
        title().absolute_position().x - NAV_WIDTH_COMPACT,
        offset
    ));
}

#[test]
fn reduced_motion_collapses_the_rail_at_once() {
    let (ui, _running) = window(1120.0);
    step(300);
    ui.global::<Theme>().set_reduce_motion(true);
    click(
        &ui,
        &find(&ui, "Collapse navigation", AccessibleRole::Button),
    );
    step(1);
    assert_eq!(rail_width(&ui), NAV_WIDTH_COMPACT);
}

#[test]
fn the_busy_bar_sweeps() {
    let (ui, _running) = window(1120.0);
    step(300);
    ui.global::<AppState>().set_busy(true);
    step(1);
    let bar = || {
        ElementHandle::find_by_accessible_label(&ui, "Working")
            .find(|e| e.accessible_role() == Some(AccessibleRole::ProgressIndicator))
            .expect("busy bar")
    };
    let start = bar().absolute_position().x;
    step(450);
    let middle = bar().absolute_position().x;
    assert!(
        (middle - start).abs() > 50.0,
        "the busy bar does not move: {start} -> {middle}"
    );
    ui.global::<AppState>().set_busy(false);
    step(1);
}
