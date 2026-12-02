// SPDX-License-Identifier: GPL-3.0-or-later

//! Pure mapping from [`AppState`] to the values of the Slint globals.
//!
//! [`present`] builds a [`View`]: one struct per global, list properties as
//! plain row vectors (applied through keyed models by `app.rs`). Every text
//! comes from [`crate::strings`]; no raw `ResultCode` is ever shown.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use logicontrol_common::Severity;
use logicontrol_protocol::control::{
    self, DiagnosticEntry, GameProfileInfo, RecentApplicationInfo, WheelControlInfo,
    WheelTuningSettings,
};
use logicontrol_protocol::ipc::ErrorKind;
use logicontrol_protocol::model::WheelIdentityStatus;
use slint::SharedString;
use time::OffsetDateTime;
use time::macros::format_description;

use crate::document;
use crate::input;
use crate::prefs;
use crate::provider::{ChangeGroup, ProviderState, SetupAction};
use crate::reduce::{self, FieldTarget};
use crate::state::{
    self as st, AppState, Connection, ForceBlock, ImportPhase, MonitorPhase, SaveStatus,
};
use crate::strings;
use crate::ui::{
    AxisRow, BrokerStatus, ButtonTile, ChangeGroupRow, ChangeItemRow, ConfirmRequest, ContentState,
    DetailRow, EditorStatus, EventRow, ImportAction, ImportEntryRow, ImportPreview, InfoMessage,
    LaunchFailure, MessageKind, Page, ProfileEditor, ProfileRow, ProviderLine, ProviderStatus,
    RecentAppRow, SessionInfo, SeverityFilter, ThemeMode, TuningValues, WheelRow,
};

mod diagnostics_page;
mod header;
mod input_page;
mod profiles_page;
mod provider_card;
mod settings_page;
mod tray_menu;
mod wheel_page;

pub use header::{confirm_details, soft_stop_note, status};
pub use profiles_page::{matches_search, monogram};
pub use provider_card::provider;
pub use tray_menu::tray;
pub use wheel_page::{limits, tuning, wheel_row};

use diagnostics_page::*;
use header::*;
use input_page::*;
use profiles_page::*;
use settings_page::*;
use wheel_page::*;

/// Range limits of a tuning editor (converted to `TuningLimits` by the glue).
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Limits {
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub discrete: Vec<i32>,
    pub labels: Vec<SharedString>,
}

#[derive(Clone, PartialEq, Debug)]
pub struct AppView {
    pub page: Page,
    pub broker_status: BrokerStatus,
    pub status_text: SharedString,
    pub status_kind: MessageKind,
    pub active_profile_text: SharedString,
    pub emergency_stop_latched: bool,
    pub emergency_stop_available: bool,
    pub messages: Vec<InfoMessage>,
    /// The confirmation; its `details` model is filled by the glue from
    /// [`AppView::confirm_details`].
    pub confirm: ConfirmRequest,
    /// "What will change" bullets of the open confirmation.
    pub confirm_details: Vec<SharedString>,
    pub confirm_details_expanded: bool,
    pub busy: bool,
    pub nav_collapsed: bool,
    /// Non-empty while the running broker has soft stop off.
    pub soft_stop_note: SharedString,
}

#[derive(Clone, PartialEq, Debug)]
pub struct OverviewView {
    pub status_title: SharedString,
    pub status_detail: SharedString,
    pub status_kind: MessageKind,
    pub launch_failure: LaunchFailure,
    pub session: SessionInfo,
    pub selection_automatic: bool,
    pub active_wheel_name: SharedString,
    pub selection_detail: SharedString,
}

