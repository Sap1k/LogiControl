// SPDX-License-Identifier: GPL-3.0-or-later

//! Helpers for the headless Slint tests: the testing backend with mock time,
//! a window running a demo scenario, element search and pointer and key
//! input. No real window, no event loop, no wall clock.

use std::cell::Cell;
use std::time::Duration;

use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use logicontrol_ui::MainWindow;
use logicontrol_ui::app::App;
use logicontrol_ui::fake::FakeBroker;
use logicontrol_ui::prefs::ThemeMode;
use logicontrol_ui::scenario::{self, Execution, Scenario};
use logicontrol_ui::ui::Page;
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, SharedString};

/// What keeps a launched scenario running: the app and its simulated broker.
pub type Running = (App, FakeBroker);

/// Installs the testing backend (mock time, no event loop) once per thread.
pub fn init() {
    thread_local!(static DONE: Cell<bool> = const { Cell::new(false) });
    if !DONE.with(|done| done.replace(true)) {
        i_slint_backend_testing::init_no_event_loop();
    }
}

/// A shown `width` × `height` window running `scenario` on `page` with
/// requests executed inline. No time has passed yet: follow with [`step`].
pub fn launch(
    scenario: Scenario,
    page: Page,
    theme: ThemeMode,
    width: f32,
    height: f32,
) -> (MainWindow, Running) {
    init();
    let ui = MainWindow::new().expect("create window");
    let running =
        scenario::launch(&ui, scenario, page.into(), theme, Execution::Inline).expect("launch");
    ui.window().set_size(LogicalSize::new(width, height));
    ui.show().expect("show");
    (ui, running)
}

/// Advances the mock clock by `milliseconds` and runs timers and animations.
pub fn step(milliseconds: u64) {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(milliseconds));
    slint::platform::update_timers_and_animations();
}

/// Nested `if`/`for` elements are instantiated lazily, when layout or
/// rendering first visits them. The testing backend does not render, so
/// this evaluates every element's geometry until no new elements appear.
pub fn realize(ui: &MainWindow) {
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

/// The element with accessible `label` and `role`, if there is one.
pub fn try_find(ui: &MainWindow, label: &str, role: AccessibleRole) -> Option<ElementHandle> {
    realize(ui);
    ElementHandle::find_by_accessible_label(ui, label).find(|e| e.accessible_role() == Some(role))
}

/// The element with accessible `label` and `role`; panics without one.
pub fn find(ui: &MainWindow, label: &str, role: AccessibleRole) -> ElementHandle {
    try_find(ui, label, role).unwrap_or_else(|| panic!("no {role:?} labelled {label:?}"))
}

/// The centre of `e` in window coordinates.
pub fn centre(e: &ElementHandle) -> LogicalPosition {
    let p = e.absolute_position();
    let s = e.size();
    LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0)
}

/// Moves the pointer to `at` and lets 16 ms pass.
pub fn hover(ui: &MainWindow, at: LogicalPosition) {
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: at });
    step(16);
}

/// A click as a mouse makes it: [`hover`] at `at`, [`click_at`] there and
/// let 16 ms pass.
pub fn mouse_click(ui: &MainWindow, at: LogicalPosition) {
    hover(ui, at);
    click_at(ui, at);
    step(16);
}

/// Presses and releases the left button at `at`, without moving the
/// pointer there first; no time passes.
pub fn click_at(ui: &MainWindow, at: LogicalPosition) {
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: at,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: at,
        button: PointerEventButton::Left,
    });
}

/// [`click_at`] the centre of `e`.
pub fn click(ui: &MainWindow, e: &ElementHandle) {
    click_at(ui, centre(e));
}

/// Presses and releases `key`, then lets 16 ms pass.
pub fn key(ui: &MainWindow, key: Key) {
    let text: SharedString = key.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
    step(16);
}
