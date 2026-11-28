// SPDX-License-Identifier: GPL-3.0-or-later

//! Realistic mock data for every page and state, built from the frozen
//! control-plane records (`logicontrol_protocol::control`) so the mock covers
//! the same fields the broker will deliver. No I/O, no broker, no HID.
//!
//! [`install`] fills every global and wires the callbacks to a small
//! in-memory state so the shell can be clicked through with `--mock`. The
//! E2 state model replaces this module; the `present_*` mapping helpers show
//! how records turn into Slint rows.

use std::cell::RefCell;
use std::rc::Rc;

use logicontrol_common::{ConfigurationId, DeviceId, Severity};
use logicontrol_protocol::control::{
    DiagnosticEntry, GameProfileInfo, RecentApplicationInfo, WheelControlInfo, WheelTuningSettings,
};
use logicontrol_protocol::model::{DeviceLifecycleState, WheelIdentityStatus, WheelModel};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use time::OffsetDateTime;
use time::macros::{datetime, format_description};
use uuid::Uuid;

use crate::strings;
use crate::{
    AppState, AxisRow, BrokerStatus, ButtonTile, ConfirmRequest, ContentState, DetailRow,
    DiagnosticsState, EditorStatus, EventRow, ForceDirection, ImportAction, ImportEntryRow,
    ImportPolicy, ImportPreview, InfoMessage, InputTestState, LaunchFailure, MainWindow,
    MessageKind, OverviewState, Page, ProfileEditor, ProfileRow, ProfilesState, RecentAppRow,
    SessionInfo, SettingsState, SeverityFilter, Theme, TuningActions, TuningField, TuningLimits,
    TuningTarget, TuningValues, WheelRow, WheelState,
};

/// Which situation the mock shows. Every page renders in every scenario.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    /// Broker running, Driving Force GT ready and active, a game connected.
    Ready,
    /// Driving Force Pro active: discrete 200°/900° range control.
    DrivingForcePro,
    /// Broker not running.
    BrokerStopped,
    /// LogiControl tried to start the broker and it exited.
    LaunchFailed,
    /// Broker running, no wheel connected or saved.
    NoWheel,
    /// Broker running, wheel list still loading.
    Loading,
    /// Emergency Stop latched.
    EmergencyStop,
    /// A connection matches two saved wheels; inline validation errors shown.
    Conflict,
    /// Ready, with the profile import preview dialog open.
    ImportPreview,
    /// Ready, with the Reset Emergency Stop confirmation open.
    ConfirmDialog,
}

impl Scenario {
    pub const ALL: [Scenario; 10] = [
        Scenario::Ready,
        Scenario::DrivingForcePro,
        Scenario::BrokerStopped,
        Scenario::LaunchFailed,
        Scenario::NoWheel,
        Scenario::Loading,
        Scenario::EmergencyStop,
        Scenario::Conflict,
        Scenario::ImportPreview,
        Scenario::ConfirmDialog,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Scenario::Ready => "ready",
            Scenario::DrivingForcePro => "dfp",
            Scenario::BrokerStopped => "broker-stopped",
            Scenario::LaunchFailed => "launch-failed",
            Scenario::NoWheel => "no-wheel",
            Scenario::Loading => "loading",
            Scenario::EmergencyStop => "emergency-stop",
            Scenario::Conflict => "conflict",
            Scenario::ImportPreview => "import-preview",
            Scenario::ConfirmDialog => "confirm",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name() == name)
    }

    fn broker_running(self) -> bool {
        !matches!(self, Scenario::BrokerStopped | Scenario::LaunchFailed)
    }
}

// ============================================================================
// Mock records
// ============================================================================

const DFGT_CONFIG: Uuid = Uuid::from_u128(0x6f1c_2a10_8d4e_4b7a_9c11_0000_0000_0001);
const G27_CONFIG: Uuid = Uuid::from_u128(0x6f1c_2a10_8d4e_4b7a_9c11_0000_0000_0002);
const DFP_CONFIG: Uuid = Uuid::from_u128(0x6f1c_2a10_8d4e_4b7a_9c11_0000_0000_0003);
const DFGT_GHOST_CONFIG: Uuid = Uuid::from_u128(0x6f1c_2a10_8d4e_4b7a_9c11_0000_0000_0004);

fn dfgt(connected: bool, selected: bool) -> WheelControlInfo {
    WheelControlInfo {
        configuration_id: ConfigurationId(DFGT_CONFIG),
        device_id: DeviceId(if connected { 3 } else { 0 }),
        model: WheelModel::DrivingForceGT,
        display_name: "Driving Force GT".into(),
        vendor_id: 0x046D,
        presented_product_id: if connected { 0xC29A } else { 0 },
        version_number: 0x1326,
        device_path: if connected {
            r"\\?\HID#VID_046D&PID_C29A#7&2b1c3a0e&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}"
                .into()
        } else {
            String::new()
        },
        lifecycle_state: if connected {
            DeviceLifecycleState::Attached
        } else {
            DeviceLifecycleState::Absent
        },
        lifecycle_reason: String::new(),
        is_selected: selected,
        is_ready: connected,
        minimum_range_degrees: 40,
        maximum_range_degrees: 900,
        discrete_ranges: Vec::new(),
        driver_service: Some("HidUsb".into()),
        driver_provider: Some("Microsoft".into()),
        driver_inf_path: Some(r"C:\Windows\INF\input.inf".into()),
        input_report_len: 16,
        output_report_len: 8,
        feature_report_len: 0,
        identity_status: WheelIdentityStatus::Confirmed,
    }
}

fn g27_saved() -> WheelControlInfo {
    WheelControlInfo {
        configuration_id: ConfigurationId(G27_CONFIG),
        device_id: DeviceId(0),
        model: WheelModel::G27,
        display_name: "G27 Racing Wheel".into(),
        vendor_id: 0x046D,
        presented_product_id: 0,
        version_number: 0x1230,
        device_path: String::new(),
        lifecycle_state: DeviceLifecycleState::Absent,
        lifecycle_reason: "selected-device-absent".into(),
        is_selected: false,
        is_ready: false,
        minimum_range_degrees: 40,
        maximum_range_degrees: 900,
        discrete_ranges: Vec::new(),
        driver_service: None,
        driver_provider: None,
        driver_inf_path: None,
        input_report_len: 0,
        output_report_len: 0,
        feature_report_len: 0,
        identity_status: WheelIdentityStatus::Confirmed,
    }
}

fn dfp(connected: bool) -> WheelControlInfo {
    WheelControlInfo {
        configuration_id: ConfigurationId(DFP_CONFIG),
        device_id: DeviceId(if connected { 5 } else { 0 }),
        model: WheelModel::DrivingForcePro,
        display_name: "Driving Force Pro".into(),
        vendor_id: 0x046D,
        presented_product_id: if connected { 0xC298 } else { 0 },
        version_number: 0x0002,
        device_path: if connected {
            r"\\?\HID#VID_046D&PID_C298#6&1f0d27b4&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}"
                .into()
        } else {
            String::new()
        },
        lifecycle_state: if connected {
            DeviceLifecycleState::Attached
        } else {
            DeviceLifecycleState::Absent
        },
        lifecycle_reason: String::new(),
        is_selected: connected,
        is_ready: connected,
        minimum_range_degrees: 200,
        maximum_range_degrees: 900,
        discrete_ranges: vec![200, 900],
        driver_service: Some("HidUsb".into()),
        driver_provider: Some("Microsoft".into()),
        driver_inf_path: Some(r"C:\Windows\INF\input.inf".into()),
        input_report_len: 8,
        output_report_len: 8,
        feature_report_len: 0,
        identity_status: WheelIdentityStatus::Confirmed,
    }
}

