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

use std::time::Duration;

use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use logicontrol_ui::prefs::ThemeMode;
use logicontrol_ui::scenario::{self, Execution, Scenario};
use logicontrol_ui::{MainWindow, Page};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize};

const WIDTH: f32 = 1120.0;
const HEIGHT: f32 = 700.0;

fn step(milliseconds: u64) {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(milliseconds));
    slint::platform::update_timers_and_animations();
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

fn try_find(ui: &MainWindow, label: &str, role: AccessibleRole) -> Option<ElementHandle> {
    realize(ui);
    ElementHandle::find_by_accessible_label(ui, label).find(|e| e.accessible_role() == Some(role))
}

fn click(ui: &MainWindow, e: &ElementHandle) {
    let p = e.absolute_position();
    let s = e.size();
    let at = LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0);
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: at,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: at,
        button: PointerEventButton::Left,
    });
    step(50);
}

#[test]
fn switching_the_event_filter_keeps_the_page_scrolled_to_the_events() {
    i_slint_backend_testing::init_no_event_loop();
    let ui = MainWindow::new().expect("create window");
    let _running = scenario::launch(
        &ui,
        Scenario::Ready,
        logicontrol_ui::present::page_from(Page::Diagnostics),
        ThemeMode::Light,
        Execution::Inline,
    )
    .expect("launch");
    ui.window().set_size(LogicalSize::new(WIDTH, HEIGHT));
    ui.show().expect("show");
    step(500);

    // Start from the shortest list (errors only): the events card is the last
    // on the page, so scrolled to it the page is at its end, and a shorter
    // list would legitimately pull the view back. Growing lists must not.
    ui.global::<logicontrol_ui::DiagnosticsState>()
        .invoke_severity_filter_changed(logicontrol_ui::SeverityFilter::ErrorsOnly);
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
        y_before > 0.0 && y_before < HEIGHT * 0.75,
        "page scrolled to the events: y={y_before}"
    );

    for option in ["Warnings and errors", "All"] {
        let segment = try_find(&ui, option, AccessibleRole::Tab).expect("filter option");
        click(&ui, &segment);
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
