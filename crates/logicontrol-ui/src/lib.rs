// SPDX-License-Identifier: GPL-3.0-or-later

//! LogiControl control panel: the Slint interface and its Rust helpers.
//!
//! The `.slint` sources under `ui/` are compiled by `build.rs` with the
//! Fluent style. Every type and global exported from `ui/app.slint` is
//! re-exported here (`MainWindow`, `AppState`, `WheelRow`, ...). The state
//! interface is documented in `ui/state.slint`.
//!
//! This crate never opens HID devices. In this work package it does not
//! connect to the broker either: [`mock`] supplies data.

slint::include_modules!();

pub mod mock;
pub mod numeric;
pub mod strings;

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

/// Implements the pure helper callbacks of the `Helpers` global. Must be
/// called for every `MainWindow` instance, before it is shown.
pub fn install_helpers(ui: &MainWindow) {
    let helpers = ui.global::<Helpers>();
    helpers.on_parse_number(|text, minimum, maximum, step, suffix| {
        numeric::parsed_number(text.as_str(), minimum, maximum, step, suffix.as_str())
    });
    helpers.on_snap(|value, minimum, maximum, step| {
        numeric::snap(f64::from(value), minimum, maximum, step)
    });
}