fn wheels_for(scenario: Scenario) -> Vec<WheelControlInfo> {
    match scenario {
        Scenario::NoWheel
        | Scenario::Loading
        | Scenario::BrokerStopped
        | Scenario::LaunchFailed => Vec::new(),
        Scenario::DrivingForcePro => vec![dfp(true), dfgt(false, false), g27_saved()],
        Scenario::Conflict => {
            let mut live = dfgt(true, false);
            live.identity_status = WheelIdentityStatus::Conflicting;
            live.is_ready = false;
            live.lifecycle_state = DeviceLifecycleState::Faulted;
            live.lifecycle_reason = "ambiguous-physical-correlation".into();
            let mut ghost = dfgt(false, false);
            ghost.configuration_id = ConfigurationId(DFGT_GHOST_CONFIG);
            ghost.display_name = "Driving Force GT (2)".into();
            vec![live, ghost, g27_saved()]
        }
        _ => vec![dfgt(true, true), g27_saved(), dfp(false)],
    }
}

fn default_tuning(model: WheelModel) -> WheelTuningSettings {
    WheelTuningSettings {
        range_degrees: if model == WheelModel::DrivingForcePro {
            200
        } else {
            900
        },
        master_percent: 85,
        idle_autocenter_percent: 10,
        damper_percent: 80,
        friction_percent: 60,
        ..WheelTuningSettings::DEFAULT
    }
}

fn mock_time(minute: u8, second: u8) -> OffsetDateTime {
    datetime!(2026-11-28 14:00:00 UTC)
        .replace_minute(minute)
        .and_then(|t| t.replace_second(second))
        .unwrap_or(datetime!(2026-11-28 14:00:00 UTC))
}

fn profile(
    n: u128,
    name: &str,
    exe: &str,
    product: &str,
    publisher: &str,
    range: i32,
    master: i32,
) -> GameProfileInfo {
    GameProfileInfo {
        id: Uuid::from_u128(0x9a00_0000_0000_0000_0000_0000_0000_0000 + n),
        wheel_configuration_id: ConfigurationId(DFGT_CONFIG),
        name: name.into(),
        executable_path: exe.into(),
        product_name: product.into(),
        publisher: publisher.into(),
        settings: WheelTuningSettings {
            range_degrees: range,
            master_percent: master,
            ..WheelTuningSettings::DEFAULT
        },
        created_at: mock_time(1, 0),
        updated_at: mock_time(2, 0),
        last_used_at: None,
    }
}

fn mock_profiles() -> Vec<GameProfileInfo> {
    vec![
        profile(
            1,
            "Assetto Corsa",
            r"C:\Program Files (x86)\Steam\steamapps\common\assettocorsa\acs.exe",
            "Assetto Corsa",
            "Kunos Simulazioni",
            900,
            80,
        ),
        profile(
            2,
            "rFactor 2",
            r"D:\Games\rFactor 2\Bin64\rFactor2.exe",
            "rFactor 2",
            "Studio 397",
            540,
            75,
        ),
        profile(
            3,
            "DiRT Rally 2.0",
            r"C:\Program Files (x86)\Steam\steamapps\common\DiRT Rally 2.0\dirtrally2.exe",
            "DiRT Rally 2.0",
            "Codemasters",
            540,
            90,
        ),
        profile(
            4,
            "Euro Truck Simulator 2 — long-haul settings with a deliberately long name",
            r"C:\Program Files (x86)\Steam\steamapps\common\Euro Truck Simulator 2\bin\win_x64\eurotrucks2.exe",
            "Euro Truck Simulator 2",
            "SCS Software",
            900,
            60,
        ),
        profile(
            5,
            "BeamNG.drive",
            r"C:\Program Files (x86)\Steam\steamapps\common\BeamNG.drive\BeamNG.drive.exe",
            "BeamNG.drive",
            "BeamNG GmbH",
            900,
            70,
        ),
        profile(
            6,
            "Live for Speed",
            r"C:\LFS\LFS.exe",
            "Live for Speed",
            "",
            720,
            85,
        ),
    ]
}

fn mock_recent() -> Vec<RecentApplicationInfo> {
    let app = |exe: &str, product: &str, publisher: &str, minute: u8| RecentApplicationInfo {
        executable_path: exe.into(),
        product_name: product.into(),
        publisher: publisher.into(),
        last_seen_at: mock_time(minute, 0),
    };
    vec![
        app(
            r"C:\Program Files (x86)\Steam\steamapps\common\Assetto Corsa Competizione\AC2\Binaries\Win64\AC2-Win64-Shipping.exe",
            "Assetto Corsa Competizione",
            "Kunos Simulazioni",
            40,
        ),
        app(
            r"C:\Program Files (x86)\Steam\steamapps\common\assettocorsa\acs.exe",
            "Assetto Corsa",
            "Kunos Simulazioni",
            31,
        ),
        app(
            r"C:\Program Files (x86)\Steam\steamapps\common\Automobilista 2\AMS2AVX.exe",
            "Automobilista 2",
            "Reiza Studios",
            22,
        ),
        app(
            r"C:\Games\RBR\RichardBurnsRally_SSE.exe",
            "Richard Burns Rally",
            "SCi Games",
            15,
        ),
        app(
            r"C:\Program Files\EA Games\F1 23\F1_23.exe",
            "F1® 23",
            "Electronic Arts",
            9,
        ),
        app(r"D:\Tools\wheeltest\game.exe", "game.exe", "", 2),
    ]
}

fn mock_events() -> Vec<DiagnosticEntry> {
    let event =
        |minute: u8, second: u8, severity: Severity, area: &str, message: &str| DiagnosticEntry {
            timestamp: mock_time(minute, second),
            severity,
            area: area.into(),
            message: message.into(),
        };
    vec![
        event(
            41,
            12,
            Severity::Info,
            "Session",
            "Assetto Corsa connected and took force feedback; profile ‘Assetto Corsa’ applied.",
        ),
        event(
            40,
            58,
            Severity::Warning,
            "Runtime",
            "2 missed mixer deadlines in the last minute (maximum lateness 3.1 ms).",
        ),
        event(
            38,
            3,
            Severity::Info,
            "Device",
            "Driving Force GT is ready (PID C29A, revision 1326).",
        ),
        event(
            37,
            59,
            Severity::Info,
            "Device",
            "Switched Driving Force GT from compatibility mode to native mode.",
        ),
        event(
            37,
            57,
            Severity::Error,
            "HID",
            "Output report write failed with ERROR_DEVICE_NOT_CONNECTED; the wheel re-enumerated and output resumed.",
        ),
        event(
            30,
            0,
            Severity::Info,
            "Profiles",
            "Loaded 6 profiles for 3 saved wheels from the profile store.",
        ),
        event(
            29,
            59,
            Severity::Info,
            "Broker",
            "Broker 0.3.0 started (protocol 2.0).",
        ),
    ]
}

// ============================================================================
// Presentation helpers (record -> Slint row)
// ============================================================================

/// Maps a wheel record to its list row.
pub fn present_wheel(info: &WheelControlInfo) -> WheelRow {
    let connected = info.device_id.0 != 0;
    let conflict = info.identity_status == WheelIdentityStatus::Conflicting;
    let (status, kind) = if conflict {
        (strings::WHEEL_CONFLICT.to_owned(), MessageKind::Error)
    } else if connected && info.is_ready {
        (
            strings::WHEEL_CONNECTED_READY.to_owned(),
            MessageKind::Success,
        )
    } else if connected {
        (
            strings::lifecycle_text(info.lifecycle_state).to_owned(),
            MessageKind::Warning,
        )
    } else {
        (
            strings::WHEEL_SAVED_DISCONNECTED.to_owned(),
            MessageKind::Info,
        )
    };
    let opt = |value: &Option<String>| {
        value
            .clone()
            .unwrap_or_else(|| strings::NOT_AVAILABLE.to_owned())
    };
    WheelRow {
        key: info.configuration_id.to_string().into(),
        display_name: info.display_name.as_str().into(),
        status_text: status.into(),
        status_kind: kind,
        connected,
        ready: info.is_ready,
        active: info.is_selected,
        identity_conflict: conflict,
        model_name: strings::model_name(info.model).into(),
        presented_pid: if info.presented_product_id == 0 {
            strings::NOT_AVAILABLE.into()
        } else {
            strings::hex_id(info.presented_product_id).into()
        },
        revision: if info.version_number == 0 {
            strings::NOT_AVAILABLE.into()
        } else {
            strings::revision(info.version_number).into()
        },
        driver_service: opt(&info.driver_service).into(),
        driver_provider: opt(&info.driver_provider).into(),
        driver_inf: opt(&info.driver_inf_path).into(),
        input_report: strings::report_bytes(info.input_report_len).into(),
        output_report: strings::report_bytes(info.output_report_len).into(),
        feature_report: strings::report_bytes(info.feature_report_len).into(),
        device_path: info.device_path.as_str().into(),
    }
}

