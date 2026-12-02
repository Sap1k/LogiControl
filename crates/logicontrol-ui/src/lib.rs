// SPDX-License-Identifier: GPL-3.0-or-later

//! LogiControl control panel: the Slint interface and its state model.
//!
//! The `.slint` sources under `ui/` are compiled by `build.rs` with the
//! Fluent style. Every type and global exported from `ui/app.slint` is
//! re-exported here (`MainWindow`, `AppState`, `WheelRow`, ...). The state
//! interface is documented in `ui/state.slint`.
//!
//! Architecture:
//!
//! - [`state`]: plain data, the whole control-panel state.
//! - [`reduce`]: `reduce(&mut AppState, UiEvent) -> Vec<Effect>`, the only
//!   place state changes; also the event, effect and request types.
//! - [`present`]: pure mapping from the state to the Slint globals.
//! - [`keyed_model`]: `VecModel`s updated in place by key.
//! - [`worker`]: request and safety worker threads around `ControlApi`.
//! - [`fake`]: an in-memory broker for tests and `--mock`.
//! - [`harness`]: a deterministic driver for scenario tests.
//! - [`app`]: glue between Slint, the reducer and the workers.
//! - [`document`], [`bundle`], [`input`], [`prefs`]: pure helpers.
//!
//! The UI never opens HID devices. It talks to the broker over the control
//! pipe; `--mock` runs against [`fake::FakeBroker`] instead.

/// The Slint-generated components. The generator emits `todo!()` in code
/// paths for Rust-implemented components, which this project does not use.
#[allow(clippy::todo)]
mod generated {
    slint::include_modules!();
}
pub use generated::*;
pub mod app;
pub mod bundle;
pub mod cli;
pub mod connection;
pub mod document;
pub mod fake;
pub mod harness;
pub mod host;
pub mod icons;
pub mod input;
pub mod keyed_model;
pub mod numeric;
pub mod prefs;
pub mod present;
pub mod provider;
pub mod reduce;
pub mod scenario;
pub mod state;
pub mod strings;
pub mod worker;

use slint::ComponentHandle;
use slint::language::ColorScheme;

/// Default window size in logical pixels.
pub const DEFAULT_SIZE: (f32, f32) = (1120.0, 780.0);

/// Maps the Settings theme choice to the colour scheme forced on the Fluent
/// palette. `ColorScheme::Unknown` makes the palette follow the system.
pub fn color_scheme(mode: ThemeMode) -> ColorScheme {
    match mode {
        ThemeMode::System => ColorScheme::Unknown,
        ThemeMode::Light => ColorScheme::Light,
        ThemeMode::Dark => ColorScheme::Dark,
    }
}

/// Implements the pure helper callbacks of the `Helpers` global. Called by
/// [`app::App::new`]; call it directly only for a window without an app.
pub fn install_helpers(ui: &MainWindow) {
    let helpers = ui.global::<Helpers>();
    helpers.on_parse_number(|text, minimum, maximum, step, suffix| {
        numeric::parsed_number(text.as_str(), minimum, maximum, step, suffix.as_str())
    });
    helpers.on_snap(|value, minimum, maximum, step| {
        numeric::snap(f64::from(value), minimum, maximum, step)
    });
}
