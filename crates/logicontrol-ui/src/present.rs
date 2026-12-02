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
    DiagnosticEntry, GameProfileInfo, ImportAction as WireImportAction, ImportConflictPolicy,
    RecentApplicationInfo, WheelControlInfo, WheelTuningSettings,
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
use crate::{
    AxisRow, BrokerStatus, ButtonTile, ChangeGroupRow, ChangeItemRow, ConfirmRequest, ContentState,
    DetailRow, EditorStatus, EventRow, ImportAction, ImportEntryRow, ImportPolicy, ImportPreview,
    InfoMessage, LaunchFailure, MessageKind, Page, ProfileRow, ProviderLine, ProviderStatus,
    RecentAppRow, SessionInfo, SeverityFilter, ThemeMode, TuningValues, WheelRow,
};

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
    pub editor: crate::ProfileEditor,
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

// ---- enum mapping ------------------------------------------------------------

pub fn page(p: st::Page) -> Page {
    match p {
        st::Page::Overview => Page::Overview,
        st::Page::Wheel => Page::Wheel,
        st::Page::Profiles => Page::Profiles,
        st::Page::InputTest => Page::InputTest,
        st::Page::Diagnostics => Page::Diagnostics,
        st::Page::Settings => Page::Settings,
    }
}

pub fn page_from(p: Page) -> st::Page {
    match p {
        Page::Overview => st::Page::Overview,
        Page::Wheel => st::Page::Wheel,
        Page::Profiles => st::Page::Profiles,
        Page::InputTest => st::Page::InputTest,
        Page::Diagnostics => st::Page::Diagnostics,
        Page::Settings => st::Page::Settings,
    }
}

pub fn kind(k: st::MessageKind) -> MessageKind {
    match k {
        st::MessageKind::Info => MessageKind::Info,
        st::MessageKind::Success => MessageKind::Success,
        st::MessageKind::Warning => MessageKind::Warning,
        st::MessageKind::Error => MessageKind::Error,
    }
}

pub fn theme(mode: prefs::ThemeMode) -> ThemeMode {
    match mode {
        prefs::ThemeMode::System => ThemeMode::System,
        prefs::ThemeMode::Light => ThemeMode::Light,
        prefs::ThemeMode::Dark => ThemeMode::Dark,
    }
}

pub fn theme_from(mode: ThemeMode) -> prefs::ThemeMode {
    match mode {
        ThemeMode::System => prefs::ThemeMode::System,
        ThemeMode::Light => prefs::ThemeMode::Light,
        ThemeMode::Dark => prefs::ThemeMode::Dark,
    }
}

pub fn severity_filter(f: st::SeverityFilter) -> SeverityFilter {
    match f {
        st::SeverityFilter::All => SeverityFilter::All,
        st::SeverityFilter::WarningsAndErrors => SeverityFilter::WarningsAndErrors,
        st::SeverityFilter::ErrorsOnly => SeverityFilter::ErrorsOnly,
    }
}

pub fn severity_filter_from(f: SeverityFilter) -> st::SeverityFilter {
    match f {
        SeverityFilter::All => st::SeverityFilter::All,
        SeverityFilter::WarningsAndErrors => st::SeverityFilter::WarningsAndErrors,
        SeverityFilter::ErrorsOnly => st::SeverityFilter::ErrorsOnly,
    }
}

pub fn policy_from(p: ImportPolicy) -> ImportConflictPolicy {
    match p {
        ImportPolicy::Skip => ImportConflictPolicy::Skip,
        ImportPolicy::Replace => ImportConflictPolicy::Replace,
    }
}

fn severity_kind(severity: Severity) -> MessageKind {
    match severity {
        Severity::Trace | Severity::Info => MessageKind::Info,
        Severity::Warning => MessageKind::Warning,
        Severity::Error => MessageKind::Error,
    }
}

// ---- header and status ----------------------------------------------------------

/// Broker status, status title, detail and kind shared by the header, the
/// Overview page and the Diagnostics health card.
pub fn status(s: &AppState) -> (BrokerStatus, String, String, MessageKind) {
    match &s.connection {
        Connection::Connecting => (
            BrokerStatus::Starting,
            strings::STATUS_STARTING.into(),
            strings::STATUS_STARTING_DETAIL.into(),
            MessageKind::Info,
        ),
        Connection::Stopped => (
            BrokerStatus::Stopped,
            strings::STATUS_STOPPED.into(),
            s.host
                .note
                .clone()
                .unwrap_or_else(|| strings::STATUS_STOPPED_DETAIL.into()),
            MessageKind::Info,
        ),
        Connection::Lost(e) => (
            BrokerStatus::ConnectionLost,
            strings::STATUS_CONNECTION_LOST.into(),
            strings::connection_lost_detail(e),
            MessageKind::Warning,
        ),
        Connection::LaunchFailed(_) => (
            BrokerStatus::LaunchFailed,
            strings::STATUS_LAUNCH_FAILED.into(),
            strings::STATUS_LAUNCH_FAILED_DETAIL.into(),
            MessageKind::Error,
        ),
        Connection::VersionMismatch { major, minor } => (
            BrokerStatus::Incompatible,
            strings::STATUS_VERSION_MISMATCH.into(),
            strings::version_mismatch(*major, *minor),
            MessageKind::Error,
        ),
        Connection::NotOwnedByUser => (
            BrokerStatus::Incompatible,
            strings::STATUS_NOT_OWNED.into(),
            strings::STATUS_NOT_OWNED_DETAIL.into(),
            MessageKind::Error,
        ),
        Connection::Connected => {
            let Some(o) = &s.overview else {
                return (
                    BrokerStatus::Running,
                    strings::STATUS_LOADING.into(),
                    strings::STATUS_STARTING_DETAIL.into(),
                    MessageKind::Info,
                );
            };
            let (title, detail, kind) = if o.emergency_stop_latched {
                (
                    strings::STATUS_EMERGENCY_STOP.to_owned(),
                    strings::STATUS_EMERGENCY_STOP_DETAIL.to_owned(),
                    MessageKind::Error,
                )
            } else {
                match s.selected_wheel() {
                    Some(w) if w.is_ready => (
                        strings::wheel_ready(&w.display_name),
                        strings::STATUS_READY_DETAIL.to_owned(),
                        MessageKind::Success,
                    ),
                    Some(w) => (
                        strings::lifecycle_text(w.lifecycle_state).to_owned(),
                        strings::friendly_reason(w.lifecycle_reason).to_owned(),
                        MessageKind::Warning,
                    ),
                    None if o.wheels.iter().filter(|w| w.device_id.is_some()).count() > 1 => (
                        strings::STATUS_CHOOSE_WHEEL.to_owned(),
                        strings::STATUS_CHOOSE_WHEEL_DETAIL.to_owned(),
                        MessageKind::Warning,
                    ),
                    None => match o.wheels.iter().find(|w| w.device_id.is_some()) {
                        // One connected wheel that cannot be selected (for
                        // example an ambiguous identity): its own state.
                        Some(w) => (
                            strings::lifecycle_text(w.lifecycle_state).to_owned(),
                            strings::friendly_reason(w.lifecycle_reason).to_owned(),
                            MessageKind::Warning,
                        ),
                        None => (
                            strings::STATUS_NO_WHEEL.to_owned(),
                            strings::STATUS_NO_WHEEL_DETAIL.to_owned(),
                            MessageKind::Info,
                        ),
                    },
                }
            };
            (BrokerStatus::Running, title, detail, kind)
        }
    }
}

