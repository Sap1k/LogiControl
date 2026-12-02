// SPDX-License-Identifier: GPL-3.0-or-later

//! Lists that change under the user must not move the page's scroll position:
//! the Diagnostics page is scrolled to its recent-events card, the severity
//! filter is switched and the diagnostics poll runs, and the card stays where
//! it was on screen.
//!
//! Requests complete synchronously here (`Execution::Inline`), so the window
//! never shows the in-flight state; that the old rows stay while the new
//! filter loads is pinned by the reducer test
//! `changing_the_severity_filter_keeps_the_rows_until_the_new_page_arrives`.

mod common;

use common::headless::{click, launch, step, try_find};
use i_slint_backend_testing::AccessibleRole;
use logicontrol_ui::MainWindow;
use logicontrol_ui::prefs::ThemeMode;
use logicontrol_ui::scenario::Scenario;
use logicontrol_ui::ui::Page;
use slint::platform::WindowEvent;
use slint::{ComponentHandle, LogicalPosition};

const WIDTH: f32 = 1120.0;
const HEIGHT: f32 = 700.0;

#[test]
fn switching_the_event_filter_keeps_the_page_scrolled_to_the_events() {
    let (ui, _running) = launch(
        Scenario::Ready,
        Page::Diagnostics,
        ThemeMode::Light,
        WIDTH,
        HEIGHT,
    );
    step(500);

    // Start from the shortest list (errors only): the events card is the last
    // on the page, so scrolled to it the page is at its end, and a shorter
    // list would legitimately pull the view back. Growing lists must not.
    ui.global::<logicontrol_ui::ui::DiagnosticsState>()
        .invoke_severity_filter_changed(logicontrol_ui::ui::SeverityFilter::ErrorsOnly);
    step(500);

    // Scroll the page until the filter of the events card is on screen.
    let over_page = LogicalPosition::new(WIDTH - 200.0, HEIGHT / 2.0);
    let filter = |ui: &MainWindow| try_find(ui, "Severity filter", AccessibleRole::TabList);
    for _ in 0..40 {
        if filter(&ui).is_some_and(|f| f.absolute_position().y < HEIGHT * 0.4) {
            break;
        }
        ui.window().dispatch_event(WindowEvent::PointerScrolled {
            position: over_page,
            delta_x: 0.0,
            delta_y: -60.0,
        });
        step(50);
    }
    let y_before = filter(&ui)
        .expect("events card reachable")
        .absolute_position()
        .y;
    assert!(
        y_before > 0.0 && y_before < HEIGHT * 0.8,
        "page scrolled to the events: y={y_before}"
    );

    for option in ["Warnings and errors", "All"] {
        let segment = try_find(&ui, option, AccessibleRole::Tab).expect("filter option");
        click(&ui, &segment);
        step(50);
        step(500);
        let y = filter(&ui)
            .expect("events card still there")
            .absolute_position()
            .y;
        assert!(
            (y - y_before).abs() < 40.0,
            "switching to {option:?} moved the events card from {y_before} to {y}"
        );
    }

    // The periodic diagnostics poll (synchronised rows) keeps it too.
    step(10_000);
    let y = filter(&ui)
        .expect("events card still there")
        .absolute_position()
        .y;
    assert!((y - y_before).abs() < 40.0, "poll moved the card to {y}");
}