#[derive(Clone, PartialEq, Debug)]
pub struct WheelView {
    pub content_state: ContentState,
    pub wheels: Vec<WheelRow>,
    pub edited_index: i32,
    pub edited_is_active: bool,
    pub selection_automatic: bool,
    pub can_remove: bool,
    pub remove_hint: SharedString,
    pub identity_warning: SharedString,
    pub details_expanded: bool,
    pub tuning: TuningValues,
    pub limits: Limits,
    pub editor: EditorStatus,
    pub advanced_expanded: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub struct ProfilesView {
    pub content_state: ContentState,
    pub wheel_names: Vec<SharedString>,
    pub wheel_index: i32,
    pub wheel_detail: SharedString,
    pub profiles: Vec<ProfileRow>,
    pub selected_index: i32,
    pub editor: ProfileEditor,
    pub tuning: TuningValues,
    pub limits: Limits,
    pub editor_status: EditorStatus,
    pub advanced_expanded: bool,
    pub recent_apps: Vec<RecentAppRow>,
    pub recent_search: SharedString,
    pub recent_selected_index: i32,
    pub export_include_paths: bool,
    pub import_preview: ImportPreview,
    pub import_entries: Vec<ImportEntryRow>,
}

#[derive(Clone, PartialEq, Debug)]
pub struct InputView {
    pub content_state: ContentState,
    pub hint: SharedString,
    pub steering_degrees: f32,
    pub steering_text: SharedString,
    pub steering_range_text: SharedString,
    pub axes: Vec<AxisRow>,
    pub buttons: Vec<ButtonTile>,
    /// The latest report's pressed-button usages as the broker sent them.
    pub pressed_text: SharedString,
    pub observed_range: SharedString,
    pub raw_expanded: bool,
    pub force_target: SharedString,
    pub force_test_enabled: bool,
    pub force_test_disabled_reason: SharedString,
    pub force_release_epoch: i32,
    pub force_status_text: SharedString,
    pub force_error: SharedString,
}

#[derive(Clone, PartialEq, Debug)]
pub struct DiagnosticsView {
    pub health_title: SharedString,
    pub health_detail: SharedString,
    pub health_kind: MessageKind,
    pub health_details: Vec<DetailRow>,
    pub counters: Vec<DetailRow>,
    pub counters_expanded: bool,
    pub bundle_include_private: bool,
    pub events: Vec<EventRow>,
    pub events_summary: SharedString,
    pub severity_filter: SeverityFilter,
    /// `events` belong to the previous filter; the current one is loading.
    pub events_loading: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub struct ProviderView {
    pub status: ProviderStatus,
    pub title: SharedString,
    pub detail: SharedString,
    pub leads: bool,
    pub lines: Vec<ProviderLine>,
    pub reasons: Vec<ProviderLine>,
    pub busy: bool,
    pub busy_text: SharedString,
    pub can_install: bool,
    pub can_repair: bool,
    pub can_replace: bool,
    pub can_uninstall: bool,
    pub can_retry: bool,
    pub details_open: bool,
    pub has_result: bool,
    pub result_action: SharedString,
    pub result_text: SharedString,
    pub result_kind: MessageKind,
    pub result_next_step: SharedString,
    pub change_groups: Vec<ChangeGroupRow>,
    pub change_items: Vec<ChangeItemRow>,
    pub changes_note: SharedString,
    pub files: Vec<ProviderLine>,
    pub conflicts: Vec<ProviderLine>,
    pub log_text: SharedString,
    pub log_expanded: bool,
}

/// Values of the notification-area icon and its menu.
#[derive(Clone, PartialEq, Debug)]
pub struct TrayView {
    pub tooltip: SharedString,
    pub status_text: SharedString,
    pub profile_text: SharedString,
    pub broker_running: bool,
    pub can_start: bool,
    pub can_stop: bool,
    pub latched: bool,
    pub can_reset: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub struct SettingsView {
    pub enable_soft_stop: bool,
    pub launch_at_sign_in: bool,
    pub launch_at_sign_in_error: SharedString,
    pub broker_running: bool,
    pub broker_detail: SharedString,
    pub stop_broker_on_exit_only_if_started: bool,
    pub theme_mode: ThemeMode,
    pub version_text: SharedString,
    pub license_text: SharedString,
    pub project_url: SharedString,
    pub issues_url: SharedString,
}

/// Everything shown, derived from the state.
#[derive(Clone, PartialEq, Debug)]
pub struct View {
    pub theme: prefs::ThemeMode,
    pub app: AppView,
    pub overview: OverviewView,
    pub wheel: WheelView,
    pub profiles: ProfilesView,
    pub input: InputView,
    pub diagnostics: DiagnosticsView,
    pub settings: SettingsView,
    pub provider: ProviderView,
    pub tray: TrayView,
}

pub fn present(s: &AppState) -> View {
    View {
        theme: s.preferences.theme_mode,
        app: app(s),
        overview: overview(s),
        wheel: wheel(s),
        profiles: profiles(s),
        input: input_view(s),
        diagnostics: diagnostics(s),
        settings: settings(s),
        provider: provider(s),
        tray: tray(s),
    }
}

fn ss(text: impl AsRef<str>) -> SharedString {
    SharedString::from(text.as_ref())
}

fn severity_kind(severity: Severity) -> MessageKind {
    match severity {
        Severity::Trace | Severity::Info => MessageKind::Info,
        Severity::Warning => MessageKind::Warning,
        Severity::Error => MessageKind::Error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn monogram_takes_two_initials() {
        assert_eq!(monogram("Assetto Corsa"), "AC");
        assert_eq!(monogram("rFactor 2"), "R2");
        assert_eq!(monogram("BeamNG.drive"), "BD");
        assert_eq!(monogram(""), "");
    }

    /// Search matches the product name, the publisher and the executable
    /// name, case-insensitively; blank text matches everything.
    #[test]
    fn application_search_matches_friendly_metadata_and_executable_name() {
        let app = RecentApplicationInfo {
            executable_path: r"C:\Games\TruckSim.exe".into(),
            product_name: "European Truck Simulator".into(),
            publisher: "SCS Software".into(),
            last_seen_at: datetime!(2026-11-28 12:00 UTC),
        };
        assert!(matches_search(&app, "truck"));
        assert!(matches_search(&app, "SCS"));
        assert!(matches_search(&app, "TruckSim.exe"));
        assert!(!matches_search(&app, "rally"));
        assert!(matches_search(&app, "  "));
    }

    /// Every state page maps to exactly one Slint page and back, so the
    /// sidebar selection matches the visible page.
    #[test]
    fn page_presentation_round_trips() {
        let pages = [
            st::Page::Overview,
            st::Page::Wheel,
            st::Page::Profiles,
            st::Page::InputTest,
            st::Page::Diagnostics,
            st::Page::Settings,
        ];
        for current in pages {
            let s = AppState {
                page: current,
                ..AppState::default()
            };
            let shown = present(&s).app.page;
            for candidate in pages {
                assert_eq!(Page::from(candidate) == shown, candidate == current);
            }
            assert_eq!(st::Page::from(shown), current);
        }
    }

    #[test]
    fn event_keys_are_unique_and_stable() {
        let e = DiagnosticEntry {
            timestamp: datetime!(2026-11-28 12:00 UTC),
            severity: Severity::Info,
            area: "a".into(),
            message: "m".into(),
        };
        let keys = event_keys(&[e.clone(), e.clone()]);
        assert_ne!(keys[0], keys[1]);
        assert_eq!(event_keys(std::slice::from_ref(&e))[0], keys[0]);
    }
}