fn app(s: &AppState) -> AppView {
    let (broker_status, title, _, status_kind) = status(s);
    let latched = s
        .overview
        .as_ref()
        .is_some_and(|o| o.emergency_stop_latched)
        && s.connection.is_connected();
    let active_profile_text = match (&s.overview, s.connection.is_connected()) {
        (Some(o), true) => strings::active_profile(
            o.active_profile_name
                .as_deref()
                .unwrap_or(strings::WHEEL_DEFAULT),
        ),
        _ => String::new(),
    };
    AppView {
        page: page(s.page),
        broker_status,
        status_text: ss(title),
        status_kind,
        active_profile_text: ss(active_profile_text),
        emergency_stop_latched: latched,
        // Emergency Stop is always clickable (harmless without a broker);
        // Reset needs a live connection.
        emergency_stop_available: !latched || s.connection.is_connected(),
        messages: s
            .messages
            .iter()
            .map(|m| InfoMessage {
                key: ss(&m.key),
                kind: kind(m.kind),
                title: ss(&m.title),
                text: ss(&m.text),
                action_label: ss(match m.action {
                    Some(st::MessageAction::RetryLaunch) => strings::RETRY,
                    Some(st::MessageAction::StartBroker) => strings::START_BROKER,
                    Some(st::MessageAction::OpenDiagnostics) => strings::OPEN_DIAGNOSTICS,
                    Some(st::MessageAction::SetupDetails) => strings::DETAILS,
                    None => "",
                }),
            })
            .collect(),
        confirm: confirm(s),
        confirm_details: confirm_details(s).iter().map(ss).collect(),
        confirm_details_expanded: s.confirm.as_ref().is_some_and(|c| c.details_expanded),
        busy: s.is_busy(),
        nav_collapsed: s.preferences.nav_collapsed,
        soft_stop_note: ss(soft_stop_note(s)),
    }
}

/// The note shown next to the soft-stop controls when the connected broker
/// runs without soft stop (the setting would have no effect).
pub fn soft_stop_note(s: &AppState) -> &'static str {
    let off =
        s.connection.is_connected() && s.broker_info.as_ref().is_some_and(|i| !i.soft_stop_enabled);
    if off { strings::SOFT_STOP_NOTE } else { "" }
}

fn confirm(s: &AppState) -> ConfirmRequest {
    let Some(c) = &s.confirm else {
        return ConfirmRequest::default();
    };
    let (title, message, accept, alternate, cancel, destructive) = match &c.subject {
        st::ConfirmSubject::ResetEmergencyStop => (
            strings::CONFIRM_RESET_TITLE.to_owned(),
            strings::CONFIRM_RESET_MESSAGE.to_owned(),
            strings::CONFIRM_RESET_ACCEPT,
            "",
            strings::CONFIRM_RESET_CANCEL,
            true,
        ),
        st::ConfirmSubject::DeleteProfile { name, .. } => (
            strings::CONFIRM_DELETE_TITLE.to_owned(),
            strings::confirm_delete_profile(name),
            strings::DELETE,
            "",
            strings::CANCEL,
            true,
        ),
        st::ConfirmSubject::RemoveWheel { name, .. } => (
            strings::CONFIRM_REMOVE_TITLE.to_owned(),
            strings::confirm_remove_wheel(name),
            strings::REMOVE,
            "",
            strings::CANCEL,
            true,
        ),
        st::ConfirmSubject::StopBroker => (
            strings::CONFIRM_STOP_TITLE.to_owned(),
            strings::CONFIRM_STOP_MESSAGE.to_owned(),
            strings::CONFIRM_STOP_ACCEPT,
            "",
            strings::CONFIRM_STOP_CANCEL,
            true,
        ),
        st::ConfirmSubject::UnsavedChanges { .. } => (
            strings::CONFIRM_UNSAVED_TITLE.to_owned(),
            strings::CONFIRM_UNSAVED_MESSAGE.to_owned(),
            strings::SAVE,
            strings::DISCARD,
            strings::CANCEL,
            false,
        ),
        st::ConfirmSubject::RestartBroker { active_effects } => (
            strings::CONFIRM_RESTART_TITLE.to_owned(),
            if *active_effects {
                strings::CONFIRM_RESTART_MESSAGE_ACTIVE
            } else {
                strings::CONFIRM_RESTART_MESSAGE
            }
            .to_owned(),
            strings::CONFIRM_RESTART_ACCEPT,
            "",
            strings::CONFIRM_RESTART_CANCEL,
            *active_effects,
        ),
        st::ConfirmSubject::Setup(action) => match action {
            SetupAction::Install => (
                strings::CONFIRM_INSTALL_TITLE.to_owned(),
                strings::CONFIRM_INSTALL_MESSAGE.to_owned(),
                strings::CONFIRM_INSTALL_ACCEPT,
                "",
                strings::CANCEL,
                false,
            ),
            SetupAction::Repair => (
                strings::CONFIRM_REPAIR_TITLE.to_owned(),
                strings::CONFIRM_REPAIR_MESSAGE.to_owned(),
                strings::CONFIRM_REPAIR_ACCEPT,
                "",
                strings::CANCEL,
                false,
            ),
            SetupAction::Replace => (
                strings::CONFIRM_REPLACE_TITLE.to_owned(),
                strings::CONFIRM_REPLACE_MESSAGE.to_owned(),
                strings::CONFIRM_REPLACE_ACCEPT,
                "",
                strings::CANCEL,
                true,
            ),
            SetupAction::Uninstall => (
                strings::CONFIRM_UNINSTALL_TITLE.to_owned(),
                strings::CONFIRM_UNINSTALL_MESSAGE.to_owned(),
                strings::CONFIRM_UNINSTALL_ACCEPT,
                "",
                strings::CANCEL,
                true,
            ),
        },
    };
    ConfirmRequest {
        open: true,
        token: ss(&c.token),
        title: ss(title),
        message: ss(message),
        details: Default::default(),
        accept_label: ss(accept),
        alternate_label: ss(alternate),
        cancel_label: ss(cancel),
        destructive,
    }
}

