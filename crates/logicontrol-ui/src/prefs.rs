// SPDX-License-Identifier: GPL-3.0-or-later

//! UI preferences (`ui.v1.json`).
//!
//! Plain data with defaults and a tolerant JSON form: unknown fields are
//! ignored, missing or malformed fields fall back to their default one by one,
//! so a file written by a newer or older LogiControl never resets everything.
//! Reading and writing the file is the host's job (an effect); this module
//! only converts.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// File name of the preferences document inside the per-user settings folder.
pub const FILE_NAME: &str = "ui.v1.json";
/// Schema version written to `schemaVersion`.
pub const SCHEMA_VERSION: u32 = 1;

/// Colour scheme choice.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

crate::mirror_enum!(ThemeMode, crate::ui::ThemeMode, [System, Light, Dark]);

/// What happens to the broker when the user exits LogiControl.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopBrokerOnExit {
    /// Stop it only if this LogiControl instance launched it.
    #[default]
    OnlyIfStarted,
    /// Always ask the broker to shut down on exit.
    Always,
}

/// Last window placement in physical pixels. `None` fields mean "let the
/// system decide".
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowPlacement {
    pub x: Option<i32>,
    pub y: Option<i32>,
    /// Width in physical pixels, at least 1 when present.
    pub width: Option<u32>,
    /// Height in physical pixels, at least 1 when present.
    pub height: Option<u32>,
    pub maximized: bool,
}

/// Everything the control panel remembers between runs.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Preferences {
    pub schema_version: u32,
    pub theme_mode: ThemeMode,
    /// "Include local executable paths in the export" (Profiles page).
    pub export_include_paths: bool,
    /// "Include private paths and identifiers" (support bundle). Separate from
    /// the export option on purpose.
    pub bundle_include_private: bool,
    pub stop_broker_on_exit: StopBrokerOnExit,
    pub window: WindowPlacement,
    /// Navigation rail collapsed by the user.
    pub nav_collapsed: bool,
    /// "Advanced" expander of the tuning editors.
    pub advanced_expanded: bool,
    /// Start the broker with the experimental soft stop (`--enable-soft-stop`).
    /// Off by default: not verified on hardware.
    pub enable_soft_stop: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            theme_mode: ThemeMode::System,
            export_include_paths: false,
            bundle_include_private: false,
            stop_broker_on_exit: StopBrokerOnExit::OnlyIfStarted,
            window: WindowPlacement::default(),
            nav_collapsed: false,
            advanced_expanded: false,
            enable_soft_stop: false,
        }
    }
}

fn field<T: serde::de::DeserializeOwned>(map: &Map<String, Value>, name: &str, default: T) -> T {
    map.get(name)
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or(default)
}

impl Preferences {
    /// Parses `ui.v1.json`. Never fails: anything unreadable becomes the default.
    pub fn from_json(text: &str) -> Self {
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text) else {
            return Self::default();
        };
        let d = Self::default();
        let window = match map.get("window") {
            Some(Value::Object(w)) => WindowPlacement {
                x: field(w, "x", None),
                y: field(w, "y", None),
                width: field::<Option<u32>>(w, "width", None).filter(|v| *v > 0),
                height: field::<Option<u32>>(w, "height", None).filter(|v| *v > 0),
                maximized: field(w, "maximized", false),
            },
            _ => d.window,
        };
        Self {
            schema_version: SCHEMA_VERSION,
            theme_mode: field(&map, "themeMode", d.theme_mode),
            export_include_paths: field(&map, "exportIncludePaths", d.export_include_paths),
            bundle_include_private: field(&map, "bundleIncludePrivate", d.bundle_include_private),
            stop_broker_on_exit: field(&map, "stopBrokerOnExit", d.stop_broker_on_exit),
            window,
            nav_collapsed: field(&map, "navCollapsed", d.nav_collapsed),
            advanced_expanded: field(&map, "advancedExpanded", d.advanced_expanded),
            enable_soft_stop: field(&map, "enableSoftStop", d.enable_soft_stop),
        }
    }

    /// Pretty-printed JSON for `ui.v1.json`.
    pub fn to_json(&self) -> String {
        let mut copy = self.clone();
        copy.schema_version = SCHEMA_VERSION;
        serde_json::to_string_pretty(&copy).unwrap_or_else(|_| "{}".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let prefs = Preferences {
            theme_mode: ThemeMode::Dark,
            export_include_paths: true,
            bundle_include_private: false,
            stop_broker_on_exit: StopBrokerOnExit::Always,
            window: WindowPlacement {
                x: Some(-10),
                y: Some(20),
                width: Some(1200),
                height: Some(800),
                maximized: true,
            },
            nav_collapsed: true,
            advanced_expanded: true,
            enable_soft_stop: true,
            ..Preferences::default()
        };
        assert_eq!(Preferences::from_json(&prefs.to_json()), prefs);
    }

    #[test]
    fn tolerates_unknown_missing_and_malformed_fields() {
        let text = r#"{"themeMode":"light","futureThing":{"a":1},"exportIncludePaths":"yes",
            "stopBrokerOnExit":"sometimes","window":{"width":0,"x":5}}"#;
        let prefs = Preferences::from_json(text);
        assert_eq!(prefs.theme_mode, ThemeMode::Light);
        assert!(!prefs.export_include_paths, "malformed value falls back");
        assert_eq!(prefs.stop_broker_on_exit, StopBrokerOnExit::OnlyIfStarted);
        assert_eq!(prefs.window.width, None);
        assert_eq!(prefs.window.x, Some(5));
        assert_eq!(Preferences::from_json("not json"), Preferences::default());
        assert_eq!(Preferences::from_json("[]"), Preferences::default());
    }

    #[test]
    fn wire_names_are_camel_case() {
        let json: Value = serde_json::from_str(&Preferences::default().to_json()).unwrap();
        for key in [
            "schemaVersion",
            "themeMode",
            "exportIncludePaths",
            "bundleIncludePrivate",
            "stopBrokerOnExit",
            "window",
            "navCollapsed",
            "advancedExpanded",
            "enableSoftStop",
        ] {
            assert!(json.get(key).is_some(), "{key}");
        }
        assert_eq!(json["stopBrokerOnExit"], "onlyIfStarted");
    }
}
