// SPDX-License-Identifier: GPL-3.0-or-later

//! Interaction details of the custom controls, on Slint's headless testing
//! backend with mock time and a bare window (no scenario, so nothing else
//! changes the state under the test):
//!
//! * a click never leaves a focus outline; Tab shows one;
//! * a state change (hover, selection) never moves anything;
//! * dialogs fade out before they go, and Tab stays inside them;
//! * info bars grow in and collapse before they report the dismissal;
//! * icon-only buttons show a tooltip after a rest.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use logicontrol_ui::MainWindow;
use logicontrol_ui::ui::{AppState, ConfirmRequest, InfoMessage, MessageKind, Page};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, LogicalSize, ModelRc, SharedString, VecModel};

const WIDTH: f32 = 1120.0;
// Tall enough for every page to fit: the testing backend does not report
// elements scrolled out of view.
const HEIGHT: f32 = 1600.0;

fn window(page: Page) -> MainWindow {
    i_slint_backend_testing::init_no_event_loop();
    let ui = MainWindow::new().expect("create window");
    ui.global::<AppState>().set_current_page(page);
    ui.window().set_size(LogicalSize::new(WIDTH, HEIGHT));
    ui.show().expect("show");
    step(500);
    ui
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

fn centre(e: &ElementHandle) -> LogicalPosition {
    let p = e.absolute_position();
    let s = e.size();
    LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0)
}

fn hover(ui: &MainWindow, at: LogicalPosition) {
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position: at });
    step(16);
}