/// The "What will change" bullets of the open confirmation (setup actions
/// only; empty otherwise).
pub fn confirm_details(s: &AppState) -> Vec<String> {
    let mut lines = match s.confirm.as_ref().map(|c| &c.subject) {
        Some(st::ConfirmSubject::Setup(action)) => strings::confirm_setup_details(
            *action,
            s.provider
                .status
                .as_ref()
                .map_or(&[][..], |p| p.foreign.as_slice()),
        ),
        _ => Vec::new(),
    };
    // Rows are keyed by their text: drop repeats.
    let mut seen = std::collections::HashSet::new();
    lines.retain(|l| seen.insert(l.clone()));
    lines
}

fn overview(s: &AppState) -> OverviewView {
    let (_, title, detail, status_kind) = status(s);
    let launch_failure = match &s.connection {
        Connection::LaunchFailed(f) => LaunchFailure {
            executable_path: ss(&f.executable_path),
            exit_code: ss(f.exit_code.map(strings::exit_code).unwrap_or_default()),
            error_text: ss(&f.error),
        },
        _ => LaunchFailure::default(),
    };
    let live = s.overview.as_ref().filter(|_| s.connection.is_connected());
    let session = match live {
        Some(o) => SessionInfo {
            application: ss(o
                .active_application_name
                .as_deref()
                .filter(|n| !n.trim().is_empty())
                .unwrap_or(strings::NO_GAME)),
            profile: ss(o
                .active_profile_name
                .as_deref()
                .unwrap_or(strings::WHEEL_DEFAULT)),
            steering_range: ss(strings::degrees(o.active_settings.range_degrees)),
            overall_strength: ss(strings::percent(o.active_settings.master_percent)),
            game_active: o.provider_session_count > 0,
        },
        None => SessionInfo {
            application: ss(strings::NO_GAME),
            profile: ss(strings::WHEEL_DEFAULT),
            steering_range: ss(strings::NOT_AVAILABLE),
            overall_strength: ss(strings::NOT_AVAILABLE),
            game_active: false,
        },
    };
    let automatic = live.is_none_or(|o| o.pinned_device_id.is_none());
    let wheel_name = s
        .selected_wheel()
        .filter(|_| live.is_some())
        .map(|w| w.display_name.clone())
        .unwrap_or_default();
    let detail_text = if automatic {
        strings::selection_automatic(if wheel_name.is_empty() {
            strings::NONE_YET
        } else {
            &wheel_name
        })
    } else {
        strings::selection_manual(&wheel_name)
    };
    OverviewView {
        status_title: ss(title),
        status_detail: ss(detail),
        status_kind,
        launch_failure,
        session,
        selection_automatic: automatic,
        active_wheel_name: ss(wheel_name),
        selection_detail: ss(detail_text),
    }
}

// ---- wheel page ------------------------------------------------------------------

fn content_base(s: &AppState) -> Option<ContentState> {
    match &s.connection {
        Connection::Connecting => Some(ContentState::Loading),
        Connection::Connected if s.overview.is_none() => Some(ContentState::Loading),
        Connection::Connected => None,
        _ => Some(ContentState::BrokerStopped),
    }
}

/// Maps a wheel record to its list row.
pub fn wheel_row(info: &WheelControlInfo) -> WheelRow {
    let connected = info.device_id.is_some();
    let conflict = info.identity_status == WheelIdentityStatus::Conflicting;
    let (status, status_kind) = if conflict {
        (strings::WHEEL_CONFLICT, MessageKind::Error)
    } else if connected && info.is_ready {
        (strings::WHEEL_CONNECTED_READY, MessageKind::Success)
    } else if connected {
        (
            strings::lifecycle_text(info.lifecycle_state),
            MessageKind::Warning,
        )
    } else {
        (strings::WHEEL_SAVED_DISCONNECTED, MessageKind::Info)
    };
    let opt = |value: &Option<String>| ss(value.as_deref().unwrap_or(strings::NOT_AVAILABLE));
    WheelRow {
        key: ss(info.configuration_id.to_string()),
        display_name: ss(&info.display_name),
        status_text: ss(status),
        status_kind,
        connected,
        ready: info.is_ready,
        active: info.is_selected,
        identity_conflict: conflict,
        model_name: ss(strings::model_name(info.model)),
        presented_pid: ss(if info.presented_product_id == 0 {
            strings::NOT_AVAILABLE.to_owned()
        } else {
            strings::hex_id(info.presented_product_id)
        }),
        revision: ss(if info.version_number == 0 {
            strings::NOT_AVAILABLE.to_owned()
        } else {
            strings::revision(info.version_number)
        }),
        driver_service: opt(&info.driver_service),
        driver_provider: opt(&info.driver_provider),
        driver_inf: opt(&info.driver_inf_path),
        input_report: ss(strings::report_bytes(info.input_report_len)),
        output_report: ss(strings::report_bytes(info.output_report_len)),
        feature_report: ss(strings::report_bytes(info.feature_report_len)),
        device_path: ss(&info.device_path),
    }
}

pub fn tuning(t: &WheelTuningSettings) -> TuningValues {
    TuningValues {
        range_degrees: t.range_degrees,
        master_percent: t.master_percent,
        idle_centering_percent: t.idle_autocenter_percent,
        soft_stop_enabled: t.soft_stop_enabled,
        soft_stop_percent: t.soft_stop_percent,
        periodic_percent: t.periodic_percent,
        spring_percent: t.spring_percent,
        damper_percent: t.damper_percent,
        friction_percent: t.friction_percent,
    }
}

pub fn limits(wheel: Option<&WheelControlInfo>) -> Limits {
    match wheel {
        Some(w) => Limits {
            min: w.minimum_range_degrees,
            max: w.maximum_range_degrees,
            step: 10,
            discrete: w.discrete_ranges.clone(),
            labels: w
                .discrete_ranges
                .iter()
                .map(|r| ss(strings::degrees(*r)))
                .collect(),
        },
        None => Limits {
            min: 40,
            max: 900,
            step: 10,
            ..Limits::default()
        },
    }
}

