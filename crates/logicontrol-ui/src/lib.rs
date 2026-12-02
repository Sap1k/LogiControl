// SPDX-License-Identifier: GPL-3.0-or-later

//! LogiControl control panel: the Slint interface and its state model.
//!
//! The `.slint` sources under `ui/` are compiled by `build.rs` with the
//! Fluent style. Every type and global exported from `ui/app.slint` lives in
//! [`ui`] (`ui::AppState`, `ui::WheelRow`, ...); the two components,
//! [`MainWindow`] and [`AppTray`], are re-exported here. The state interface
//! is documented in `ui/state.slint`.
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
//! - [`mock`]: the host of `--mock` (nothing real is touched).
//! - `harness` (feature `testing`): a deterministic driver for tests.
//! - [`app`]: glue between Slint, the reducer and the workers.
//! - [`document`], [`bundle`], [`input`], [`prefs`]: pure helpers.
//!
//! The UI never opens HID devices. It talks to the broker over the control
//! pipe; `--mock` runs against [`fake::FakeBroker`] instead.

/// The Slint-generated components, globals, structs and enums. Several enums
/// share a name with a state enum (`ui::Page` and [`state::Page`]); `From`
/// impls next to the state enums convert between them. The generator emits
/// `todo!()` in code paths for Rust-implemented components, which this
/// project does not use.
#[allow(clippy::todo)]
pub mod ui {
    slint::include_modules!();
}
pub use ui::{AppTray, MainWindow};
pub mod app;
pub mod bundle;
pub mod cli;
pub mod connection;
pub mod document;
pub mod fake;
#[cfg(feature = "testing")]
pub mod harness;
pub mod host;
pub mod icons;
pub mod input;
pub mod keyed_model;
pub mod mock;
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

/// `From` in both directions between a state enum and the generated Slint
/// enum with the same variants. The two are separate types: the state model
/// holds no Slint types.
macro_rules! mirror_enum {
    ($state:ty, $ui:ty, [$($variant:ident),+ $(,)?]) => {
        impl From<$state> for $ui {
            fn from(value: $state) -> Self {
                match value {
                    $(<$state>::$variant => Self::$variant,)+
                }
            }
        }
        impl From<$ui> for $state {
            fn from(value: $ui) -> Self {
                match value {
                    $(<$ui>::$variant => Self::$variant,)+
                }
            }
        }
    };
}
pub(crate) use mirror_enum;

/// Maps the Settings theme choice to the colour scheme forced on the Fluent
/// palette. `ColorScheme::Unknown` makes the palette follow the system.
pub fn color_scheme(mode: prefs::ThemeMode) -> ColorScheme {
    match mode {
        prefs::ThemeMode::System => ColorScheme::Unknown,
        prefs::ThemeMode::Light => ColorScheme::Light,
        prefs::ThemeMode::Dark => ColorScheme::Dark,
    }
}

/// Implements the pure helper callbacks of the `Helpers` global. Called by
/// [`app::App::new`]; call it directly only for a window without an app.
pub fn install_helpers(window: &MainWindow) {
    let helpers = window.global::<ui::Helpers>();
    helpers.on_parse_number(|text, minimum, maximum, step, suffix| {
        numeric::parsed_number(text.as_str(), minimum, maximum, step, suffix.as_str())
    });
    helpers.on_snap(|value, minimum, maximum, step| {
        numeric::snap(f64::from(value), minimum, maximum, step)
    });
}
