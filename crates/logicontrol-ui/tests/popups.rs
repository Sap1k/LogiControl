// SPDX-License-Identifier: GPL-3.0-or-later

//! The overflow menu and the drop-down selector on the Profiles page, driven
//! with pointer and keyboard events on Slint's headless testing backend.
//! Popups are found through their parent element (the testing backend visits
//! open popups), so "gone" means the popup really closed.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use logicontrol_ui::prefs::ThemeMode;
use logicontrol_ui::scenario::{self, Execution, Scenario};
use logicontrol_ui::{MainWindow, Page, ProfilesState};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, Model, SharedString};

const WIDTH: f32 = 1120.0;
const HEIGHT: f32 = 2400.0;

fn window() -> (MainWindow, impl Sized) {
    i_slint_backend_testing::init_no_event_loop();
    let ui = MainWindow::new().expect("create window");
    let running = scenario::launch(
        &ui,
        Scenario::Ready,
        logicontrol_ui::present::page_from(Page::Profiles),
        ThemeMode::Dark,
        Execution::Inline,
    )
    .expect("launch");
    ui.window().set_size(LogicalSize::new(WIDTH, HEIGHT));
    ui.show().expect("show");
    step(500);
    (ui, running)
}

fn step(milliseconds: u64) {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(milliseconds));
    slint::platform::update_timers_and_animations();
}

/// Instantiates lazily created `if`/`for` elements by evaluating geometry.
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

fn find(ui: &MainWindow, label: &str, role: AccessibleRole) -> ElementHandle {
    try_find(ui, label, role).unwrap_or_else(|| panic!("no {role:?} labelled {label:?}"))
}

fn click_at(ui: &MainWindow, at: LogicalPosition) {
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: at });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: at,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: at,
        button: PointerEventButton::Left,
    });
    step(16);
}

fn click(ui: &MainWindow, e: &ElementHandle) {
    let p = e.absolute_position();
    let s = e.size();
    click_at(
        ui,
        LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0),
    );
}

fn key(ui: &MainWindow, key: Key) {
    let text: SharedString = key.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
    step(16);
}

/// Opens the first saved profile in the editor (the overflow menu is
/// disabled for a new, unsaved profile).
fn open_first_profile(ui: &MainWindow) {
    let key = ui
        .global::<ProfilesState>()
        .get_profiles()
        .row_data(0)
        .expect("the scenario has profiles")
        .key;
    ui.global::<ProfilesState>().invoke_select_profile(key);
    step(50);
}

const DUPLICATE: &str = "Duplicate to another game…";
const DELETE: &str = "Delete profile…";
/// Width of the overflow menu and the gap between an anchor and its popup
/// (components/flyout.slint).
const MENU_WIDTH: f32 = 240.0;
const POPUP_GAP: f32 = 4.0;

/// Window position of the overflow menu: right-aligned under its button.
fn menu_origin(button: &ElementHandle) -> LogicalPosition {
    let b = button.absolute_position();
    let s = button.size();
    LogicalPosition::new(b.x + s.width - MENU_WIDTH, b.y + s.height + POPUP_GAP)
}

/// Window position of a drop-down list: left-aligned under its control.
fn list_origin(control: &ElementHandle) -> LogicalPosition {
    let c = control.absolute_position();
    LogicalPosition::new(c.x, c.y + control.size().height + POPUP_GAP)
}

/// Clicks `item`, an element inside a popup shown at `origin`. The testing
/// backend reports positions inside a popup relative to the popup, so the
/// click only lands on `item` if the popup really is at `origin`.
fn click_in_popup(ui: &MainWindow, origin: LogicalPosition, item: &ElementHandle) {
    let p = item.absolute_position();
    let s = item.size();
    click_at(
        ui,
        LogicalPosition::new(
            origin.x + p.x + s.width / 2.0,
            origin.y + p.y + s.height / 2.0,
        ),
    );
}

#[test]
fn overflow_menu_opens_under_its_button_inside_the_window_and_closes_on_escape() {
    let (ui, _running) = window();
    open_first_profile(&ui);
    let button = find(&ui, "More actions", AccessibleRole::Button);
    assert!(try_find(&ui, DUPLICATE, AccessibleRole::Button).is_none());

    click(&ui, &button);
    assert_eq!(button.accessible_expanded(), Some(true));
    let duplicate = find(&ui, DUPLICATE, AccessibleRole::Button);
    let delete = find(&ui, DELETE, AccessibleRole::Button);
    // Inside a popup, positions are relative to the popup.
    for item in [&duplicate, &delete] {
        let p = item.absolute_position();
        let s = item.size();
        assert!(p.x >= 0.0 && p.x + s.width <= MENU_WIDTH, "row at {p:?}");
        assert!(s.height >= 32.0, "menu rows are at least 32 px tall: {s:?}");
    }
    assert!(delete.absolute_position().y > duplicate.absolute_position().y);
    // Where the menu is: a click at the position the Delete row has when the
    // menu is right-aligned under the button reaches that row.
    let deleted = Rc::new(RefCell::new(0));
    {
        let deleted = deleted.clone();
        ui.global::<ProfilesState>()
            .on_delete_profile(move || *deleted.borrow_mut() += 1);
    }
    click_in_popup(&ui, menu_origin(&button), &delete);
    assert_eq!(*deleted.borrow(), 1, "the menu is not under its button");
    assert!(try_find(&ui, DELETE, AccessibleRole::Button).is_none());

    click(&ui, &button);
    assert!(try_find(&ui, DUPLICATE, AccessibleRole::Button).is_some());
    key(&ui, Key::Escape);
    assert!(try_find(&ui, DUPLICATE, AccessibleRole::Button).is_none());
    assert_eq!(button.accessible_expanded(), Some(false));
}