fn editable(s: &AppState) -> bool {
    s.connection.is_connected()
        && s.edited_wheel()
            .is_some_and(|w| w.identity_status == WheelIdentityStatus::Confirmed)
}

fn saved_text(status: &SaveStatus) -> SharedString {
    ss(if *status == SaveStatus::Saved {
        strings::SAVED
    } else {
        ""
    })
}

fn wheel(s: &AppState) -> WheelView {
    let content_state = content_base(s).unwrap_or(if s.wheels().is_empty() {
        ContentState::NoWheel
    } else {
        ContentState::Ready
    });
    let edited = s.edited_wheel();
    let edited_index = s
        .workspace
        .wheel
        .and_then(|id| s.wheels().iter().position(|w| w.configuration_id == id))
        .map_or(-1, |i| i as i32);
    let connected = edited.is_some_and(|w| w.device_id.is_some());
    let o = s.overview.as_ref();
    let editor = &s.wheel_editor;
    let issue = reduce::wheel_default_issue(s);
    let apply_on_save = edited.is_some_and(|w| w.is_selected && w.is_ready)
        && o.is_some_and(|o| o.provider_session_count == 0);
    WheelView {
        content_state,
        wheels: s.wheels().iter().map(wheel_row).collect(),
        edited_index,
        edited_is_active: edited.is_some_and(|w| w.is_selected),
        selection_automatic: o.is_none_or(|o| o.pinned_device_id.is_none()),
        can_remove: s.connection.is_connected() && edited.is_some() && !connected,
        remove_hint: ss(if !s.connection.is_connected() {
            strings::REMOVE_HINT_BROKER
        } else if connected {
            strings::REMOVE_HINT_CONNECTED
        } else {
            strings::REMOVE_HINT_DISCONNECTED
        }),
        identity_warning: ss(strings::IDENTITY_WARNING),
        details_expanded: s.workspace.details_expanded,
        tuning: tuning(&editor.draft),
        limits: limits(edited),
        editor: EditorStatus {
            enabled: editable(s) && editor.loaded.is_some(),
            dirty: editor.is_dirty(),
            busy: matches!(editor.save, SaveStatus::Saving(_)),
            apply_on_save,
            can_save: issue.is_none(),
            saved_text: saved_text(&editor.save),
            error_text: ss(match (&editor.save, &issue) {
                (SaveStatus::Failed(t), _) => t.clone(),
                (_, Some(i)) => strings::error_kind_text(i.kind).to_owned(),
                _ => String::new(),
            }),
        },
        advanced_expanded: s.preferences.advanced_expanded,
    }
}

// ---- profiles page ------------------------------------------------------------------

/// One or two upper-case initials for the icon placeholder.
pub fn monogram(name: &str) -> String {
    name.split(|c: char| !c.is_alphanumeric())
        .filter_map(|w| w.chars().next())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect()
}

/// Recent-application search (product name, publisher or executable name,
/// case-insensitive; blank matches everything).
pub fn matches_search(app: &RecentApplicationInfo, search: &str) -> bool {
    let needle = search.trim().to_lowercase();
    needle.is_empty()
        || app.product_name.to_lowercase().contains(&needle)
        || app.publisher.to_lowercase().contains(&needle)
        || document::file_name(&app.executable_path)
            .to_lowercase()
            .contains(&needle)
}

fn local_time(t: OffsetDateTime, s: &AppState) -> OffsetDateTime {
    t.to_offset(s.utc_offset)
}

fn last_seen(t: OffsetDateTime, s: &AppState) -> String {
    let local = local_time(t, s);
    let today = local_time(s.now, s).date();
    if local.date() == today {
        local
            .format(format_description!("[hour]:[minute]"))
            .map(|t| strings::today_at(&t))
            .unwrap_or_default()
    } else {
        local
            .format(format_description!(
                "[day] [month repr:short], [hour]:[minute]"
            ))
            .unwrap_or_default()
    }
}

fn profile_row(p: &GameProfileInfo, dirty: bool, active: bool) -> ProfileRow {
    ProfileRow {
        key: ss(p.id.to_string()),
        name: ss(&p.name),
        publisher: ss(if p.publisher.is_empty() {
            document::file_name(&p.executable_path)
        } else {
            &p.publisher
        }),
        monogram: ss(monogram(if p.product_name.is_empty() {
            &p.name
        } else {
            &p.product_name
        })),
        icon: slint::Image::default(),
        has_icon: false,
        icon_key: ss(&p.executable_path),
        dirty,
        active,
    }
}

fn issue_text(kind: ErrorKind, target: FieldTarget) -> &'static str {
    match (kind, target) {
        (ErrorKind::TextTooLong, FieldTarget::Name) => strings::NAME_TOO_LONG,
        (kind, _) => strings::error_kind_text(kind),
    }
}