fn click_at(ui: &MainWindow, at: LogicalPosition) {
    hover(ui, at);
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

fn key(ui: &MainWindow, key: Key) {
    let text: SharedString = key.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
    step(16);
}

/// Elements that draw a focus outline: the Fluent style's `FocusBorder` and
/// our own `focus-ring`.
fn focus_outlines(ui: &MainWindow) -> Vec<ElementHandle> {
    realize(ui);
    ElementQuery::from_root(ui)
        .match_descendants()
        .match_predicate(|e| {
            e.type_name().is_some_and(|t| t == "FocusBorder")
                || e.id().is_some_and(|id| id.ends_with("focus-ring"))
        })
        .find_all()
}

const SEVERITY: &str = "Severity filter";

#[test]
fn clicking_a_segment_selects_it_without_a_focus_outline() {
    let ui = window(Page::Diagnostics);
    let picked = Rc::new(RefCell::new(Vec::new()));
    {
        let picked = picked.clone();
        ui.global::<logicontrol_ui::ui::DiagnosticsState>()
            .on_severity_filter_changed(move |f| picked.borrow_mut().push(f));
    }
    let errors = find(&ui, "Errors", AccessibleRole::Tab);
    click_at(&ui, centre(&errors));
    assert_eq!(picked.borrow().len(), 1, "the click selected the segment");
    assert!(
        focus_outlines(&ui).is_empty(),
        "a click must not leave a focus outline"
    );
    // The keyboard takes over from there and shows the ring. (Nothing
    // writes the selection back in this bare window: "All" is still
    // selected, so Right picks the next segment.)
    key(&ui, Key::RightArrow);
    assert_eq!(picked.borrow().len(), 2);
    // (The query may report one element more than once.)
    let outlines = focus_outlines(&ui);
    assert!(!outlines.is_empty(), "keyboard use shows the ring");
    assert!(
        outlines
            .iter()
            .all(|o| o.id().is_some_and(|id| id == "Segmented::focus-ring")),
        "only the segmented control shows a ring"
    );
}

#[test]
fn selecting_a_segment_moves_nothing() {
    let ui = window(Page::Diagnostics);
    let control = find(&ui, SEVERITY, AccessibleRole::TabList);
    let before: Vec<_> = ["All", "Warnings and errors", "Errors"]
        .iter()
        .map(|l| {
            let e = find(&ui, l, AccessibleRole::Tab);
            (e.absolute_position(), e.size())
        })
        .collect();
    let size = control.size();
    for index in [2, 1, 0] {
        // Selection comes from Rust: emulate it.
        let filter = [
            logicontrol_ui::ui::SeverityFilter::All,
            logicontrol_ui::ui::SeverityFilter::WarningsAndErrors,
            logicontrol_ui::ui::SeverityFilter::ErrorsOnly,
        ][index];
        ui.global::<logicontrol_ui::ui::DiagnosticsState>()
            .set_severity_filter(filter);
        step(300);
        assert_eq!(control.size(), size, "the control changed size");
        let after: Vec<_> = ["All", "Warnings and errors", "Errors"]
            .iter()
            .map(|l| {
                let e = find(&ui, l, AccessibleRole::Tab);
                (e.absolute_position(), e.size())
            })
            .collect();
        assert_eq!(after, before, "a segment moved when {index} was selected");
    }
}

#[test]
fn hovering_a_link_moves_nothing() {
    let ui = window(Page::Settings);
    let links = ["Project home", "Support and issues", "GNU GPL v3"];
    let geometry = |ui: &MainWindow| -> Vec<_> {
        links
            .iter()
            .map(|l| {
                let e = find(ui, l, AccessibleRole::Button);
                (e.absolute_position(), e.size())
            })
            .collect()
    };
    let before = geometry(&ui);
    for l in links {
        hover(&ui, centre(&find(&ui, l, AccessibleRole::Button)));
        step(200);
        assert_eq!(geometry(&ui), before, "hovering {l:?} moved the links");
    }
}

fn confirm(title: &str) -> ConfirmRequest {
    ConfirmRequest {
        open: true,
        token: "t".into(),
        title: title.into(),
        message: "Message".into(),
        details: ModelRc::new(VecModel::from(vec![SharedString::from("A change")])),
        accept_label: "Apply".into(),
        alternate_label: "".into(),
        cancel_label: "Cancel".into(),
        destructive: false,
    }
}

const TITLE: &str = "Apply the change?";

fn dialog(ui: &MainWindow) -> Option<ElementHandle> {
    try_find(ui, TITLE, AccessibleRole::Groupbox)
}

#[test]
fn a_closed_dialog_fades_out_before_it_goes() {
    let ui = window(Page::Overview);
    ui.global::<AppState>().set_confirm(confirm(TITLE));
    step(300);
    assert!(dialog(&ui).is_some());

    let mut closed = confirm(TITLE);
    closed.open = false;
    closed.title = "".into();
    ui.global::<AppState>().set_confirm(closed);
    step(16);
    assert!(
        dialog(&ui).is_some(),
        "the dialog vanished at once, showing its last content"
    );
    step(300);
    assert!(dialog(&ui).is_none(), "the dialog is gone after its exit");
}

#[test]
fn tab_stays_inside_an_open_dialog() {
    let ui = window(Page::Overview);
    ui.global::<AppState>().set_confirm(confirm(TITLE));
    step(300);
    let surface = dialog(&ui).expect("dialog");
    let (p, s) = (surface.absolute_position(), surface.size());
    let inside = |e: &ElementHandle| {
        let q = e.absolute_position();
        q.x >= p.x && q.y >= p.y && q.x <= p.x + s.width && q.y <= p.y + s.height
    };
    let mut seen = 0;
    for _ in 0..12 {
        key(&ui, Key::Tab);
        for ring in focus_outlines(&ui) {
            assert!(inside(&ring), "focus left the dialog");
            seen += 1;
        }
    }
    assert!(seen > 0, "Tab never reached a control in the dialog");
    for _ in 0..12 {
        key(&ui, Key::Backtab);
        for ring in focus_outlines(&ui) {
            assert!(inside(&ring), "Shift+Tab left the dialog");
        }
    }
}

#[test]
fn escape_cancels_and_enter_accepts_a_dialog() {
    let ui = window(Page::Overview);
    let events = Rc::new(RefCell::new(Vec::new()));
    {
        let a = events.clone();
        ui.global::<AppState>()
            .on_confirm_accepted(move |_| a.borrow_mut().push("accepted"));
        let c = events.clone();
        ui.global::<AppState>()
            .on_confirm_cancelled(move |_| c.borrow_mut().push("cancelled"));
    }
    ui.global::<AppState>().set_confirm(confirm(TITLE));
    step(300);
    key(&ui, Key::Return);
    key(&ui, Key::Escape);
    assert_eq!(*events.borrow(), vec!["accepted", "cancelled"]);
}

fn message(text: &str) -> InfoMessage {
    InfoMessage {
        key: "m".into(),
        kind: MessageKind::Info,
        title: "Note".into(),
        text: text.into(),
        action_label: "".into(),
    }
}

#[test]
fn an_info_bar_grows_in_and_collapses_before_it_is_dismissed() {
    let ui = window(Page::Overview);
    let dismissed = Rc::new(RefCell::new(0));
    {
        let d = dismissed.clone();
        ui.global::<AppState>()
            .on_dismiss_message(move |_| *d.borrow_mut() += 1);
    }
    ui.global::<AppState>()
        .set_messages(ModelRc::new(VecModel::from(vec![message("Hello")])));
    let bar = || find(&ui, "Note Hello", AccessibleRole::Text);
    step(1);
    step(60);
    let middle = bar().size().height;
    step(400);
    let full = bar().size().height;
    assert!(full > 30.0, "full height {full}");
    assert!(
        middle > 0.0 && middle < full,
        "the bar does not grow: {middle} of {full}"
    );

    click_at(&ui, centre(&find(&ui, "Dismiss", AccessibleRole::Button)));
    assert_eq!(*dismissed.borrow(), 0, "reported before it collapsed");
    step(200);
    assert_eq!(*dismissed.borrow(), 1);
}

fn tooltip(ui: &MainWindow) -> Option<ElementHandle> {
    realize(ui);
    ElementQuery::from_root(ui)
        .match_descendants()
        .match_predicate(|e| e.id().is_some_and(|id| id.ends_with("::tip")))
        .find_first()
}

#[test]
fn an_icon_button_shows_its_tooltip_after_a_rest() {
    let ui = window(Page::Overview);
    let button = find(&ui, "Collapse navigation", AccessibleRole::Button);
    hover(&ui, centre(&button));
    step(100);
    assert!(tooltip(&ui).is_none(), "too early");
    step(700);
    let tip = tooltip(&ui).expect("tooltip after a rest");
    // Below the button.
    assert!(tip.absolute_position().y > button.absolute_position().y + button.size().height);

    // Leaving hides it.
    hover(&ui, LogicalPosition::new(WIDTH - 10.0, HEIGHT - 10.0));
    assert!(tooltip(&ui).is_none());
}