#[test]
fn overflow_menu_works_from_the_keyboard_and_closes_on_selection() {
    let (ui, _running) = window();
    open_first_profile(&ui);
    let deleted = Rc::new(RefCell::new(0));
    let duplicated = Rc::new(RefCell::new(0));
    {
        let deleted = deleted.clone();
        ui.global::<ProfilesState>()
            .on_delete_profile(move || *deleted.borrow_mut() += 1);
        let duplicated = duplicated.clone();
        ui.global::<ProfilesState>()
            .on_duplicate_profile(move || *duplicated.borrow_mut() += 1);
    }

    click(&ui, &find(&ui, "More actions", AccessibleRole::Button));
    key(&ui, Key::DownArrow);
    key(&ui, Key::DownArrow);
    key(&ui, Key::Return);
    assert_eq!(*deleted.borrow(), 1);
    assert_eq!(*duplicated.borrow(), 0);
    assert!(try_find(&ui, DELETE, AccessibleRole::Button).is_none());

    // Pointer selection closes it too.
    let button = find(&ui, "More actions", AccessibleRole::Button);
    click(&ui, &button);
    click_in_popup(
        &ui,
        menu_origin(&button),
        &find(&ui, DUPLICATE, AccessibleRole::Button),
    );
    assert_eq!(*duplicated.borrow(), 1);
    assert!(try_find(&ui, DUPLICATE, AccessibleRole::Button).is_none());
}

#[test]
fn overflow_menu_closes_on_a_click_outside() {
    let (ui, _running) = window();
    open_first_profile(&ui);
    click(&ui, &find(&ui, "More actions", AccessibleRole::Button));
    assert!(try_find(&ui, DUPLICATE, AccessibleRole::Button).is_some());
    // An empty spot of the page, far from the menu.
    click_at(&ui, LogicalPosition::new(WIDTH - 40.0, HEIGHT - 40.0));
    assert!(try_find(&ui, DUPLICATE, AccessibleRole::Button).is_none());
}

/// Elements that draw a focus outline: the Fluent style's `FocusBorder` and
/// our own `focus-ring`.
fn focus_outlines(ui: &MainWindow) -> usize {
    realize(ui);
    ElementQuery::from_root(ui)
        .match_descendants()
        .match_predicate(|e| {
            e.type_name().is_some_and(|t| t == "FocusBorder")
                || e.id().is_some_and(|id| id.ends_with("focus-ring"))
        })
        .find_all()
        .len()
}

fn wheel_selector(ui: &MainWindow) -> ElementHandle {
    realize(ui);
    ElementQuery::from_root(ui)
        .match_descendants()
        .match_accessible_role(AccessibleRole::Combobox)
        .find_first()
        .expect("the Profiles page has a wheel selector")
}

#[test]
fn choosing_a_wheel_with_the_mouse_leaves_no_focus_outline() {
    let (ui, _running) = window();
    let names = ui.global::<ProfilesState>().get_wheel_names();
    assert!(names.row_count() >= 2, "the scenario has two wheels");
    let other = names.row_data(1).expect("second wheel");
    let chosen = Rc::new(RefCell::new(Vec::new()));
    {
        let chosen = chosen.clone();
        ui.global::<ProfilesState>()
            .on_wheel_selected(move |index| chosen.borrow_mut().push(index));
    }
    assert_eq!(focus_outlines(&ui), 0);

    let selector = wheel_selector(&ui);
    click(&ui, &selector);
    let option = find(&ui, other.as_str(), AccessibleRole::ListItem);
    click_in_popup(&ui, list_origin(&selector), &option);
    step(300);

    assert_eq!(
        focus_outlines(&ui),
        0,
        "a mouse selection must not leave a focus outline on the selector"
    );
    assert_eq!(*chosen.borrow(), vec![1]);
    assert!(
        try_find(&ui, other.as_str(), AccessibleRole::ListItem).is_none(),
        "the list closed"
    );
}

#[test]
fn keyboard_focus_on_the_wheel_selector_shows_its_focus_ring() {
    let (ui, _running) = window();
    let ring = |ui: &MainWindow| {
        realize(ui);
        ElementQuery::from_root(ui)
            .match_descendants()
            .match_predicate(|e| e.id().is_some_and(|id| id.ends_with("focus-ring")))
            .find_first()
            .is_some()
    };
    let mut tabs = 0;
    while !ring(&ui) && tabs < 60 {
        key(&ui, Key::Tab);
        tabs += 1;
    }
    assert!(ring(&ui), "Tab never reached the wheel selector");
}

#[test]
fn wheel_selector_works_from_the_keyboard_and_closes_on_escape() {
    let (ui, _running) = window();
    let chosen = Rc::new(RefCell::new(Vec::new()));
    {
        let chosen = chosen.clone();
        ui.global::<ProfilesState>()
            .on_wheel_selected(move |index| chosen.borrow_mut().push(index));
    }
    let current = ui.global::<ProfilesState>().get_wheel_index();
    let names = ui.global::<ProfilesState>().get_wheel_names();
    let selector = wheel_selector(&ui);

    click(&ui, &selector);
    assert_eq!(selector.accessible_expanded(), Some(true));
    key(&ui, Key::Escape);
    assert_eq!(selector.accessible_expanded(), Some(false));
    assert!(chosen.borrow().is_empty());

    click(&ui, &selector);
    let next = if current + 1 < names.row_count() as i32 {
        key(&ui, Key::DownArrow);
        current + 1
    } else {
        key(&ui, Key::UpArrow);
        current - 1
    };
    key(&ui, Key::Return);
    assert_eq!(*chosen.borrow(), vec![next]);
    assert_eq!(selector.accessible_expanded(), Some(false));
}
