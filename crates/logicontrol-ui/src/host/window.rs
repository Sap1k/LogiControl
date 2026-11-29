// SPDX-License-Identifier: GPL-3.0-or-later

//! Window events and window control.
//!
//! Slint 1.19 has no stable activation, move or minimise callback, so the
//! window's winit events are observed with
//! `slint::winit_030::WinitWindowAccessor::on_winit_window_event` (feature
//! `unstable-winit-030`, the least invasive supported route: no subclassing
//! of the window procedure). [`WindowTracker`] turns them into `UiEvent`s and
//! is pure, so the wiring is tested with constructed winit events.

use slint::ComponentHandle;
use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::{EventResult, WinitWindowAccessor};

use crate::MainWindow;
use crate::app::App;
use crate::prefs::WindowPlacement;
use crate::reduce::UiEvent;

/// What the tracker reads from the window when an event arrives (physical
/// pixels).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct WindowSnapshot {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub minimized: bool,
    pub maximized: bool,
}

impl WindowSnapshot {
    pub fn of(window: &slint::Window) -> Self {
        let position = window.position();
        let size = window.size();
        Self {
            x: position.x,
            y: position.y,
            width: size.width,
            height: size.height,
            minimized: window.is_minimized(),
            maximized: window.is_maximized(),
        }
    }
}

/// Turns window events into state-machine events.
#[derive(Clone, Debug, Default)]
pub struct WindowTracker {
    minimized: bool,
    placement: WindowPlacement,
}

impl WindowTracker {
    /// Starts from the restored placement.
    pub fn new(placement: WindowPlacement) -> Self {
        Self {
            minimized: false,
            placement,
        }
    }

    /// The events `event` causes, given the window state after it.
    pub fn on_event(&mut self, event: &WindowEvent, now: WindowSnapshot) -> Vec<UiEvent> {
        let mut out = Vec::new();
        match event {
            WindowEvent::Focused(active) => out.push(UiEvent::WindowActiveChanged(*active)),
            WindowEvent::Moved(_) | WindowEvent::Resized(_) => {
                if now.minimized != self.minimized {
                    self.minimized = now.minimized;
                    if now.minimized {
                        // Minimised counts as hidden: polling pauses and a
                        // held force test stops.
                        out.push(UiEvent::WindowActiveChanged(false));
                    }
                    out.push(UiEvent::WindowVisibilityChanged(!now.minimized));
                }
                if !now.minimized && now.width > 0 && now.height > 0 {
                    let mut next = self.placement;
                    next.maximized = now.maximized;
                    if !now.maximized {
                        // Only the normal bounds are remembered.
                        next.x = Some(now.x);
                        next.y = Some(now.y);
                        next.width = Some(now.width);
                        next.height = Some(now.height);
                    }
                    if next != self.placement {
                        self.placement = next;
                        out.push(UiEvent::WindowPlacementChanged(next));
                    }
                }
            }
            _ => {}
        }
        out
    }
}

/// Feeds `event` through `tracker` into `dispatch` (what the winit hook does).
pub fn handle_event(
    dispatch: &dyn Fn(UiEvent),
    tracker: &mut WindowTracker,
    window: &slint::Window,
    event: &WindowEvent,
) {
    for e in tracker.on_event(event, WindowSnapshot::of(window)) {
        dispatch(e);
    }
}

/// Installs the winit hook on `ui`, dispatching into `app`. A no-op on
/// non-winit backends (tests).
pub fn install(ui: &MainWindow, app: &App, placement: WindowPlacement) {
    let mut tracker = WindowTracker::new(placement);
    let dispatch = app.dispatcher();
    ui.window().on_winit_window_event(move |window, event| {
        handle_event(&dispatch, &mut tracker, window, event);
        EventResult::Propagate
    });
}

/// Shows the window, restores it from minimised and brings it to the front.
pub fn activate(ui: &MainWindow) {
    let _ = ui.show();
    ui.window().with_winit_window(|w| {
        w.set_minimized(false);
        w.set_visible(true);
        w.focus_window();
    });
}

/// Minimises instead of hiding (used when no tray icon exists, so the window
/// is never unreachable).
pub fn minimize(ui: &MainWindow) {
    ui.window().set_minimized(true);
}

/// The window's `HWND` (dialog owner), if it exists.
pub fn hwnd(ui: &MainWindow) -> Option<std::num::NonZeroIsize> {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    ui.window()
        .with_winit_window(|w| match w.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(h)) => Some(h.hwnd),
            _ => None,
        })
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::winit_030::winit::dpi::{PhysicalPosition, PhysicalSize};

    fn snap(x: i32, y: i32, minimized: bool, maximized: bool) -> WindowSnapshot {
        WindowSnapshot {
            x,
            y,
            width: 1120,
            height: 780,
            minimized,
            maximized,
        }
    }

    #[test]
    fn focus_maps_to_window_active() {
        let mut t = WindowTracker::default();
        let ev = t.on_event(&WindowEvent::Focused(false), snap(0, 0, false, false));
        assert!(matches!(ev[..], [UiEvent::WindowActiveChanged(false)]));
    }

    #[test]
    fn move_records_normal_bounds_and_maximise_keeps_them() {
        let mut t = WindowTracker::default();
        let moved = WindowEvent::Moved(PhysicalPosition::new(10, 20));
        let ev = t.on_event(&moved, snap(10, 20, false, false));
        let Some(UiEvent::WindowPlacementChanged(p)) = ev.first() else {
            panic!("{ev:?}")
        };
        assert_eq!((p.x, p.y, p.maximized), (Some(10), Some(20), false));
        // Maximised: bounds stay the normal ones.
        let resized = WindowEvent::Resized(PhysicalSize::new(1920, 1040));
        let ev = t.on_event(&resized, snap(0, 0, false, true));
        let Some(UiEvent::WindowPlacementChanged(p)) = ev.first() else {
            panic!("{ev:?}")
        };
        assert_eq!((p.x, p.maximized), (Some(10), true));
        // Same state again: nothing.
        assert!(t.on_event(&resized, snap(0, 0, false, true)).is_empty());
    }

    #[test]
    fn minimise_hides_and_restore_shows() {
        let mut t = WindowTracker::default();
        let resized = WindowEvent::Resized(PhysicalSize::new(0, 0));
        let ev = t.on_event(&resized, snap(0, 0, true, false));
        assert!(matches!(
            ev[..],
            [
                UiEvent::WindowActiveChanged(false),
                UiEvent::WindowVisibilityChanged(false)
            ]
        ));
        let ev = t.on_event(&resized, snap(5, 5, false, false));
        assert!(matches!(
            ev.first(),
            Some(UiEvent::WindowVisibilityChanged(true))
        ));
    }
}