fn profiles(s: &AppState) -> ProfilesView {
    let set = s.profile_set();
    // Loading only for the first set. Switching wheels keeps the page (with
    // empty lists until the new set arrives): replacing it with the loading
    // card destroyed the page, the wheel selector included, and reset the
    // scroll position.
    let content_state = content_base(s).unwrap_or(if s.wheels().is_empty() {
        ContentState::NoWheel
    } else if set.is_none() && !s.workspace.switching {
        ContentState::Loading
    } else {
        ContentState::Ready
    });
    let o = s.overview.as_ref().filter(|_| s.connection.is_connected());
    let edited = s.edited_wheel();
    let editor = s.profile_editor.as_ref();
    let active_exe = o
        .and_then(|o| o.active_executable_path.as_deref())
        .filter(|_| edited.is_some_and(|w| w.is_selected));

    let mut rows: Vec<ProfileRow> = set
        .map(|set| {
            set.profiles
                .iter()
                .map(|p| {
                    let dirty = editor.is_some_and(|e| e.id == Some(p.id) && e.is_dirty());
                    let active =
                        active_exe.is_some_and(|a| a.eq_ignore_ascii_case(&p.executable_path));
                    let mut row = profile_row(p, dirty, active);
                    if let Some(e) = editor.filter(|e| e.id == Some(p.id)) {
                        row.name = ss(&e.draft.name);
                    }
                    row
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some(e) = editor.filter(|e| e.is_new()) {
        rows.push(ProfileRow {
            key: SharedString::default(),
            name: ss(&e.draft.name),
            publisher: ss(&e.draft.publisher),
            monogram: ss(monogram(&e.draft.name)),
            icon: slint::Image::default(),
            has_icon: false,
            icon_key: ss(&e.draft.executable_path),
            dirty: true,
            active: false,
        });
    }
    let selected_index = match editor {
        Some(e) => {
            let key = e.id.map(|id| id.to_string()).unwrap_or_default();
            rows.iter()
                .position(|r| r.key == key.as_str())
                .map_or(-1, |i| i as i32)
        }
        None => -1,
    };

    let issues = reduce::profile_issues(s);
    let field_error = |target: FieldTarget| {
        issues
            .iter()
            .find(|i| reduce::field_target(&i.field) == target)
            .map(|i| issue_text(i.kind, target))
            .unwrap_or("")
    };
    let editor_view = match editor {
        Some(e) => crate::ProfileEditor {
            open: true,
            is_new: e.is_new(),
            name: ss(&e.draft.name),
            name_error: ss(field_error(FieldTarget::Name)),
            executable_path: ss(&e.draft.executable_path),
            executable_error: ss(field_error(FieldTarget::Executable)),
            product_name: ss(&e.draft.product_name),
            publisher: ss(&e.draft.publisher),
            monogram: ss(monogram(if e.draft.product_name.is_empty() {
                &e.draft.name
            } else {
                &e.draft.product_name
            })),
        },
        None => crate::ProfileEditor::default(),
    };
    let editor_status = match editor {
        Some(e) => EditorStatus {
            enabled: editable(s) && set.is_some(),
            dirty: e.is_dirty(),
            busy: matches!(e.save, SaveStatus::Saving(_)),
            apply_on_save: active_exe.is_some_and(|a| {
                !e.draft.executable_path.is_empty()
                    && a.eq_ignore_ascii_case(&e.draft.executable_path)
            }),
            can_save: reduce::can_save_profile(s),
            saved_text: saved_text(&e.save),
            error_text: ss(match &e.save {
                SaveStatus::Failed(t) => t.as_str(),
                _ => field_error(FieldTarget::Settings),
            }),
        },
        None => EditorStatus::default(),
    };

    let has_profile = |path: &str| {
        set.is_some_and(|set| {
            set.profiles
                .iter()
                .any(|p| p.executable_path.eq_ignore_ascii_case(path))
        })
    };
    let recent_apps: Vec<RecentAppRow> = s
        .workspace
        .recent
        .iter()
        .filter(|a| matches_search(a, &s.workspace.recent_search))
        .map(|a| RecentAppRow {
            key: ss(&a.executable_path),
            product_name: ss(if a.product_name.is_empty() {
                document::file_name(&a.executable_path)
            } else {
                &a.product_name
            }),
            publisher: ss(&a.publisher),
            executable_name: ss(document::file_name(&a.executable_path)),
            last_seen: ss(last_seen(a.last_seen_at, s)),
            monogram: ss(monogram(&a.product_name)),
            icon: slint::Image::default(),
            has_icon: false,
            icon_key: ss(&a.executable_path),
            has_profile: has_profile(&a.executable_path),
        })
        .collect();
    let recent_selected_index = s
        .workspace
        .recent_selected
        .as_deref()
        .and_then(|k| recent_apps.iter().position(|r| r.key == k))
        .map_or(-1, |i| i as i32);

    let (import_preview, import_entries) = import(s);
    ProfilesView {
        content_state,
        wheel_names: s.wheels().iter().map(|w| ss(&w.display_name)).collect(),
        wheel_index: s
            .workspace
            .wheel
            .and_then(|id| s.wheels().iter().position(|w| w.configuration_id == id))
            .map_or(-1, |i| i as i32),
        wheel_detail: ss(if edited.is_some_and(|w| w.device_id.is_none()) {
            strings::PROFILE_WHEEL_DISCONNECTED
        } else {
            strings::PROFILE_WHEEL_DETAIL
        }),
        profiles: rows,
        selected_index,
        editor: editor_view,
        tuning: tuning(&editor.map(|e| e.draft.settings).unwrap_or_default()),
        limits: limits(edited),
        editor_status,
        advanced_expanded: s.preferences.advanced_expanded,
        recent_apps,
        recent_search: ss(&s.workspace.recent_search),
        recent_selected_index,
        export_include_paths: s.preferences.export_include_paths,
        import_preview,
        import_entries,
    }
}

fn import(s: &AppState) -> (ImportPreview, Vec<ImportEntryRow>) {
    let Some(flow) = &s.import else {
        return (ImportPreview::default(), Vec::new());
    };
    let existing_name = |path: &str| {
        s.profile_set().and_then(|set| {
            set.profiles
                .iter()
                .find(|p| p.executable_path.eq_ignore_ascii_case(path))
                .map(|p| p.name.clone())
        })
    };
    let rows: Vec<ImportEntryRow> = match &flow.summary {
        Some(summary) => summary
            .entries
            .iter()
            .map(|e| {
                let doc = flow.document.profiles.get(e.index as usize);
                let executable = if e.executable_path.is_empty() {
                    doc.map(|d| d.executable_name.clone()).unwrap_or_default()
                } else {
                    e.executable_path.clone()
                };
                let (action, reason) = match e.action {
                    WireImportAction::Add => (ImportAction::Add, String::new()),
                    WireImportAction::Skip => {
                        (ImportAction::Skip, strings::IMPORT_REASON_KEEP.to_owned())
                    }
                    WireImportAction::Replace => (
                        ImportAction::Replace,
                        strings::import_reason_replace(
                            existing_name(&e.executable_path)
                                .as_deref()
                                .unwrap_or(&e.name),
                        ),
                    ),
                    WireImportAction::Reject => (
                        ImportAction::Reject,
                        match e.issue.as_ref().map(|i| i.kind) {
                            Some(ErrorKind::PathRequired) => {
                                strings::IMPORT_NEEDS_RELINK.to_owned()
                            }
                            Some(kind) => strings::error_kind_text(kind).to_owned(),
                            None => strings::error_kind_text(ErrorKind::Unspecified).to_owned(),
                        },
                    ),
                };
                ImportEntryRow {
                    key: ss(e.index.to_string()),
                    name: ss(&e.name),
                    executable: ss(executable),
                    action,
                    reason: ss(reason),
                }
            })
            .collect(),
        None => Vec::new(),
    };
    let count = |a: ImportAction| rows.iter().filter(|r| r.action == a).count();
    let summary = if let Some(error) = &flow.error {
        error.clone()
    } else if flow.summary.is_none() {
        strings::IMPORT_CHECKING.to_owned()
    } else {
        strings::import_summary(
            count(ImportAction::Add),
            count(ImportAction::Replace),
            count(ImportAction::Skip),
            count(ImportAction::Reject),
        )
    };
    (
        ImportPreview {
            open: true,
            file_name: ss(&flow.file_name),
            policy: match flow.policy {
                ImportConflictPolicy::Skip => ImportPolicy::Skip,
                ImportConflictPolicy::Replace => ImportPolicy::Replace,
            },
            summary: ss(summary),
            can_import: reduce::can_commit(flow) && s.connection.is_connected(),
            busy: flow.phase != ImportPhase::Preview,
        },
        rows,
    )
}

// ---- input test ----------------------------------------------------------------------

fn force_block_text(block: ForceBlock) -> &'static str {
    match block {
        ForceBlock::NotConnected => strings::FORCE_DISABLED_BROKER,
        ForceBlock::NoWheel => strings::FORCE_DISABLED_NO_WHEEL,
        ForceBlock::NotReady => strings::FORCE_DISABLED_NOT_READY,
        ForceBlock::IdentityConflict => strings::FORCE_DISABLED_CONFLICT,
        ForceBlock::GameConnected => strings::FORCE_DISABLED_GAME,
        ForceBlock::EmergencyStop => strings::FORCE_DISABLED_ESTOP,
    }
}

fn input_view(s: &AppState) -> InputView {
    let i = &s.input;
    let ready_wheel = s.selected_wheel().is_some_and(|w| w.is_ready)
        && s.overview.as_ref().is_some_and(|o| o.device_ready);
    let content_state = content_base(s).unwrap_or(if !ready_wheel {
        ContentState::NoWheel
    } else if matches!(i.monitor, MonitorPhase::Starting(_))
        || (i.monitor == MonitorPhase::Running && i.snapshot.is_none())
    {
        ContentState::Loading
    } else {
        ContentState::Ready
    });
    let range = s
        .overview
        .as_ref()
        .map_or(900, |o| o.active_settings.range_degrees);
    let axes = i
        .snapshot
        .as_ref()
        .map_or(&[][..], |snap| snap.axes.as_slice());
    let steering = axes
        .iter()
        .find(|a| (a.usage_page, a.usage) == input::STEERING);
    let degrees = steering.map_or(0.0, |a| input::steering_degrees(a.normalized_value, range));
    let hint = match &i.monitor {
        MonitorPhase::Failed(error) => strings::input_error(error),
        _ => match &i.snapshot {
            Some(snap) => input::hint(&i.observations, &snap.axes, snap.error.as_deref()),
            None => strings::INPUT_HINT.to_owned(),
        },
    };
    let observed = steering
        .and_then(|a| {
            i.observations
                .get(&input::axis_key(a.usage_page, a.usage))
                .map(|o| {
                    strings::observed_steering(
                        o.minimum,
                        o.maximum,
                        (a.normalized_value - 0.5).abs(),
                        o.center_spread(),
                    )
                })
        })
        .unwrap_or_else(|| strings::NO_SAMPLES.to_owned());
    let pressed = i
        .snapshot
        .as_ref()
        .map_or(&[][..], |snap| snap.pressed_buttons.as_slice());
    let target = s
        .force
        .held
        .map(|h| h.target)
        .or_else(|| s.selected_wheel().map(st::ForceTarget::of));
    let block = s.force_block();
    InputView {
        content_state,
        hint: ss(hint),
        steering_degrees: degrees as f32,
        steering_text: ss(strings::angle_1(degrees)),
        steering_range_text: ss(strings::of_range(range)),
        axes: axes
            .iter()
            .map(|a| AxisRow {
                key: ss(input::axis_key(a.usage_page, a.usage)),
                name: ss(input::axis_name(a.usage_page, a.usage)),
                normalized: a.normalized_value.clamp(0.0, 1.0) as f32,
                percent_text: ss(strings::percent_1(a.normalized_value.clamp(0.0, 1.0))),
                usage: ss(input::usage_text(a.usage_page, a.usage)),
                raw: ss(a.raw_value.to_string()),
                logical_min: ss(a.logical_minimum.to_string()),
                logical_max: ss(a.logical_maximum.to_string()),
                bar: input::is_bar_axis(a.usage_page, a.usage),
            })
            .collect(),
        buttons: (1..=i.button_count.max(if i.snapshot.is_some() {
            input::MIN_BUTTONS
        } else {
            0
        }))
            .map(|n| ButtonTile {
                number: i32::from(n),
                pressed: pressed.contains(&n),
            })
            .collect(),
        pressed_text: ss(input::pressed_list(pressed)),
        observed_range: ss(observed),
        raw_expanded: s.raw_expanded,
        force_target: ss(target.map_or_else(
            || strings::NO_WHEEL_SELECTED.to_owned(),
            |t| strings::force_target(t.model, t.vendor_id, t.product_id, t.revision),
        )),
        force_test_enabled: block.is_none(),
        force_test_disabled_reason: ss(block.map_or("", force_block_text)),
        force_release_epoch: s.force.release_epoch,
        force_status_text: ss(match s.force.held.map(|h| h.direction) {
            Some(st::HoldDirection::Left) => strings::FORCE_HOLDING_LEFT,
            Some(st::HoldDirection::Right) => strings::FORCE_HOLDING_RIGHT,
            None => "",
        }),
        force_error: ss(s.force.last_error.as_deref().unwrap_or("")),
    }
}

// ---- diagnostics -----------------------------------------------------------------------

fn detail(label: &str, value: impl AsRef<str>) -> DetailRow {
    DetailRow {
        label: ss(label),
        value: ss(value),
    }
}

/// Stable key for an event row: timestamp plus a hash of its text, with an
/// occurrence suffix for identical events.
fn event_keys(events: &[DiagnosticEntry]) -> Vec<String> {
    let mut seen: HashMap<String, u32> = HashMap::new();
    events
        .iter()
        .map(|e| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            e.area.hash(&mut h);
            e.message.hash(&mut h);
            let base = format!("{}-{:016x}", e.timestamp.unix_timestamp_nanos(), h.finish());
            let n = seen.entry(base.clone()).or_insert(0);
            *n += 1;
            if *n == 1 { base } else { format!("{base}#{n}") }
        })
        .collect()
}

fn diagnostics(s: &AppState) -> DiagnosticsView {
    let (_, title, detail_text, health_kind) = status(s);
    let d = &s.diagnostics;
    let snap = d.snapshot.as_ref().filter(|_| s.connection.is_connected());
    let info = s
        .broker_info
        .as_ref()
        .filter(|_| s.connection.is_connected());
    let version = snap
        .map(|x| x.broker_version.clone())
        .or_else(|| info.map(|i| i.version.clone()))
        .unwrap_or_else(|| strings::NOT_AVAILABLE.into());
    let protocol = info.map_or_else(
        || strings::NOT_AVAILABLE.to_owned(),
        |i| format!("{}.{}", i.protocol_major, i.protocol_minor),
    );
    let os = snap.map_or(strings::NOT_AVAILABLE.to_owned(), |x| {
        x.operating_system.clone()
    });
    let mi = match snap.map(|x| x.memory_integrity_enabled) {
        Some(Some(true)) => strings::MEMORY_INTEGRITY_ON,
        Some(Some(false)) => strings::MEMORY_INTEGRITY_OFF,
        _ => strings::MEMORY_INTEGRITY_UNKNOWN,
    };
    let t = snap.map(|x| x.telemetry).unwrap_or_default();
    let counter = |label: &str, v: u64| detail(label, strings::count(v));
    let page = d.events.as_ref().filter(|_| s.connection.is_connected());
    let entries = page.map_or(&[][..], |p| p.entries.as_slice());
    let keys = event_keys(entries);
    let time_format = format_description!("[hour]:[minute]:[second]");
    DiagnosticsView {
        health_title: ss(title),
        health_detail: ss(detail_text),
        health_kind,
        health_details: vec![
            detail(strings::LABEL_BROKER_VERSION, version),
            detail(strings::LABEL_PROTOCOL, protocol),
            detail(strings::LABEL_OS, os),
            detail(strings::LABEL_MEMORY_INTEGRITY, mi),
        ],
        counters: vec![
            counter(strings::LABEL_TICKS, t.ticks),
            counter(strings::LABEL_MISSED, t.missed_deadlines),
            counter(strings::LABEL_OVERRUNS, t.overruns),
            counter(strings::LABEL_COMMANDS, t.commands),
            counter(strings::LABEL_HID_SUBMISSIONS, t.hid_submissions),
            counter(strings::LABEL_HID_COMPLETIONS, t.hid_completions),
            counter(strings::LABEL_WRITE_FAILURES, t.write_failures),
            counter(strings::LABEL_QUEUE_DEPTH, t.maximum_queue_depth),
        ],
        counters_expanded: d.counters_expanded,
        bundle_include_private: s.preferences.bundle_include_private,
        events: entries
            .iter()
            .zip(keys)
            .map(|(e, key)| EventRow {
                key: ss(key),
                time: ss(local_time(e.timestamp, s)
                    .format(time_format)
                    .unwrap_or_default()),
                severity: severity_kind(e.severity),
                severity_text: ss(strings::severity(e.severity)),
                area: ss(&e.area),
                message: ss(&e.message),
            })
            .collect(),
        events_summary: ss(strings::events_summary(
            entries.len(),
            page.map_or(0, |p| p.total_count as usize),
        )),
        severity_filter: severity_filter(d.filter),
        events_loading: d.events_stale && page.is_some(),
    }
}

fn settings(s: &AppState) -> SettingsView {
    let running = s.connection.is_connected();
    SettingsView {
        enable_soft_stop: s.preferences.enable_soft_stop,
        launch_at_sign_in: s.launch_at_sign_in.enabled,
        launch_at_sign_in_error: ss(s.launch_at_sign_in.error.as_deref().unwrap_or("")),
        broker_running: running,
        broker_detail: ss(if running {
            strings::BROKER_RUNNING_DETAIL
        } else {
            strings::BROKER_STOPPED_DETAIL
        }),
        stop_broker_on_exit_only_if_started: s.preferences.stop_broker_on_exit
            == prefs::StopBrokerOnExit::OnlyIfStarted,
        theme_mode: theme(s.preferences.theme_mode),
        version_text: ss(strings::version(env!("CARGO_PKG_VERSION"))),
        license_text: ss(strings::LICENSE),
        project_url: ss(strings::PROJECT_URL),
        issues_url: ss(strings::ISSUES_URL),
    }
}

fn line(key: impl AsRef<str>, label: &str, value: &str, ok: bool) -> ProviderLine {
    ProviderLine {
        key: ss(key),
        label: ss(label),
        value: ss(value),
        ok,
    }
}

fn sentences(prefix: &str, texts: &[String]) -> Vec<ProviderLine> {
    texts
        .iter()
        .enumerate()
        .map(|(i, t)| line(format!("{prefix}{i}"), "", t, false))
        .collect()
}

/// The provider card (Overview) and the provider section (Settings).
pub fn provider(s: &AppState) -> ProviderView {
    let p = &s.provider;
    let info = p.status.as_ref();
    let state = info.map(|i| i.state);
    let (status, title, detail) = match state {
        None => (
            ProviderStatus::Checking,
            strings::PROVIDER_CHECKING.to_owned(),
            String::new(),
        ),
        Some(ProviderState::NotInstalled) => (
            ProviderStatus::NotInstalled,
            strings::PROVIDER_NOT_INSTALLED_TITLE.to_owned(),
            format!(
                "{} {}",
                strings::PROVIDER_INTRO,
                strings::PROVIDER_PERMISSION
            ),
        ),
        Some(ProviderState::Installed) => (
            ProviderStatus::Installed,
            strings::PROVIDER_INSTALLED_TITLE.to_owned(),
            strings::PROVIDER_INSTALLED_DETAIL.to_owned(),
        ),
        Some(ProviderState::NeedsRepair) => (
            ProviderStatus::NeedsRepair,
            strings::PROVIDER_REPAIR_TITLE.to_owned(),
            strings::PROVIDER_REPAIR_DETAIL.to_owned(),
        ),
        Some(ProviderState::ForeignProvider) => (
            ProviderStatus::Foreign,
            strings::PROVIDER_FOREIGN_TITLE.to_owned(),
            strings::PROVIDER_FOREIGN_DETAIL.to_owned(),
        ),
        Some(ProviderState::Unknown) => (
            ProviderStatus::Unknown,
            strings::PROVIDER_UNKNOWN_TITLE.to_owned(),
            strings::PROVIDER_UNKNOWN_DETAIL.to_owned(),
        ),
    };
    let mut lines = Vec::new();
    if let Some(info) = info {
        for a in &info.architectures {
            let label = if a.bits == 32 {
                strings::PROVIDER_BITS_32
            } else {
                strings::PROVIDER_BITS_64
            };
            let value = if a.ready {
                strings::PROVIDER_READY
            } else {
                strings::PROVIDER_NOT_READY
            };
            lines.push(line(format!("arch-{}", a.bits), label, value, a.ready));
        }
        for w in &info.wheels {
            let value = if w.ready {
                strings::PROVIDER_READY
            } else {
                strings::PROVIDER_NOT_READY
            };
            lines.push(line(
                format!("wheel-{}", w.product_id),
                &strings::provider_wheel(&w.model, &w.product_id),
                value,
                w.ready,
            ));
        }
    }
    // Why repair is needed / what is in the way / the read error: the tool's
    // own sentences, preceded by its summary when the state is unusual.
    let reasons = match info {
        Some(i) if i.state == ProviderState::ForeignProvider => sentences("reason-", &i.foreign),
        Some(i) if matches!(i.state, ProviderState::NeedsRepair | ProviderState::Unknown) => {
            // The headline already says "needs repair"; the summary adds
            // something only when the status could not be read.
            let mut all = if i.state == ProviderState::Unknown {
                vec![i.summary.clone()]
            } else {
                Vec::new()
            };
            all.extend(i.details.iter().cloned());
            all.retain(|t| !t.is_empty());
            sentences("reason-", &all)
        }
        _ => Vec::new(),
    };
    let running = p.running.is_some();
    let allowed = |a| !running && reduce::action_allowed(s, a);
    let result = setup_result(p);
    ProviderView {
        status,
        title: ss(title),
        detail: ss(detail),
        leads: matches!(
            state,
            Some(
                ProviderState::NotInstalled
                    | ProviderState::NeedsRepair
                    | ProviderState::ForeignProvider
                    | ProviderState::Unknown
            )
        ),
        lines,
        reasons,
        busy: running,
        busy_text: ss(if running {
            strings::PROVIDER_RUNNING
        } else {
            ""
        }),
        can_install: allowed(SetupAction::Install),
        can_repair: allowed(SetupAction::Repair),
        can_replace: allowed(SetupAction::Replace),
        can_uninstall: allowed(SetupAction::Uninstall),
        can_retry: state == Some(ProviderState::Unknown) && !p.reading,
        details_open: p.details_open,
        has_result: result.has_result,
        result_action: result.action,
        result_text: result.text,
        result_kind: result.kind,
        result_next_step: result.next_step,
        change_groups: result.groups,
        change_items: result.items,
        changes_note: result.note,
        files: result.files,
        conflicts: result.conflicts,
        log_text: result.log,
        log_expanded: p.log_expanded,
    }
}

/// The last setup run as the details view shows it.
#[derive(Default)]
struct SetupResultView {
    has_result: bool,
    action: SharedString,
    text: SharedString,
    kind: MessageKind,
    next_step: SharedString,
    groups: Vec<ChangeGroupRow>,
    items: Vec<ChangeItemRow>,
    note: SharedString,
    files: Vec<ProviderLine>,
    conflicts: Vec<ProviderLine>,
    log: SharedString,
}

/// Builds the details view of the last setup run from the tool's
/// structured result: outcome, change groups (with items for open groups),
/// file locations, conflicts, and the raw messages only as the log.
fn setup_result(p: &st::ProviderFlow) -> SetupResultView {
    let Some((action, outcome)) = &p.last else {
        return SetupResultView::default();
    };
    let (kind, text) = strings::setup_headline(*action, outcome);
    let mut view = SetupResultView {
        has_result: true,
        action: ss(strings::setup_action_name(*action)),
        text: ss(text),
        kind: self::kind(kind),
        next_step: ss(strings::setup_next_step(outcome).unwrap_or("")),
        log: ss(strings::setup_details(outcome).join("\n")),
        ..SetupResultView::default()
    };
    let crate::provider::SetupOutcome::Finished(report) = outcome else {
        return view;
    };
    for group in ChangeGroup::ALL {
        let changes: Vec<_> = report.changes_in(group).collect();
        if changes.is_empty() {
            continue;
        }
        let expanded = p.open_groups.contains(&group);
        view.groups.push(ChangeGroupRow {
            key: ss(group.key()),
            title: ss(strings::change_group_title(group)),
            count_text: ss(strings::entry_count(changes.len())),
            expanded,
        });
        if expanded {
            view.items.extend(changes.iter().enumerate().map(|(i, c)| {
                ChangeItemRow {
                    key: ss(format!("{}-{i}", group.key())),
                    group: ss(group.key()),
                    location: ss(c.key.to_string()),
                    name: ss(c
                        .name
                        .as_deref()
                        .map_or_else(|| strings::WHOLE_KEY.to_owned(), strings::value_name)),
                    note: ss(c.reason.as_deref().unwrap_or("")),
                }
            }));
        }
    }
    if report.changes_omitted > 0 {
        view.note = ss(strings::changes_omitted(report.changes_omitted));
    }
    let files = [
        ("backup", strings::SETUP_LABEL_BACKUP, &report.backup),
        ("record", strings::SETUP_LABEL_RECORD, &report.manifest),
        ("dll-64", strings::SETUP_LABEL_DLL_64, &report.x64_dll),
        ("dll-32", strings::SETUP_LABEL_DLL_32, &report.x86_dll),
    ];
    view.files = files
        .into_iter()
        .filter_map(|(key, label, value)| {
            value
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(|v| line(key, label, v, false))
        })
        .collect();
    let label = if report.exit == crate::provider::SetupExit::Success {
        strings::SETUP_REPLACED
    } else {
        strings::SETUP_IN_THE_WAY
    };
    view.conflicts = report
        .conflicts
        .iter()
        .filter(|c| !c.explanation.is_empty())
        .enumerate()
        .map(|(i, c)| line(format!("conflict-{i}"), label, &c.explanation, false))
        .collect();
    view
}

/// The notification-area icon: tooltip and menu state.
pub fn tray(s: &AppState) -> TrayView {
    let (_, title, _, _) = status(s);
    let connected = s.connection.is_connected();
    let latched = connected
        && s.overview
            .as_ref()
            .is_some_and(|o| o.emergency_stop_latched);
    let profile = match (&s.overview, connected) {
        (Some(o), true) => strings::active_profile(
            o.active_profile_name
                .as_deref()
                .unwrap_or(strings::WHEEL_DEFAULT),
        ),
        _ => String::new(),
    };
    TrayView {
        tooltip: ss(strings::tray_tooltip(&title)),
        status_text: ss(&title),
        profile_text: ss(profile),
        broker_running: connected,
        can_start: !connected && !s.host.launching,
        can_stop: connected && !s.host.stopping,
        latched,
        can_reset: latched,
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

    /// Port of `UiPresentationTests.ApplicationSearchMatchesFriendlyMetadataAndExecutableName`.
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

    /// Port of `UiPresentationTests.SidebarSelectionMatchesTheVisiblePage`:
    /// every state page maps to exactly one Slint page and back.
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
                assert_eq!(page(candidate) == shown, candidate == current);
            }
            assert_eq!(page_from(shown), current);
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