pub fn present_tuning(t: &WheelTuningSettings) -> TuningValues {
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

pub fn present_limits(info: &WheelControlInfo) -> TuningLimits {
    TuningLimits {
        range_min: info.minimum_range_degrees,
        range_max: info.maximum_range_degrees,
        range_step: 10,
        discrete_ranges: ModelRc::new(VecModel::from(info.discrete_ranges.clone())),
        discrete_labels: ModelRc::new(VecModel::from(
            info.discrete_ranges
                .iter()
                .map(|r| SharedString::from(strings::degrees(*r)))
                .collect::<Vec<_>>(),
        )),
    }
}

fn apply_field(t: &mut WheelTuningSettings, field: TuningField, value: i32) {
    match field {
        TuningField::RangeDegrees => t.range_degrees = value,
        TuningField::MasterPercent => t.master_percent = value,
        TuningField::IdleCenteringPercent => t.idle_autocenter_percent = value,
        TuningField::SoftStopPercent => t.soft_stop_percent = value,
        TuningField::PeriodicPercent => t.periodic_percent = value,
        TuningField::SpringPercent => t.spring_percent = value,
        TuningField::DamperPercent => t.damper_percent = value,
        TuningField::FrictionPercent => t.friction_percent = value,
    }
}

fn monogram(name: &str) -> SharedString {
    let mut letters = name
        .split(|c: char| !c.is_alphanumeric())
        .filter_map(|w| w.chars().next())
        .filter(|c| c.is_alphanumeric());
    let mut out = String::new();
    if let Some(a) = letters.next() {
        out.extend(a.to_uppercase());
    }
    if let Some(b) = letters.next() {
        out.extend(b.to_uppercase());
    }
    out.into()
}

pub fn present_profile(p: &GameProfileInfo, dirty: bool, active: bool) -> ProfileRow {
    ProfileRow {
        key: p.id.to_string().into(),
        name: p.name.as_str().into(),
        publisher: if p.publisher.is_empty() {
            file_name(&p.executable_path).into()
        } else {
            p.publisher.as_str().into()
        },
        monogram: monogram(&p.product_name),
        dirty,
        active,
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

pub fn present_recent(app: &RecentApplicationInfo, has_profile: bool) -> RecentAppRow {
    let time_format = format_description!("Today [hour]:[minute]");
    RecentAppRow {
        key: app.executable_path.as_str().into(),
        product_name: app.product_name.as_str().into(),
        publisher: app.publisher.as_str().into(),
        executable_name: file_name(&app.executable_path).into(),
        last_seen: app
            .last_seen_at
            .format(time_format)
            .unwrap_or_default()
            .into(),
        monogram: monogram(&app.product_name),
        has_profile,
    }
}

fn message_kind(severity: Severity) -> MessageKind {
    match severity {
        Severity::Trace | Severity::Info => MessageKind::Info,
        Severity::Warning => MessageKind::Warning,
        Severity::Error => MessageKind::Error,
    }
}

pub fn present_event(index: usize, e: &DiagnosticEntry) -> EventRow {
    let time_format = format_description!("[hour]:[minute]:[second]");
    EventRow {
        key: index.to_string().into(),
        time: e.timestamp.format(time_format).unwrap_or_default().into(),
        severity: message_kind(e.severity),
        severity_text: strings::severity(e.severity).into(),
        area: e.area.as_str().into(),
        message: e.message.as_str().into(),
    }
}

fn detail(label: &str, value: &str) -> DetailRow {
    DetailRow {
        label: label.into(),
        value: value.into(),
    }
}

fn model<T: Clone + 'static>(rows: Vec<T>) -> Rc<VecModel<T>> {
    Rc::new(VecModel::from(rows))
}

// ============================================================================
// Mock state and wiring
// ============================================================================

/// In-memory state behind the interactive mock.
pub struct MockState {
    pub scenario: Scenario,
    wheels: Vec<WheelControlInfo>,
    pub wheel_rows: Rc<VecModel<WheelRow>>,
    edited: Option<usize>,
    automatic: bool,
    wheel_saved: WheelTuningSettings,
    wheel_edit: WheelTuningSettings,
    profiles: Vec<GameProfileInfo>,
    pub profile_rows: Rc<VecModel<ProfileRow>>,
    selected_profile: Option<usize>,
    profile_edit: WheelTuningSettings,
    profile_name: String,
    recent: Vec<RecentApplicationInfo>,
    pub recent_rows: Rc<VecModel<RecentAppRow>>,
    events: Vec<DiagnosticEntry>,
    pub event_rows: Rc<VecModel<EventRow>>,
    pub messages: Rc<VecModel<InfoMessage>>,
    pub import_rows: Rc<VecModel<ImportEntryRow>>,
    estop: bool,
    release_epoch: i32,
}

impl MockState {
    pub fn new(scenario: Scenario) -> Self {
        let wheels = wheels_for(scenario);
        let edited = if wheels.is_empty() { None } else { Some(0) };
        let model = wheels
            .first()
            .map_or(WheelModel::DrivingForceGT, |w| w.model);
        let profiles = if matches!(scenario, Scenario::DrivingForcePro) {
            mock_profiles()
                .into_iter()
                .take(2)
                .map(|mut p| {
                    p.settings.range_degrees = 200;
                    p
                })
                .collect()
        } else {
            mock_profiles()
        };
        let selected_profile = if profiles.is_empty() { None } else { Some(0) };
        let mut profile_edit = profiles
            .first()
            .map_or(WheelTuningSettings::DEFAULT, |p| p.settings);
        let mut profile_name = profiles.first().map(|p| p.name.clone()).unwrap_or_default();
        if scenario == Scenario::Conflict {
            // Unsaved edits with inline validation errors.
            profile_edit.master_percent = 65;
            profile_name =
                "Assetto Corsa — wet weather setup for long endurance races at night".into();
        }
        Self {
            scenario,
            wheel_rows: model_rows(&wheels),
            wheels,
            edited,
            automatic: !matches!(scenario, Scenario::DrivingForcePro),
            wheel_saved: default_tuning(model),
            wheel_edit: default_tuning(model),
            profile_rows: Rc::new(VecModel::default()),
            profiles,
            selected_profile,
            profile_edit,
            profile_name,
            recent: mock_recent(),
            recent_rows: Rc::new(VecModel::default()),
            events: mock_events(),
            event_rows: Rc::new(VecModel::default()),
            messages: Rc::new(VecModel::default()),
            import_rows: Rc::new(VecModel::default()),
            estop: matches!(scenario, Scenario::EmergencyStop | Scenario::ConfirmDialog),
            release_epoch: 0,
        }
    }

    fn active_wheel(&self) -> Option<&WheelControlInfo> {
        self.wheels.iter().find(|w| w.is_selected)
    }

    fn profile_dirty(&self) -> bool {
        self.selected_profile
            .and_then(|i| self.profiles.get(i))
            .is_some_and(|p| p.settings != self.profile_edit || p.name != self.profile_name)
    }
}

fn model_rows(wheels: &[WheelControlInfo]) -> Rc<VecModel<WheelRow>> {
    model(wheels.iter().map(present_wheel).collect())
}

/// Shared handle to the mock state.
pub type SharedMock = Rc<RefCell<MockState>>;

/// Fills every global with mock data for `scenario` and wires the callbacks.
pub fn install(ui: &MainWindow, scenario: Scenario) -> SharedMock {
    let state = Rc::new(RefCell::new(MockState::new(scenario)));
    push_static(ui, &state.borrow());
    push_chrome(ui, &state.borrow());
    push_wheel_page(ui, &state.borrow());
    push_profiles(ui, &state.borrow());
    push_input(ui, &state.borrow());
    push_diagnostics(ui, &state.borrow(), SeverityFilter::All);
    wire(ui, &state);
    state
}

fn push_static(ui: &MainWindow, s: &MockState) {
    let settings = ui.global::<SettingsState>();
    settings.set_version_text(strings::version(env!("CARGO_PKG_VERSION")).into());
    settings.set_license_text(strings::LICENSE.into());
    settings.set_project_url(strings::PROJECT_URL.into());
    settings.set_issues_url(strings::ISSUES_URL.into());
    settings.set_broker_running(s.scenario.broker_running());
    settings.set_broker_detail(
        if s.scenario.broker_running() {
            strings::BROKER_RUNNING_DETAIL
        } else {
            strings::BROKER_STOPPED_DETAIL
        }
        .into(),
    );
    settings.set_launch_at_sign_in(true);

    s.messages.push(InfoMessage {
        key: "mock".into(),
        kind: MessageKind::Info,
        title: strings::MSG_MOCK_TITLE.into(),
        text: strings::MSG_MOCK_TEXT.into(),
        action_label: SharedString::default(),
    });
    let app = ui.global::<AppState>();
    app.set_messages(s.messages.clone().into());

    if s.scenario == Scenario::ConfirmDialog {
        app.set_confirm(reset_confirm());
    }
}

fn reset_confirm() -> ConfirmRequest {
    ConfirmRequest {
        open: true,
        token: "reset-emergency-stop".into(),
        title: strings::CONFIRM_RESET_TITLE.into(),
        message: strings::CONFIRM_RESET_MESSAGE.into(),
        accept_label: strings::CONFIRM_RESET_ACCEPT.into(),
        cancel_label: strings::CONFIRM_RESET_CANCEL.into(),
        destructive: true,
    }
}

fn push_chrome(ui: &MainWindow, s: &MockState) {
    let app = ui.global::<AppState>();
    let overview = ui.global::<OverviewState>();
    let scenario = s.scenario;
    let active = s.active_wheel();
    let game = matches!(
        scenario,
        Scenario::Ready
            | Scenario::ImportPreview
            | Scenario::ConfirmDialog
            | Scenario::DrivingForcePro
    );

    let (broker, title, detail, kind) = match scenario {
        Scenario::BrokerStopped => (
            BrokerStatus::Stopped,
            strings::STATUS_STOPPED.to_owned(),
            strings::STATUS_STOPPED_DETAIL.to_owned(),
            MessageKind::Info,
        ),
        Scenario::LaunchFailed => (
            BrokerStatus::LaunchFailed,
            strings::STATUS_LAUNCH_FAILED.to_owned(),
            strings::STATUS_LAUNCH_FAILED_DETAIL.to_owned(),
            MessageKind::Error,
        ),
        Scenario::Loading => (
            BrokerStatus::Running,
            strings::STATUS_STARTING.to_owned(),
            strings::STATUS_STARTING_DETAIL.to_owned(),
            MessageKind::Info,
        ),
        _ if s.estop => (
            BrokerStatus::Running,
            strings::STATUS_EMERGENCY_STOP.to_owned(),
            strings::STATUS_EMERGENCY_STOP_DETAIL.to_owned(),
            MessageKind::Error,
        ),
        _ => match active {
            Some(w) if w.is_ready => (
                BrokerStatus::Running,
                strings::wheel_ready(&w.display_name),
                strings::STATUS_READY_DETAIL.to_owned(),
                MessageKind::Success,
            ),
            Some(w) => (
                BrokerStatus::Running,
                strings::lifecycle_text(w.lifecycle_state).to_owned(),
                strings::friendly_reason(&w.lifecycle_reason).to_owned(),
                MessageKind::Warning,
            ),
            None if s.wheels.iter().filter(|w| w.device_id.0 != 0).count() > 0 => (
                BrokerStatus::Running,
                strings::STATUS_CHOOSE_WHEEL.to_owned(),
                strings::friendly_reason("ambiguous-physical-correlation").to_owned(),
                MessageKind::Warning,
            ),
            None => (
                BrokerStatus::Running,
                strings::STATUS_NO_WHEEL.to_owned(),
                strings::STATUS_NO_WHEEL_DETAIL.to_owned(),
                MessageKind::Info,
            ),
        },
    };
    app.set_broker_status(broker);
    app.set_status_text(title.as_str().into());
    app.set_status_kind(kind);
    let profile = if game {
        s.profiles
            .first()
            .map_or(strings::WHEEL_DEFAULT, |p| p.name.as_str())
    } else {
        strings::WHEEL_DEFAULT
    };
    app.set_active_profile_text(strings::active_profile(profile).into());
    app.set_emergency_stop_latched(s.estop);
    app.set_emergency_stop_available(scenario.broker_running());

    overview.set_status_title(title.into());
    overview.set_status_detail(detail.into());
    overview.set_status_kind(kind);
    overview.set_launch_failure(LaunchFailure {
        executable_path: r"C:\Program Files\LogiControl\logicontrol-broker.exe".into(),
        exit_code: "0xC0000135".into(),
        error_text: "The broker exited during startup (STATUS_DLL_NOT_FOUND). Reinstall LogiControl or check that the installation folder is complete.".into(),
    });
    let tuning = if game {
        s.profiles.first().map_or(s.wheel_saved, |p| p.settings)
    } else {
        s.wheel_saved
    };
    overview.set_session(SessionInfo {
        application: if game {
            "Assetto Corsa".into()
        } else {
            strings::NO_GAME.into()
        },
        profile: profile.into(),
        steering_range: strings::degrees(tuning.range_degrees).into(),
        overall_strength: strings::percent(tuning.master_percent).into(),
        game_active: game,
    });
    let wheel_name = active.map_or(String::new(), |w| w.display_name.clone());
    overview.set_selection_automatic(s.automatic);
    overview.set_active_wheel_name(wheel_name.as_str().into());
    overview.set_selection_detail(
        if s.automatic {
            strings::selection_automatic(if wheel_name.is_empty() {
                strings::NOT_AVAILABLE
            } else {
                &wheel_name
            })
        } else {
            strings::selection_manual(&wheel_name)
        }
        .into(),
    );
}

fn content_state(scenario: Scenario, has_wheels: bool) -> ContentState {
    match scenario {
        Scenario::BrokerStopped | Scenario::LaunchFailed => ContentState::BrokerStopped,
        Scenario::Loading => ContentState::Loading,
        _ if !has_wheels => ContentState::NoWheel,
        _ => ContentState::Ready,
    }
}

fn push_wheel_page(ui: &MainWindow, s: &MockState) {
    let page = ui.global::<WheelState>();
    page.set_content_state(content_state(s.scenario, !s.wheels.is_empty()));
    page.set_wheels(s.wheel_rows.clone().into());
    page.set_selection_automatic(s.automatic);
    page.set_identity_warning(strings::IDENTITY_WARNING.into());
    let edited = s.edited.and_then(|i| s.wheels.get(i));
    page.set_edited_index(s.edited.map_or(-1, |i| i as i32));
    page.set_edited_is_active(edited.is_some_and(|w| w.is_selected));
    let connected = edited.is_some_and(|w| w.device_id.0 != 0);
    page.set_can_remove(edited.is_some() && !connected);
    page.set_remove_hint(
        if connected {
            strings::REMOVE_HINT_CONNECTED
        } else {
            strings::REMOVE_HINT_DISCONNECTED
        }
        .into(),
    );
    if let Some(w) = edited {
        page.set_limits(present_limits(w));
    }
    page.set_tuning(present_tuning(&s.wheel_edit));
    page.set_editor(EditorStatus {
        enabled: s.scenario.broker_running() && edited.is_some(),
        dirty: s.wheel_edit != s.wheel_saved,
        busy: false,
        apply_on_save: edited.is_some_and(|w| w.is_selected),
        can_save: true,
        saved_text: if s.scenario == Scenario::DrivingForcePro {
            strings::saved_at("14:02").into()
        } else {
            SharedString::default()
        },
        error_text: SharedString::default(),
    });
}

fn push_profiles(ui: &MainWindow, s: &MockState) {
    let page = ui.global::<ProfilesState>();
    page.set_content_state(content_state(s.scenario, !s.wheels.is_empty()));
    let names: Vec<SharedString> = s
        .wheels
        .iter()
        .map(|w| SharedString::from(w.display_name.as_str()))
        .collect();
    page.set_wheel_names(ModelRc::new(VecModel::from(names)));
    page.set_wheel_index(if s.wheels.is_empty() { -1 } else { 0 });
    page.set_wheel_detail(strings::PROFILE_WHEEL_DETAIL.into());

    let game = matches!(
        s.scenario,
        Scenario::Ready
            | Scenario::ImportPreview
            | Scenario::ConfirmDialog
            | Scenario::DrivingForcePro
    );
    let rows: Vec<ProfileRow> = s
        .profiles
        .iter()
        .enumerate()
        .map(|(i, p)| {
            present_profile(
                p,
                Some(i) == s.selected_profile && s.profile_dirty(),
                game && i == 0,
            )
        })
        .collect();
    s.profile_rows.set_vec(rows);
    page.set_profiles(s.profile_rows.clone().into());
    push_profile_editor(ui, s);

    let has_profile = |path: &str| {
        s.profiles
            .iter()
            .any(|p| p.executable_path.eq_ignore_ascii_case(path))
    };
    s.recent_rows.set_vec(
        s.recent
            .iter()
            .map(|a| present_recent(a, has_profile(&a.executable_path)))
            .collect::<Vec<_>>(),
    );
    page.set_recent_apps(s.recent_rows.clone().into());
    page.set_recent_selected_index(0);

    if let Some(w) = s.wheels.first() {
        page.set_limits(present_limits(w));
    }

    if s.scenario == Scenario::ImportPreview {
        push_import(ui, s, ImportPolicy::Skip);
    }
    page.set_import_entries(s.import_rows.clone().into());
}

fn push_profile_editor(ui: &MainWindow, s: &MockState) {
    let page = ui.global::<ProfilesState>();
    page.set_selected_index(s.selected_profile.map_or(-1, |i| i as i32));
    let Some(p) = s.selected_profile.and_then(|i| s.profiles.get(i)) else {
        page.set_editor(ProfileEditor::default());
        return;
    };
    let conflict = s.scenario == Scenario::Conflict;
    let name_error = if s.profile_name.chars().count() > 64 {
        strings::NAME_TOO_LONG
    } else if s.profile_name.trim().is_empty() {
        strings::NAME_REQUIRED
    } else {
        ""
    };
    page.set_editor(ProfileEditor {
        open: true,
        is_new: false,
        name: s.profile_name.as_str().into(),
        name_error: name_error.into(),
        executable_path: p.executable_path.as_str().into(),
        executable_error: if conflict {
            strings::EXECUTABLE_TAKEN.into()
        } else {
            SharedString::default()
        },
        product_name: p.product_name.as_str().into(),
        publisher: p.publisher.as_str().into(),
        monogram: monogram(&p.product_name),
    });
    page.set_tuning(present_tuning(&s.profile_edit));
    let dirty = s.profile_dirty();
    page.set_editor_status(EditorStatus {
        enabled: s.scenario.broker_running(),
        dirty,
        busy: false,
        apply_on_save: s.selected_profile == Some(0),
        can_save: name_error.is_empty(),
        saved_text: SharedString::default(),
        error_text: SharedString::default(),
    });
    if let Some(row) = s
        .selected_profile
        .and_then(|i| s.profile_rows.row_data(i).map(|r| (i, r)))
    {
        let (i, mut r) = row;
        if r.dirty != dirty || r.name != s.profile_name.as_str() {
            r.dirty = dirty;
            r.name = s.profile_name.as_str().into();
            s.profile_rows.set_row_data(i, r);
        }
    }
}

fn push_import(ui: &MainWindow, s: &MockState, policy: ImportPolicy) {
    let replace_or_skip = if policy == ImportPolicy::Replace {
        ImportAction::Replace
    } else {
        ImportAction::Skip
    };
    let entry =
        |key: &str, name: &str, exe: &str, action: ImportAction, reason: &str| ImportEntryRow {
            key: key.into(),
            name: name.into(),
            executable: exe.into(),
            action,
            reason: reason.into(),
        };
    let rows = vec![
        entry(
            "0",
            "Automobilista 2",
            r"C:\Program Files (x86)\Steam\steamapps\common\Automobilista 2\AMS2AVX.exe",
            ImportAction::Add,
            "",
        ),
        entry(
            "1",
            "Richard Burns Rally",
            r"C:\Games\RBR\RichardBurnsRally_SSE.exe",
            ImportAction::Add,
            "",
        ),
        entry(
            "2",
            "Assetto Corsa",
            r"C:\Program Files (x86)\Steam\steamapps\common\assettocorsa\acs.exe",
            replace_or_skip,
            if policy == ImportPolicy::Replace {
                "Overwrites the existing profile ‘Assetto Corsa’."
            } else {
                "A profile for this executable already exists and is kept."
            },
        ),
        entry(
            "3",
            "Gran Turismo 4 (PCSX2)",
            "",
            ImportAction::Reject,
            "No executable path in the file. Export again with local executable paths, or add this game manually.",
        ),
    ];
    let (mut add, mut replace, mut skip, mut reject) = (0, 0, 0, 0);
    for r in &rows {
        match r.action {
            ImportAction::Add => add += 1,
            ImportAction::Replace => replace += 1,
            ImportAction::Skip => skip += 1,
            ImportAction::Reject => reject += 1,
        }
    }
    s.import_rows.set_vec(rows);
    ui.global::<ProfilesState>()
        .set_import_preview(ImportPreview {
            open: true,
            file_name: "logicontrol-profiles-dfgt.json".into(),
            policy,
            summary: strings::import_summary(add, replace, skip, reject).into(),
            can_import: reject == 0,
            busy: false,
        });
}

fn push_input(ui: &MainWindow, s: &MockState) {
    let page = ui.global::<InputTestState>();
    page.set_content_state(match s.scenario {
        Scenario::BrokerStopped | Scenario::LaunchFailed => ContentState::BrokerStopped,
        Scenario::Loading => ContentState::Loading,
        _ if s.active_wheel().is_none_or(|w| !w.is_ready) => ContentState::NoWheel,
        _ => ContentState::Ready,
    });
    page.set_hint(strings::INPUT_HINT.into());
    let range = if s.scenario == Scenario::DrivingForcePro {
        200
    } else {
        900
    };
    let normalized = 0.37_f64;
    let degrees = (normalized - 0.5) * f64::from(range);
    page.set_steering_degrees(degrees as f32);
    page.set_steering_text(strings::angle_1(degrees).into());
    page.set_steering_range_text(strings::of_range(range).into());
    let axis = |key: &str, name: &str, n: f64, usage: &str, raw: i32, max: i32| AxisRow {
        key: key.into(),
        name: name.into(),
        normalized: n as f32,
        percent_text: strings::percent_1(n).into(),
        usage: usage.into(),
        raw: raw.to_string().into(),
        logical_min: "0".into(),
        logical_max: max.to_string().into(),
    };
    page.set_axes(
        model(vec![
            axis(
                "x",
                "Steering",
                normalized,
                "Generic Desktop / X (0x01:0x30)",
                6062,
                16383,
            ),
            axis(
                "y",
                "Accelerator",
                0.82,
                "Generic Desktop / Y (0x01:0x31)",
                209,
                255,
            ),
            axis(
                "rz",
                "Brake",
                0.0,
                "Generic Desktop / Rz (0x01:0x35)",
                0,
                255,
            ),
        ])
        .into(),
    );
    page.set_buttons(
        model(
            (1..=21)
                .map(|n| ButtonTile {
                    number: n,
                    pressed: n == 3 || n == 9,
                })
                .collect(),
        )
        .into(),
    );
    page.set_observed_range(
        strings::observed_steering(812, 15571, (normalized - 0.5).abs(), 0.004).into(),
    );
    let target = s.active_wheel().map_or(String::new(), |w| {
        strings::force_target(
            w.model,
            w.vendor_id,
            w.presented_product_id,
            w.version_number,
        )
    });
    page.set_force_target(target.into());
    let game = matches!(
        s.scenario,
        Scenario::Ready | Scenario::ImportPreview | Scenario::ConfirmDialog
    );
    page.set_force_test_enabled(!game && !s.estop);
    page.set_force_test_disabled_reason(
        if s.estop {
            strings::FORCE_DISABLED_ESTOP
        } else if game {
            strings::FORCE_DISABLED_GAME
        } else {
            ""
        }
        .into(),
    );
    page.set_force_release_epoch(s.release_epoch);
}

fn push_diagnostics(ui: &MainWindow, s: &MockState, filter: SeverityFilter) {
    let page = ui.global::<DiagnosticsState>();
    let app = ui.global::<AppState>();
    page.set_health_title(app.get_status_text());
    page.set_health_detail(ui.global::<OverviewState>().get_status_detail());
    page.set_health_kind(app.get_status_kind());
    page.set_health_details(
        model(vec![
            detail(
                strings::LABEL_BROKER_VERSION,
                if s.scenario.broker_running() {
                    "0.3.0 (build 2026.11.28)"
                } else {
                    strings::NOT_AVAILABLE
                },
            ),
            detail(strings::LABEL_PROTOCOL, "2.0"),
            detail(strings::LABEL_OS, "Windows 11 Education 25H2 (build 26300)"),
            detail(
                strings::LABEL_MEMORY_INTEGRITY,
                strings::MEMORY_INTEGRITY_ON,
            ),
        ])
        .into(),
    );
    page.set_counters(
        model(vec![
            detail(strings::LABEL_TICKS, &strings::count(1_284_512)),
            detail(strings::LABEL_MISSED, &strings::count(2)),
            detail(strings::LABEL_OVERRUNS, &strings::count(0)),
            detail(strings::LABEL_COMMANDS, &strings::count(48_201)),
            detail(strings::LABEL_HID_SUBMISSIONS, &strings::count(96_744)),
            detail(strings::LABEL_HID_COMPLETIONS, &strings::count(96_744)),
            detail(strings::LABEL_WRITE_FAILURES, &strings::count(1)),
            detail(strings::LABEL_QUEUE_DEPTH, &strings::count(3)),
        ])
        .into(),
    );
    let keep = |sev: Severity| match filter {
        SeverityFilter::All => true,
        SeverityFilter::WarningsAndErrors => matches!(sev, Severity::Warning | Severity::Error),
        SeverityFilter::ErrorsOnly => sev == Severity::Error,
    };
    let rows: Vec<EventRow> = s
        .events
        .iter()
        .enumerate()
        .filter(|(_, e)| keep(e.severity))
        .map(|(i, e)| present_event(i, e))
        .collect();
    page.set_events_summary(strings::events_summary(rows.len(), s.events.len()).into());
    s.event_rows.set_vec(rows);
    page.set_events(s.event_rows.clone().into());
    page.set_severity_filter(filter);
}

fn post(s: &MockState, key: &str, kind: MessageKind, title: &str, text: &str) {
    if let Some(i) =
        (0..s.messages.row_count()).find(|&i| s.messages.row_data(i).is_some_and(|m| m.key == key))
    {
        s.messages.remove(i);
    }
    s.messages.insert(
        0,
        InfoMessage {
            key: key.into(),
            kind,
            title: title.into(),
            text: text.into(),
            action_label: SharedString::default(),
        },
    );
}

fn release_force(ui: &MainWindow, s: &mut MockState) {
    s.release_epoch = s.release_epoch.wrapping_add(1);
    let page = ui.global::<InputTestState>();
    page.set_force_release_epoch(s.release_epoch);
    page.set_force_status_text(SharedString::default());
}

fn wire(ui: &MainWindow, state: &SharedMock) {
    let weak = ui.as_weak();
    macro_rules! with {
        (|$ui:ident, $s:ident| $body:expr) => {{
            let weak = weak.clone();
            let state = state.clone();
            move || {
                if let Some($ui) = weak.upgrade() {
                    let mut guard = state.borrow_mut();
                    let $s: &mut MockState = &mut guard;
                    $body;
                }
            }
        }};
    }

    let app = ui.global::<AppState>();
    {
        let (weak, state) = (weak.clone(), state.clone());
        app.on_navigate(move |page: Page| {
            if let Some(ui) = weak.upgrade() {
                release_force(&ui, &mut state.borrow_mut());
                ui.global::<AppState>().set_current_page(page);
            }
        });
    }
    app.on_emergency_stop(with!(|ui, s| {
        s.estop = true;
        release_force(&ui, s);
        post(
            s,
            "estop",
            MessageKind::Error,
            strings::MSG_EMERGENCY_TITLE,
            strings::MSG_EMERGENCY_TEXT,
        );
        push_chrome(&ui, s);
        push_input(&ui, s);
    }));
    app.on_reset_emergency_stop_requested(with!(|ui, _s| ui
        .global::<AppState>()
        .set_confirm(reset_confirm())));
    {
        let (weak, state) = (weak.clone(), state.clone());
        app.on_confirm_accepted(move |token| {
            if let Some(ui) = weak.upgrade() {
                let mut s = state.borrow_mut();
                ui.global::<AppState>()
                    .set_confirm(ConfirmRequest::default());
                match token.as_str() {
                    "reset-emergency-stop" => {
                        s.estop = false;
                        if let Some(i) = (0..s.messages.row_count())
                            .find(|&i| s.messages.row_data(i).is_some_and(|m| m.key == "estop"))
                        {
                            s.messages.remove(i);
                        }
                    }
                    "delete-profile" => {
                        if let Some(i) = s.selected_profile.take() {
                            s.profiles.remove(i);
                            s.profile_rows.remove(i);
                        }
                        push_profile_editor(&ui, &s);
                    }
                    "remove-wheel" => {
                        if let Some(i) = s.edited.take() {
                            s.wheels.remove(i);
                            s.wheel_rows.remove(i);
                            s.edited = if s.wheels.is_empty() { None } else { Some(0) };
                        }
                        push_wheel_page(&ui, &s);
                    }
                    _ => {}
                }
                push_chrome(&ui, &s);
                push_input(&ui, &s);
            }
        });
    }
    {
        let weak = weak.clone();
        app.on_confirm_cancelled(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.global::<AppState>()
                    .set_confirm(ConfirmRequest::default());
            }
        });
    }
    {
        let state = state.clone();
        app.on_dismiss_message(move |key| {
            let s = state.borrow();
            if let Some(i) = (0..s.messages.row_count())
                .find(|&i| s.messages.row_data(i).is_some_and(|m| m.key == key))
            {
                s.messages.remove(i);
            }
        });
    }
    {
        let state = state.clone();
        app.on_copy_text(move |_text| {
            // E2 writes the clipboard; the mock only confirms.
            post(
                &state.borrow(),
                "copied",
                MessageKind::Success,
                "",
                strings::MSG_COPIED,
            );
        });
    }

    // ---- Overview / start broker ----------------------------------------------------
    for start in [
        &|ui: &MainWindow, f: Box<dyn Fn()>| ui.global::<OverviewState>().on_start_broker(f),
        &|ui: &MainWindow, f: Box<dyn Fn()>| ui.global::<OverviewState>().on_retry_launch(f),
        &|ui: &MainWindow, f: Box<dyn Fn()>| ui.global::<WheelState>().on_start_broker(f),
        &|ui: &MainWindow, f: Box<dyn Fn()>| ui.global::<ProfilesState>().on_start_broker(f),
        &|ui: &MainWindow, f: Box<dyn Fn()>| ui.global::<SettingsState>().on_start_broker(f),
    ] as [&dyn Fn(&MainWindow, Box<dyn Fn()>); 5]
    {
        start(
            ui,
            Box::new(with!(|ui, s| {
                let messages = s.messages.clone();
                *s = MockState::new(Scenario::Ready);
                s.messages = messages;
                ui.global::<AppState>()
                    .set_messages(s.messages.clone().into());
                ui.global::<SettingsState>().set_broker_running(true);
                push_chrome(&ui, s);
                push_wheel_page(&ui, s);
                push_profiles(&ui, s);
                push_input(&ui, s);
                push_diagnostics(&ui, s, SeverityFilter::All);
            })),
        );
    }
    ui.global::<SettingsState>().on_stop_broker(with!(|ui, s| {
        let messages = s.messages.clone();
        *s = MockState::new(Scenario::BrokerStopped);
        s.messages = messages;
        ui.global::<SettingsState>().set_broker_running(false);
        push_chrome(&ui, s);
        push_wheel_page(&ui, s);
        push_profiles(&ui, s);
        push_input(&ui, s);
    }));
    {
        let weak = weak.clone();
        ui.global::<SettingsState>()
            .on_theme_mode_changed(move |mode| {
                if let Some(ui) = weak.upgrade() {
                    ui.global::<SettingsState>().set_theme_mode(mode);
                    ui.global::<Theme>()
                        .set_color_scheme(crate::color_scheme(mode));
                }
            });
    }

    // ---- Wheel page -------------------------------------------------------------------
    let wheel = ui.global::<WheelState>();
    {
        let (weak, state) = (weak.clone(), state.clone());
        wheel.on_edit_wheel(move |key| {
            if let Some(ui) = weak.upgrade() {
                let mut s = state.borrow_mut();
                s.edited = s
                    .wheels
                    .iter()
                    .position(|w| w.configuration_id.to_string() == key.as_str());
                if let Some(w) = s.edited.and_then(|i| s.wheels.get(i)) {
                    let saved = default_tuning(w.model);
                    s.wheel_saved = saved;
                    s.wheel_edit = saved;
                }
                push_wheel_page(&ui, &s);
            }
        });
    }
    {
        let (weak, state) = (weak.clone(), state.clone());
        wheel.on_use_this_wheel(move |key| {
            if let Some(ui) = weak.upgrade() {
                let mut s = state.borrow_mut();
                let s_ref = &mut *s;
                for (i, w) in s_ref.wheels.iter_mut().enumerate() {
                    w.is_selected = w.configuration_id.to_string() == key.as_str();
                    // Update the one row in place rather than rebuilding the list.
                    let row = present_wheel(w);
                    if s_ref.wheel_rows.row_data(i).as_ref() != Some(&row) {
                        s_ref.wheel_rows.set_row_data(i, row);
                    }
                }
                s.automatic = false;
                release_force(&ui, &mut s);
                push_wheel_page(&ui, &s);
                push_chrome(&ui, &s);
            }
        });
    }
    wheel.on_use_automatic_selection(with!(|ui, s| {
        s.automatic = true;
        push_wheel_page(&ui, s);
        push_chrome(&ui, s);
    }));
    {
        let (weak, state) = (weak.clone(), state.clone());
        wheel.on_remove_saved_wheel(move |_key| {
            if let Some(ui) = weak.upgrade() {
                let s = state.borrow();
                let name = s
                    .edited
                    .and_then(|i| s.wheels.get(i))
                    .map_or(String::new(), |w| w.display_name.clone());
                ui.global::<AppState>().set_confirm(ConfirmRequest {
                    open: true,
                    token: "remove-wheel".into(),
                    title: strings::CONFIRM_REMOVE_TITLE.into(),
                    message: strings::confirm_remove_wheel(&name).into(),
                    accept_label: strings::REMOVE.into(),
                    cancel_label: strings::CANCEL.into(),
                    destructive: true,
                });
            }
        });
    }

    // ---- Tuning editors ---------------------------------------------------------------------
    let tuning = ui.global::<TuningActions>();
    {
        let (weak, state) = (weak.clone(), state.clone());
        tuning.on_value_changed(move |target, field, value| {
            if let Some(ui) = weak.upgrade() {
                let mut s = state.borrow_mut();
                match target {
                    TuningTarget::WheelDefault => {
                        apply_field(&mut s.wheel_edit, field, value);
                        push_wheel_page(&ui, &s);
                    }
                    TuningTarget::Profile => {
                        apply_field(&mut s.profile_edit, field, value);
                        push_profile_editor(&ui, &s);
                    }
                }
            }
        });
    }
    {
        let (weak, state) = (weak.clone(), state.clone());
        tuning.on_soft_stop_toggled(move |target, on| {
            if let Some(ui) = weak.upgrade() {
                let mut s = state.borrow_mut();
                match target {
                    TuningTarget::WheelDefault => {
                        s.wheel_edit.soft_stop_enabled = on;
                        push_wheel_page(&ui, &s);
                    }
                    TuningTarget::Profile => {
                        s.profile_edit.soft_stop_enabled = on;
                        push_profile_editor(&ui, &s);
                    }
                }
            }
        });
    }
    {
        let (weak, state) = (weak.clone(), state.clone());
        tuning.on_save(move |target| {
            if let Some(ui) = weak.upgrade() {
                let mut s = state.borrow_mut();
                match target {
                    TuningTarget::WheelDefault => {
                        s.wheel_saved = s.wheel_edit;
                        push_wheel_page(&ui, &s);
                        let mut status = ui.global::<WheelState>().get_editor();
                        status.saved_text = strings::saved_at("14:42").into();
                        ui.global::<WheelState>().set_editor(status);
                    }
                    TuningTarget::Profile => {
                        if let Some(i) = s.selected_profile {
                            let (settings, name) = (s.profile_edit, s.profile_name.clone());
                            if let Some(p) = s.profiles.get_mut(i) {
                                p.settings = settings;
                                p.name = name;
                            }
                        }
                        push_profile_editor(&ui, &s);
                        post(
                            &s,
                            "saved",
                            MessageKind::Success,
                            "",
                            strings::MSG_PROFILE_SAVED,
                        );
                    }
                }
            }
        });
    }
    {
        let (weak, state) = (weak.clone(), state.clone());
        tuning.on_revert(move |target| {
            if let Some(ui) = weak.upgrade() {
                let mut s = state.borrow_mut();
                match target {
                    TuningTarget::WheelDefault => {
                        s.wheel_edit = s.wheel_saved;
                        push_wheel_page(&ui, &s);
                    }
                    TuningTarget::Profile => {
                        if let Some(p) = s.selected_profile.and_then(|i| s.profiles.get(i)) {
                            let (settings, name) = (p.settings, p.name.clone());
                            s.profile_edit = settings;
                            s.profile_name = name;
                        }
                        push_profile_editor(&ui, &s);
                    }
                }
            }
        });
    }

    // ---- Profiles page ---------------------------------------------------------------------
    let profiles = ui.global::<ProfilesState>();
    {
        let (weak, state) = (weak.clone(), state.clone());
        profiles.on_select_profile(move |key| {
            if let Some(ui) = weak.upgrade() {
                let mut s = state.borrow_mut();
                // Clear the dirty marker of the row being left (edits are discarded in the mock).
                if let Some(i) = s.selected_profile
                    && let Some(mut row) = s.profile_rows.row_data(i)
                {
                    row.dirty = false;
                    if let Some(p) = s.profiles.get(i) {
                        row.name = p.name.as_str().into();
                    }
                    s.profile_rows.set_row_data(i, row);
                }
                s.selected_profile = s
                    .profiles
                    .iter()
                    .position(|p| p.id.to_string() == key.as_str());
                if let Some(p) = s.selected_profile.and_then(|i| s.profiles.get(i)) {
                    let (settings, name) = (p.settings, p.name.clone());
                    s.profile_edit = settings;
                    s.profile_name = name;
                }
                push_profile_editor(&ui, &s);
            }
        });
    }
    {
        let (weak, state) = (weak.clone(), state.clone());
        profiles.on_name_edited(move |text| {
            if let Some(ui) = weak.upgrade() {
                let mut s = state.borrow_mut();
                s.profile_name = text.to_string();
                push_profile_editor(&ui, &s);
            }
        });
    }
    {
        let (weak, state) = (weak.clone(), state.clone());
        profiles.on_recent_search_changed(move |text| {
            if let Some(ui) = weak.upgrade() {
                let s = state.borrow();
                let needle = text.to_lowercase();
                let has_profile = |path: &str| {
                    s.profiles
                        .iter()
                        .any(|p| p.executable_path.eq_ignore_ascii_case(path))
                };
                let rows: Vec<RecentAppRow> = s
                    .recent
                    .iter()
                    .filter(|a| {
                        needle.is_empty()
                            || a.product_name.to_lowercase().contains(&needle)
                            || a.executable_path.to_lowercase().contains(&needle)
                    })
                    .map(|a| present_recent(a, has_profile(&a.executable_path)))
                    .collect();
                let any = !rows.is_empty();
                s.recent_rows.set_vec(rows);
                ui.global::<ProfilesState>()
                    .set_recent_selected_index(if any { 0 } else { -1 });
            }
        });
    }
    {
        let (weak, state) = (weak.clone(), state.clone());
        profiles.on_recent_selected(move |key| {
            if let Some(ui) = weak.upgrade() {
                let s = state.borrow();
                let index = (0..s.recent_rows.row_count())
                    .find(|&i| s.recent_rows.row_data(i).is_some_and(|r| r.key == key));
                ui.global::<ProfilesState>()
                    .set_recent_selected_index(index.map_or(-1, |i| i as i32));
            }
        });
    }
    {
        let (weak, state) = (weak.clone(), state.clone());
        profiles.on_delete_profile(move || {
            if let Some(ui) = weak.upgrade() {
                let s = state.borrow();
                let name = s
                    .selected_profile
                    .and_then(|i| s.profiles.get(i))
                    .map_or(String::new(), |p| p.name.clone());
                ui.global::<AppState>().set_confirm(ConfirmRequest {
                    open: true,
                    token: "delete-profile".into(),
                    title: strings::CONFIRM_DELETE_TITLE.into(),
                    message: strings::confirm_delete_profile(&name).into(),
                    accept_label: strings::DELETE.into(),
                    cancel_label: strings::CANCEL.into(),
                    destructive: true,
                });
            }
        });
    }
    profiles.on_import_profiles(with!(|ui, s| push_import(&ui, s, ImportPolicy::Skip)));
    {
        let (weak, state) = (weak.clone(), state.clone());
        profiles.on_import_policy_changed(move |policy| {
            if let Some(ui) = weak.upgrade() {
                push_import(&ui, &state.borrow(), policy);
            }
        });
    }
    for close in [
        &|ui: &MainWindow, f: Box<dyn Fn()>| ui.global::<ProfilesState>().on_import_cancel(f),
        &|ui: &MainWindow, f: Box<dyn Fn()>| ui.global::<ProfilesState>().on_import_confirm(f),
    ] as [&dyn Fn(&MainWindow, Box<dyn Fn()>); 2]
    {
        let weak = weak.clone();
        close(
            ui,
            Box::new(move || {
                if let Some(ui) = weak.upgrade() {
                    ui.global::<ProfilesState>()
                        .set_import_preview(ImportPreview::default());
                }
            }),
        );
    }
    {
        let weak = weak.clone();
        profiles.on_wheel_selected(move |index| {
            if let Some(ui) = weak.upgrade() {
                ui.global::<ProfilesState>().set_wheel_index(index);
            }
        });
    }

    // ---- Input test -----------------------------------------------------------------------
    let input = ui.global::<InputTestState>();
    {
        let weak = weak.clone();
        input.on_force_test_pressed(move |direction, pressed| {
            if let Some(ui) = weak.upgrade() {
                let text = match (pressed, direction) {
                    (false, _) => "",
                    (true, ForceDirection::Left) => strings::FORCE_HOLDING_LEFT,
                    (true, ForceDirection::Right) => strings::FORCE_HOLDING_RIGHT,
                };
                ui.global::<InputTestState>()
                    .set_force_status_text(text.into());
            }
        });
    }
    {
        let weak = weak.clone();
        input.on_reset_observations(move || {
            if let Some(ui) = weak.upgrade() {
                ui.global::<InputTestState>()
                    .set_observed_range(strings::NO_SAMPLES.into());
            }
        });
    }

    // ---- Diagnostics ---------------------------------------------------------------------------
    {
        let (weak, state) = (weak.clone(), state.clone());
        ui.global::<DiagnosticsState>()
            .on_severity_filter_changed(move |filter| {
                if let Some(ui) = weak.upgrade() {
                    push_diagnostics(&ui, &state.borrow(), filter);
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scenario_names_round_trip() {
        for scenario in Scenario::ALL {
            assert_eq!(Scenario::parse(scenario.name()), Some(scenario));
        }
        assert_eq!(Scenario::parse("nope"), None);
    }

    #[test]
    fn mock_wheels_are_consistent_records() {
        for scenario in Scenario::ALL {
            let wheels = wheels_for(scenario);
            assert!(
                wheels.iter().filter(|w| w.is_selected).count() <= 1,
                "{scenario:?}"
            );
            for w in &wheels {
                let connected = w.device_id.0 != 0;
                assert_eq!(
                    connected,
                    w.presented_product_id != 0,
                    "{scenario:?} {}",
                    w.display_name
                );
                assert_eq!(
                    connected,
                    !w.device_path.is_empty(),
                    "{scenario:?} {}",
                    w.display_name
                );
                assert!(
                    !w.is_ready || connected,
                    "a disconnected wheel cannot be ready"
                );
                assert!(w.minimum_range_degrees <= w.maximum_range_degrees);
                for r in &w.discrete_ranges {
                    assert!((w.minimum_range_degrees..=w.maximum_range_degrees).contains(r));
                }
                assert!(
                    w.discrete_ranges.len() <= 4,
                    "Slint editor supports at most four"
                );
                let tuning = default_tuning(w.model);
                assert!(tuning.percentages_valid());
                if !w.discrete_ranges.is_empty() {
                    assert!(w.discrete_ranges.contains(&tuning.range_degrees));
                }
            }
        }
    }

    #[test]
    fn mock_profiles_are_valid() {
        let profiles = mock_profiles();
        let mut keys: Vec<_> = profiles.iter().map(|p| p.id).collect();
        keys.sort();
        keys.dedup();
        assert_eq!(
            keys.len(),
            profiles.len(),
            "profile ids must be unique keys"
        );
        for p in &profiles {
            assert!(p.settings.percentages_valid());
            assert!((40..=900).contains(&p.settings.range_degrees));
            assert!(!p.executable_path.is_empty());
            assert!(p.settings.to_runtime_settings().is_some());
        }
        // One deliberately long name to exercise eliding in the list.
        assert!(profiles.iter().any(|p| p.name.chars().count() > 64));
    }

    #[test]
    fn wheel_rows_format_identity() {
        let row = present_wheel(&dfgt(true, true));
        assert_eq!(row.presented_pid.as_str(), "0xC29A");
        assert_eq!(row.revision.as_str(), "1326");
        assert_eq!(row.input_report.as_str(), "16 bytes");
        assert!(row.connected && row.ready && row.active && !row.identity_conflict);
        let saved = present_wheel(&g27_saved());
        assert_eq!(saved.presented_pid.as_str(), strings::NOT_AVAILABLE);
        assert_eq!(
            saved.status_text.as_str(),
            strings::WHEEL_SAVED_DISCONNECTED
        );
    }

    #[test]
    fn monogram_takes_two_initials() {
        assert_eq!(monogram("Assetto Corsa").as_str(), "AC");
        assert_eq!(monogram("rFactor 2").as_str(), "R2");
        assert_eq!(monogram("BeamNG.drive").as_str(), "BD");
        assert_eq!(monogram("").as_str(), "");
    }

    #[test]
    fn events_have_every_severity() {
        let events = mock_events();
        for sev in [Severity::Info, Severity::Warning, Severity::Error] {
            assert!(events.iter().any(|e| e.severity == sev));
        }
        let row = present_event(0, &events[0]);
        assert_eq!(row.time.as_str(), "14:41:12");
        assert_eq!(row.severity_text.as_str(), "Info");
    }
}
