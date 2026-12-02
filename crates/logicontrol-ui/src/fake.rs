// SPDX-License-Identifier: GPL-3.0-or-later

//! An in-memory broker implementing [`ControlApi`], shared by the tests and
//! by `--mock` / demo mode.
//!
//! [`FakeBroker`] holds the shared state; [`FakeBroker::connect`] returns a
//! [`FakeClient`] (one per "connection", so input-monitor and force-test
//! ownership behave as on the real pipe). The rules follow `docs/ipc-v2.md`
//! and the profile store (`logicontrol-store`): profile validation with specific
//! `ErrorKind`s, `ValidateProfile`, all-or-nothing imports with a dry run,
//! overview revisions, the input monitor, the Emergency Stop latch and the
//! force-test refusals and lease. Scripting hooks inject errors, latency,
//! provider sessions and wheel removal. Nothing here touches hardware.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use logicontrol_client::{ClientError, ClientResult, ControlApi};
use logicontrol_common::{ConfigurationId, DeviceId, Severity};
use logicontrol_protocol::LifecycleReason;
use logicontrol_protocol::catalog;
use logicontrol_protocol::control::*;
use logicontrol_protocol::ipc::{ErrorKind, ResultCode, limits};
use logicontrol_protocol::model::{
    DeviceLifecycleState, ForceTestDirection, RuntimeSettings, WheelIdentityStatus, WheelModel,
};
use time::OffsetDateTime;
use time::macros::datetime;
use uuid::Uuid;

/// One `ControlApi` method, for fault injection and call logs.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum Call {
    Overview,
    SelectWheel,
    Profiles,
    ValidateProfile,
    UpsertProfile,
    DeleteProfile,
    SetWheelDefault,
    ImportProfiles,
    RemoveWheelConfiguration,
    RecentApplications,
    StartInputMonitor,
    InputSnapshot,
    StopInputMonitor,
    Diagnostics,
    DiagnosticEvents,
    Telemetry,
    RuntimeSettings,
    SetRuntimeSettings,
    EmergencyStop,
    ResetEmergencyStop,
    SetForceTest,
    BrokerInfo,
    Shutdown,
}

/// A saved or connected wheel with its default and profiles.
#[derive(Clone, Debug)]
pub struct FakeWheel {
    pub info: WheelControlInfo,
    pub default: WheelTuningSettings,
    pub profiles: Vec<GameProfileInfo>,
}

#[derive(Clone, Debug)]
struct Session {
    application: String,
    executable: String,
}

#[derive(Debug)]
struct State {
    running: bool,
    wheels: Vec<FakeWheel>,
    /// The wheel selected with SelectWheel; `None` for automatic selection.
    manual: Option<DeviceId>,
    sessions: Vec<Session>,
    estop: bool,
    force: Option<(u64, ForceTestDirection, u64)>,
    force_log: Vec<ForceTestRequest>,
    monitor_owner: Option<u64>,
    input_seq: u64,
    synthetic_motion: bool,
    recent: Vec<RecentApplicationInfo>,
    events: Vec<DiagnosticEntry>,
    clock_ms: u64,
    next_uuid: u128,
    next_conn: u64,
    faults: HashMap<Call, VecDeque<ClientError>>,
    latency: Duration,
    calls: Vec<Call>,
    revision: u64,
    last_overview: Option<Overview>,
}

/// Shared in-memory broker state.
#[derive(Clone, Debug)]
pub struct FakeBroker {
    state: Arc<Mutex<State>>,
}

/// One connection to a [`FakeBroker`].
#[derive(Debug)]
pub struct FakeClient {
    broker: FakeBroker,
    conn: u64,
}

const BASE_TIME: OffsetDateTime = datetime!(2026-11-28 14:00:00 UTC);

fn broker_error(code: ResultCode, kind: ErrorKind, field: &str, message: &str) -> ClientError {
    ClientError::Broker {
        code,
        kind,
        field: (!field.is_empty()).then(|| field.to_owned()),
        message: message.to_owned(),
    }
}

fn issue(field: &str, kind: ErrorKind, message: &str) -> ValidationIssue {
    ValidationIssue {
        field: field.to_owned(),
        kind,
        message: message.to_owned(),
    }
}

impl Default for FakeBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeBroker {
    /// A running broker with no wheels.
    pub fn new() -> Self {
        Self::with_wheels(Vec::new())
    }

    pub fn with_wheels(wheels: Vec<FakeWheel>) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                running: true,
                wheels,
                manual: None,
                sessions: Vec::new(),
                estop: false,
                force: None,
                force_log: Vec::new(),
                monitor_owner: None,
                input_seq: 0,
                synthetic_motion: true,
                recent: demo::recent(),
                events: demo::events(),
                clock_ms: 0,
                next_uuid: 1,
                next_conn: 1,
                faults: HashMap::new(),
                latency: Duration::ZERO,
                calls: Vec::new(),
                revision: 0,
                last_overview: None,
            })),
        }
    }

    /// Driving Force GT connected and ready (with six profiles), a saved
    /// G27, and a saved Driving Force Pro (discrete ranges, two profiles).
    pub fn demo() -> Self {
        Self::with_wheels(vec![
            FakeWheel {
                info: demo::dfgt(true),
                default: demo::default_tuning(WheelModel::DrivingForceGT),
                profiles: demo::profiles(demo::DFGT_CONFIG, 900),
            },
            FakeWheel {
                info: demo::g27(),
                default: demo::default_tuning(WheelModel::G27),
                profiles: Vec::new(),
            },
            FakeWheel {
                info: demo::dfp(false),
                default: demo::default_tuning(WheelModel::DrivingForcePro),
                profiles: demo::profiles(demo::DFP_CONFIG, 200)
                    .into_iter()
                    .take(2)
                    .collect(),
            },
        ])
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Opens a new connection.
    pub fn connect(&self) -> FakeClient {
        let mut s = self.lock();
        let conn = s.next_conn;
        s.next_conn += 1;
        FakeClient {
            broker: self.clone(),
            conn,
        }
    }

    /// Boxed connection for worker factories.
    pub fn factory(&self) -> crate::worker::ApiFactory {
        let broker = self.clone();
        Box::new(move || Box::new(broker.connect()) as Box<dyn ControlApi>)
    }

    // ---- scripting -----------------------------------------------------------

    /// Stops or (re)starts the broker. A restart starts unlatched with no
    /// sessions, no monitor and no force test, like a fresh process.
    pub fn set_running(&self, running: bool) {
        let mut s = self.lock();
        if s.running != running {
            s.running = running;
            s.estop = false;
            s.sessions.clear();
            s.force = None;
            s.monitor_owner = None;
        }
    }

    pub fn is_running(&self) -> bool {
        self.lock().running
    }

    /// The next `times` calls of `call` fail with `error`.
    pub fn fail_next(&self, call: Call, error: ClientError, times: usize) {
        let mut s = self.lock();
        let queue = s.faults.entry(call).or_default();
        for _ in 0..times {
            queue.push_back(error.clone());
        }
    }

    pub fn set_latency(&self, latency: Duration) {
        self.lock().latency = latency;
    }

    /// A game connects through the provider DLL. Ends any force test.
    pub fn add_provider_session(&self, application: &str, executable: &str) {
        let mut s = self.lock();
        s.sessions.push(Session {
            application: application.to_owned(),
            executable: executable.to_owned(),
        });
        s.force = None;
    }

    pub fn clear_provider_sessions(&self) {
        self.lock().sessions.clear();
    }

    /// Deletes a wheel configuration (as another client would).
    pub fn remove_wheel(&self, wheel: ConfigurationId) {
        let mut s = self.lock();
        s.wheels.retain(|w| w.info.configuration_id != wheel);
        s.force = None;
    }

    /// Unplugs a wheel: it stays saved but is no longer connected or ready.
    pub fn disconnect_wheel(&self, wheel: ConfigurationId) {
        let mut s = self.lock();
        if let Some(w) = s
            .wheels
            .iter_mut()
            .find(|w| w.info.configuration_id == wheel)
        {
            w.info.device_id = None;
            w.info.presented_product_id = 0;
            w.info.device_path.clear();
            w.info.is_ready = false;
            w.info.lifecycle_state = DeviceLifecycleState::Absent;
        }
        s.force = None;
        s.monitor_owner = None;
    }

    pub fn set_identity(&self, wheel: ConfigurationId, status: WheelIdentityStatus) {
        let mut s = self.lock();
        if let Some(w) = s
            .wheels
            .iter_mut()
            .find(|w| w.info.configuration_id == wheel)
        {
            w.info.identity_status = status;
            if status == WheelIdentityStatus::Conflicting {
                w.info.is_ready = false;
                w.info.lifecycle_state = DeviceLifecycleState::Faulted;
                w.info.lifecycle_reason = LifecycleReason::AmbiguousPhysicalCorrelation;
            }
        }
    }

    pub fn latch_emergency_stop(&self) {
        let mut s = self.lock();
        s.estop = true;
        s.force = None;
    }

    /// Selects a wheel manually (as another client would).
    /// `None` returns to automatic selection.
    pub fn select_manual(&self, device: Option<DeviceId>) {
        self.lock().manual = device;
    }

    /// When off, the input snapshot only changes through [`Self::advance_input`].
    pub fn set_synthetic_motion(&self, on: bool) {
        self.lock().synthetic_motion = on;
    }

    pub fn advance_input(&self) {
        self.lock().input_seq += 1;
    }

    /// Advances the fake clock (force-test lease expiry).
    pub fn advance_ms(&self, ms: u64) {
        let mut s = self.lock();
        s.clock_ms += ms;
        let now = s.clock_ms;
        if s.force.is_some_and(|(_, _, deadline)| now > deadline) {
            s.force = None;
        }
    }

    pub fn calls(&self) -> Vec<Call> {
        self.lock().calls.clone()
    }

    pub fn count(&self, call: Call) -> usize {
        self.lock().calls.iter().filter(|c| **c == call).count()
    }

    pub fn clear_calls(&self) {
        self.lock().calls.clear();
    }

    /// Every accepted `SetForceTest` request, including stops.
    pub fn force_log(&self) -> Vec<ForceTestRequest> {
        self.lock().force_log.clone()
    }

    /// The running force-test direction, if any.
    pub fn force_active(&self) -> Option<ForceTestDirection> {
        self.lock().force.map(|(_, d, _)| d)
    }

    pub fn emergency_stop_latched(&self) -> bool {
        self.lock().estop
    }

    pub fn monitor_owner(&self) -> Option<u64> {
        self.lock().monitor_owner
    }

    pub fn stored_profiles(&self, wheel: ConfigurationId) -> Vec<GameProfileInfo> {
        self.lock()
            .wheels
            .iter()
            .find(|w| w.info.configuration_id == wheel)
            .map(|w| w.profiles.clone())
            .unwrap_or_default()
    }

    pub fn wheel_default(&self, wheel: ConfigurationId) -> Option<WheelTuningSettings> {
        self.lock()
            .wheels
            .iter()
            .find(|w| w.info.configuration_id == wheel)
            .map(|w| w.default)
    }
}

// ---- The store's profile rules ----------------------------------------------
//
// The fake answers as the real profile store (`logicontrol-store`) does,
// without depending on it: the same checks, issue order, field paths, error
// kinds, result codes and messages.

/// Most profiles one wheel keeps.
const MAX_PROFILES_PER_WHEEL: usize = 256;
/// Longest profile name, in characters (Unicode scalar values).
const MAX_NAME_CHARS: usize = 128;
/// Longest product name or publisher, in characters.
const MAX_PRODUCT_CHARS: usize = 256;
/// Longest normalised executable path, in characters.
const MAX_EXECUTABLE_PATH_CHARS: usize = 1024;

fn wheel_not_found_issue() -> ValidationIssue {
    issue(
        "wheelConfigurationId",
        ErrorKind::WheelNotFound,
        "The wheel configuration does not exist.",
    )
}

/// The broker's error for a rejected request, with the store's result code
/// for the issue's kind.
fn rejection(problem: ValidationIssue) -> ClientError {
    let code = match problem.kind {
        ErrorKind::WheelNotFound | ErrorKind::ProfileNotFound => ResultCode::NotFound,
        ErrorKind::DuplicateExecutable | ErrorKind::ProfileLimit | ErrorKind::WheelLimit => {
            ResultCode::Conflict
        }
        ErrorKind::Internal => ResultCode::InternalError,
        _ => ResultCode::InvalidArgument,
    };
    broker_error(code, problem.kind, &problem.field, &problem.message)
}

/// The profile an upsert updates; `Some(nil)` means a new profile.
fn requested_id(request: &UpsertProfileRequest) -> Option<Uuid> {
    request.id.filter(|id| !id.is_nil())
}

fn text_too_long(field: &str, maximum: usize) -> ValidationIssue {
    issue(
        field,
        ErrorKind::TextTooLong,
        &format!("Text cannot exceed {maximum} characters."),
    )
}

/// The checked text fields of a profile: trimmed, the path normalised.
struct ProfileFields {
    name: String,
    executable_path: String,
    product_name: String,
    publisher: String,
}

impl ProfileFields {
    /// Writes the fields and `settings` into `profile`, updated at `now`.
    fn apply(
        self,
        profile: &mut GameProfileInfo,
        settings: WheelTuningSettings,
        now: OffsetDateTime,
    ) {
        profile.name = self.name;
        profile.executable_path = self.executable_path;
        profile.product_name = self.product_name;
        profile.publisher = self.publisher;
        profile.settings = settings;
        profile.updated_at = now;
    }
}

/// Checks every field and appends one issue per problem, in the store's
/// order: name, path, product name, publisher, then the settings for a wheel
/// of `model` (skipped when the wheel is unknown). `None` when an issue was
/// appended.
fn check_profile_fields(
    model: Option<WheelModel>,
    name: &str,
    executable_path: &str,
    product_name: &str,
    publisher: &str,
    settings: &WheelTuningSettings,
    issues: &mut Vec<ValidationIssue>,
) -> Option<ProfileFields> {
    let before = issues.len();
    let name = name.trim();
    if name.is_empty() {
        issues.push(issue(
            "name",
            ErrorKind::NameRequired,
            "A profile name is required.",
        ));
    } else if name.chars().count() > MAX_NAME_CHARS {
        issues.push(text_too_long("name", MAX_NAME_CHARS));
    }
    let executable_path = match normalize_executable_path(executable_path) {
        Ok(path) => Some(path),
        Err((kind, message)) => {
            issues.push(issue("executablePath", kind, message));
            None
        }
    };
    let product_name = product_name.trim();
    if product_name.chars().count() > MAX_PRODUCT_CHARS {
        issues.push(text_too_long("productName", MAX_PRODUCT_CHARS));
    }
    let publisher = publisher.trim();
    if publisher.chars().count() > MAX_PRODUCT_CHARS {
        issues.push(text_too_long("publisher", MAX_PRODUCT_CHARS));
    }
    if let Some(model) = model {
        check_settings(model, settings, issues);
    }
    if issues.len() != before {
        return None;
    }
    Some(ProfileFields {
        name: name.to_owned(),
        executable_path: executable_path?,
        product_name: product_name.to_owned(),
        publisher: publisher.to_owned(),
    })
}

/// One issue per invalid part of `settings`: an unsupported range first,
/// then each percentage outside `0..=100` under its own field path.
fn check_settings(
    model: WheelModel,
    settings: &WheelTuningSettings,
    issues: &mut Vec<ValidationIssue>,
) {
    if let Err(error @ TuningValidationError::RangeUnsupported { .. }) =
        validate_tuning(settings, catalog::definition(model))
    {
        issues.push(issue(
            "settings.rangeDegrees",
            error.error_kind(),
            &error.to_string(),
        ));
    }
    let out_of_range = TuningValidationError::PercentOutOfRange;
    for (field, value) in [
        ("settings.masterPercent", settings.master_percent),
        ("settings.periodicPercent", settings.periodic_percent),
        ("settings.springPercent", settings.spring_percent),
        ("settings.damperPercent", settings.damper_percent),
        ("settings.frictionPercent", settings.friction_percent),
        (
            "settings.idleAutocenterPercent",
            settings.idle_autocenter_percent,
        ),
        ("settings.softStopPercent", settings.soft_stop_percent),
    ] {
        if !(0..=100).contains(&value) {
            issues.push(issue(
                field,
                out_of_range.error_kind(),
                &out_of_range.to_string(),
            ));
        }
    }
}

/// The store's executable path rules: the trimmed input must be an absolute
/// Windows path with an `.exe` extension; it is normalised with
/// [`std::path::absolute`] and may be at most 1024 characters long.
fn normalize_executable_path(input: &str) -> Result<String, (ErrorKind, &'static str)> {
    let not_executable = |message| (ErrorKind::PathNotExecutable, message);
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err((ErrorKind::PathRequired, "An executable path is required."));
    }
    if trimmed.contains('\0') {
        return Err(not_executable(
            "The executable path contains a null character.",
        ));
    }
    let path = std::path::Path::new(trimmed);
    if !path.is_absolute() {
        return Err(not_executable(
            "The executable path must be fully qualified.",
        ));
    }
    let unresolvable = || not_executable("The executable path could not be resolved.");
    let absolute = std::path::absolute(path).map_err(|_| unresolvable())?;
    let ends_with_separator = absolute
        .as_os_str()
        .to_string_lossy()
        .ends_with(['\\', '/']);
    let is_exe = !ends_with_separator
        && absolute
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return Err(not_executable(
            "A profile executable must have an .exe extension.",
        ));
    }
    let text = absolute
        .into_os_string()
        .into_string()
        .map_err(|_| unresolvable())?;
    if text.chars().count() > MAX_EXECUTABLE_PATH_CHARS {
        return Err((
            ErrorKind::PathTooLong,
            "The executable path cannot exceed 1024 characters.",
        ));
    }
    Ok(text)
}

/// Whether two normalised paths name the same executable (equal lowercase
/// forms).
fn same_executable(a: &str, b: &str) -> bool {
    a == b || a.to_lowercase() == b.to_lowercase()
}

impl State {
    fn now(&self) -> OffsetDateTime {
        BASE_TIME + Duration::from_millis(self.clock_ms)
    }

    fn uuid(&mut self) -> Uuid {
        let id = Uuid::from_u128(0xf00d_0000_0000_0000_0000_0000_0000_0000 + self.next_uuid);
        self.next_uuid += 1;
        id
    }

    fn selected_index(&self) -> Option<usize> {
        match self.manual {
            // Automatic: the only connected wheel; with several connected
            // the user has to choose one.
            None => {
                let mut connected = self
                    .wheels
                    .iter()
                    .enumerate()
                    .filter(|(_, w)| w.info.device_id.is_some())
                    .map(|(index, _)| index);
                match (connected.next(), connected.next()) {
                    (Some(only), None) => Some(only),
                    _ => None,
                }
            }
            Some(manual) => self
                .wheels
                .iter()
                .position(|w| w.info.device_id == Some(manual)),
        }
    }

    fn wheel_mut(&mut self, id: ConfigurationId) -> ClientResult<&mut FakeWheel> {
        self.wheels
            .iter_mut()
            .find(|w| w.info.configuration_id == id)
            .ok_or_else(|| rejection(wheel_not_found_issue()))
    }

    fn overview(&mut self) -> Overview {
        let selected = self.selected_index();
        let mut wheels: Vec<WheelControlInfo> =
            self.wheels.iter().map(|w| w.info.clone()).collect();
        for (i, w) in wheels.iter_mut().enumerate() {
            w.is_selected = Some(i) == selected;
        }
        let sel = selected.and_then(|i| self.wheels.get(i));
        let session = self.sessions.first();
        let profile = match (sel, session) {
            (Some(w), Some(s)) => w
                .profiles
                .iter()
                .find(|p| same_executable(&p.executable_path, &s.executable)),
            _ => None,
        };
        let mut overview = Overview {
            revision: 0,
            device_ready: sel.is_some_and(|w| w.info.is_ready),
            emergency_stop_latched: self.estop,
            has_active_effects: !self.sessions.is_empty(),
            provider_session_count: self.sessions.len() as u32,
            downloaded_effect_count: self.sessions.len() as u32 * 2,
            pinned_device_id: self.manual,
            active_configuration_id: sel.map(|w| w.info.configuration_id),
            lifecycle_state: sel.map_or(DeviceLifecycleState::Absent, |w| w.info.lifecycle_state),
            lifecycle_reason: sel.map_or_else(
                || {
                    if self.wheels.iter().any(|w| w.info.device_id.is_some()) {
                        LifecycleReason::SelectionRequired
                    } else {
                        LifecycleReason::NoSupportedWheel
                    }
                },
                |w| w.info.lifecycle_reason,
            ),
            active_executable_path: session.map(|s| s.executable.clone()),
            active_application_name: session.map(|s| s.application.clone()),
            active_profile_name: profile.map(|p| p.name.clone()),
            active_settings: profile
                .map(|p| p.settings)
                .or(sel.map(|w| w.default))
                .unwrap_or_default(),
            wheels,
            telemetry: TelemetrySummary {
                ticks: 1_284_512,
                missed_deadlines: 2,
                write_failures: 1,
            },
            store_warning: None,
        };
        // The revision changes exactly when anything else does.
        let changed = self.last_overview.as_ref().is_none_or(|last| {
            let mut probe = overview.clone();
            probe.revision = last.revision;
            probe != *last
        });
        if changed {
            self.revision += 1;
        }
        overview.revision = self.revision;
        self.last_overview = Some(overview.clone());
        overview
    }

    /// Exactly the checks UpsertProfile runs, every problem in the store's
    /// order: the wheel, name, executable path, product name, publisher,
    /// settings, then the profile ID, a duplicate executable and the profile
    /// limit. The checked fields come with an empty report.
    fn validate(&self, r: &UpsertProfileRequest) -> (Vec<ValidationIssue>, Option<ProfileFields>) {
        let mut issues = Vec::new();
        let wheel = self
            .wheels
            .iter()
            .find(|w| w.info.configuration_id == r.wheel_configuration_id);
        if wheel.is_none() {
            issues.push(wheel_not_found_issue());
        }
        let checked = check_profile_fields(
            wheel.map(|w| w.info.model),
            &r.name,
            &r.executable_path,
            &r.product_name,
            &r.publisher,
            &r.settings,
            &mut issues,
        );
        let Some(wheel) = wheel else {
            return (issues, None);
        };
        let id = requested_id(r);
        if let Some(id) = id
            && !wheel.profiles.iter().any(|p| p.id == id)
        {
            issues.push(issue(
                "id",
                ErrorKind::ProfileNotFound,
                "The profile does not exist.",
            ));
        }
        if let Some(checked) = &checked
            && wheel.profiles.iter().any(|p| {
                Some(p.id) != id && same_executable(&checked.executable_path, &p.executable_path)
            })
        {
            issues.push(issue(
                "executablePath",
                ErrorKind::DuplicateExecutable,
                "A profile already exists for this executable.",
            ));
        }
        if id.is_none() && wheel.profiles.len() >= MAX_PROFILES_PER_WHEEL {
            issues.push(issue(
                "",
                ErrorKind::ProfileLimit,
                "The wheel profile limit has been reached.",
            ));
        }
        if issues.is_empty() {
            (issues, checked)
        } else {
            (issues, None)
        }
    }

    fn upsert(&mut self, r: &UpsertProfileRequest) -> ClientResult<GameProfileInfo> {
        let (issues, checked) = self.validate(r);
        let checked = match (issues.into_iter().next(), checked) {
            (Some(first), _) => return Err(rejection(first)),
            (None, Some(checked)) => checked,
            (None, None) => {
                return Err(rejection(issue(
                    "",
                    ErrorKind::Internal,
                    "validation produced no result",
                )));
            }
        };
        let now = self.now();
        let new_id = self.uuid();
        let wheel = self.wheel_mut(r.wheel_configuration_id)?;
        let existing =
            requested_id(r).and_then(|id| wheel.profiles.iter().position(|p| p.id == id));
        let profile = match existing {
            Some(index) => &mut wheel.profiles[index],
            None => {
                wheel.profiles.push(GameProfileInfo {
                    id: new_id,
                    wheel_configuration_id: r.wheel_configuration_id,
                    name: String::new(),
                    executable_path: String::new(),
                    product_name: String::new(),
                    publisher: String::new(),
                    settings: r.settings,
                    created_at: now,
                    updated_at: now,
                    last_used_at: None,
                });
                let last = wheel.profiles.len() - 1;
                &mut wheel.profiles[last]
            }
        };
        checked.apply(profile, r.settings, now);
        Ok(profile.clone())
    }

    /// The store's import: document-level checks fail the call (unknown
    /// wheel, schema, model, size); every entry is checked like an upsert, in
    /// document order; all or nothing.
    fn import(&mut self, r: &ImportRequest) -> ClientResult<ImportSummary> {
        let now = self.now();
        let wheel = self
            .wheels
            .iter()
            .find(|w| w.info.configuration_id == r.wheel_configuration_id)
            .cloned()
            .ok_or_else(|| rejection(wheel_not_found_issue()))?;
        let doc = &r.document;
        if doc.schema_version != ProfileExportDocument::SCHEMA_VERSION {
            return Err(rejection(issue(
                "document.schemaVersion",
                ErrorKind::ImportSchemaUnsupported,
                &format!(
                    "Profile export schema {} is not supported.",
                    doc.schema_version
                ),
            )));
        }
        if doc.model != wheel.info.model {
            return Err(rejection(issue(
                "document.model",
                ErrorKind::ImportModelMismatch,
                "The profiles were exported for a different wheel model.",
            )));
        }
        if doc.profiles.len() > MAX_PROFILES_PER_WHEEL {
            return Err(rejection(issue(
                "document.profiles",
                ErrorKind::ImportTooLarge,
                &format!("An import can contain at most {MAX_PROFILES_PER_WHEEL} profiles."),
            )));
        }
        let mut entries = Vec::with_capacity(doc.profiles.len());
        // (entry index, checked fields, existing profile index)
        let mut accepted: Vec<(usize, ProfileFields, Option<usize>)> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        let mut added = 0;
        for (index, p) in doc.profiles.iter().enumerate() {
            let reject = |problem: ValidationIssue, path: String| ImportEntry {
                index: index as u32,
                name: p.name.clone(),
                executable_path: path,
                action: ImportAction::Reject,
                issue: Some(problem),
            };
            let mut issues = Vec::new();
            let Some(checked) = check_profile_fields(
                Some(wheel.info.model),
                &p.name,
                &p.executable_path,
                &p.product_name,
                &p.publisher,
                &p.settings,
                &mut issues,
            ) else {
                let first = issues.into_iter().next().unwrap_or_else(|| {
                    issue("", ErrorKind::Unspecified, "The profile is invalid.")
                });
                entries.push(reject(first, p.executable_path.clone()));
                continue;
            };
            let path = checked.executable_path.clone();
            if seen.iter().any(|s| same_executable(s, &path)) {
                entries.push(reject(
                    issue(
                        "executablePath",
                        ErrorKind::DuplicateExecutable,
                        "The import contains another profile for this executable.",
                    ),
                    path,
                ));
                continue;
            }
            seen.push(path.clone());
            let existing = wheel
                .profiles
                .iter()
                .position(|e| same_executable(&path, &e.executable_path));
            let action = match (existing, r.conflict) {
                (Some(_), ImportConflictPolicy::Skip) => ImportAction::Skip,
                (Some(_), ImportConflictPolicy::Replace) => ImportAction::Replace,
                (None, _) if wheel.profiles.len() + added >= MAX_PROFILES_PER_WHEEL => {
                    entries.push(reject(
                        issue(
                            "",
                            ErrorKind::ProfileLimit,
                            "The wheel profile limit has been reached.",
                        ),
                        path,
                    ));
                    continue;
                }
                (None, _) => {
                    added += 1;
                    ImportAction::Add
                }
            };
            entries.push(ImportEntry {
                index: index as u32,
                name: checked.name.clone(),
                executable_path: path,
                action,
                issue: None,
            });
            if action != ImportAction::Skip {
                accepted.push((index, checked, existing));
            }
        }
        let n = |a: ImportAction| entries.iter().filter(|e| e.action == a).count() as u32;
        let rejected = n(ImportAction::Reject);
        let committed = !r.dry_run && rejected == 0;
        if committed {
            let mut ids = Vec::new();
            for _ in accepted
                .iter()
                .filter(|(_, _, existing)| existing.is_none())
            {
                ids.push(self.uuid());
            }
            let mut ids = ids.into_iter();
            let target = self.wheel_mut(r.wheel_configuration_id)?;
            for (index, checked, existing) in accepted {
                let settings = doc.profiles[index].settings;
                match existing {
                    Some(existing) => checked.apply(&mut target.profiles[existing], settings, now),
                    None => {
                        let mut profile = GameProfileInfo {
                            id: ids.next().unwrap_or_default(),
                            wheel_configuration_id: r.wheel_configuration_id,
                            name: String::new(),
                            executable_path: String::new(),
                            product_name: String::new(),
                            publisher: String::new(),
                            settings,
                            created_at: now,
                            updated_at: now,
                            last_used_at: None,
                        };
                        checked.apply(&mut profile, settings, now);
                        target.profiles.push(profile);
                    }
                }
            }
        }
        Ok(ImportSummary {
            added: n(ImportAction::Add),
            replaced: n(ImportAction::Replace),
            skipped: n(ImportAction::Skip),
            rejected,
            committed,
            entries,
        })
    }

    fn snapshot(&mut self, conn: u64, after: u64) -> Option<InputSnapshot> {
        if self.monitor_owner != Some(conn) {
            return None;
        }
        if self.synthetic_motion {
            self.input_seq += 1;
        }
        if self.input_seq <= after {
            return None;
        }
        let t = self.input_seq as f64;
        let steering = (0.5 + 0.35 * (t * 0.05).sin()).clamp(0.0, 1.0);
        let accel = (0.5 + 0.5 * (t * 0.03).sin()).clamp(0.0, 1.0);
        let axis = |usage: u16, name: &str, n: f64, max: i32| InputControlValue {
            usage_page: 0x01,
            usage,
            name: name.to_owned(),
            raw_value: (n * f64::from(max)).round() as i32,
            logical_minimum: 0,
            logical_maximum: max,
            normalized_value: n,
        };
        Some(InputSnapshot {
            is_monitoring: true,
            sequence: self.input_seq,
            sampled_at: self.now(),
            axes: vec![
                axis(0x30, "Steering", steering, 16_383),
                axis(0x31, "Y axis", accel, 255),
                axis(0x35, "Z rotation", 0.0, 255),
                InputControlValue {
                    usage_page: 0x01,
                    usage: 0x39,
                    name: "Hat switch".into(),
                    raw_value: 8,
                    logical_minimum: 0,
                    logical_maximum: 7,
                    normalized_value: 1.0,
                },
            ],
            pressed_buttons: if (self.input_seq / 30).is_multiple_of(2) {
                vec![3, 9]
            } else {
                vec![]
            },
            error: None,
        })
    }

    fn force_test(&mut self, conn: u64, r: &ForceTestRequest) -> ClientResult<ForceTestLease> {
        let lease = ForceTestLease {
            lease_ms: limits::FORCE_TEST_LEASE_MS,
        };
        if r.direction == ForceTestDirection::Stop {
            self.force_log.push(*r);
            if self.force.is_some_and(|(owner, _, _)| owner == conn) {
                self.force = None;
            }
            return Ok(lease);
        }
        if self.estop {
            return Err(broker_error(
                ResultCode::EmergencyStopLatched,
                ErrorKind::EmergencyStopLatched,
                "",
                "Emergency Stop is latched",
            ));
        }
        let Some(sel) = self.selected_index().and_then(|i| self.wheels.get(i)) else {
            return Err(broker_error(
                ResultCode::DeviceNotReady,
                ErrorKind::WheelNotReady,
                "",
                "no wheel selected",
            ));
        };
        if sel.info.identity_status != WheelIdentityStatus::Confirmed {
            return Err(broker_error(
                ResultCode::Conflict,
                ErrorKind::AmbiguousWheel,
                "",
                "ambiguous wheel",
            ));
        }
        if !sel.info.is_ready {
            return Err(broker_error(
                ResultCode::DeviceNotReady,
                ErrorKind::WheelNotReady,
                "",
                "wheel not ready",
            ));
        }
        if !self.sessions.is_empty() {
            return Err(broker_error(
                ResultCode::Conflict,
                ErrorKind::ProviderActive,
                "",
                "a provider is connected",
            ));
        }
        let i = &sel.info;
        if r.wheel_configuration_id != i.configuration_id
            || r.model != i.model
            || r.vendor_id != i.vendor_id
            || r.product_id != i.presented_product_id
            || r.revision != i.version_number
        {
            return Err(broker_error(
                ResultCode::InvalidArgument,
                ErrorKind::ForceTestIdentityMismatch,
                "model",
                "identity does not match the selected wheel",
            ));
        }
        if let Some((owner, _, _)) = self.force
            && owner != conn
        {
            return Err(broker_error(
                ResultCode::Conflict,
                ErrorKind::Unspecified,
                "",
                "another client runs the test",
            ));
        }
        self.force_log.push(*r);
        self.force = Some((
            conn,
            r.direction,
            self.clock_ms + u64::from(limits::FORCE_TEST_LEASE_MS),
        ));
        Ok(lease)
    }
}

impl FakeClient {
    pub fn id(&self) -> u64 {
        self.conn
    }

    /// The broker this client is connected to.
    pub fn broker(&self) -> &FakeBroker {
        &self.broker
    }

    fn call<T>(
        &mut self,
        call: Call,
        f: impl FnOnce(&mut State, u64) -> ClientResult<T>,
    ) -> ClientResult<T> {
        let latency = {
            let mut s = self.broker.lock();
            s.calls.push(call);
            s.latency
        };
        if !latency.is_zero() {
            std::thread::sleep(latency);
        }
        let mut s = self.broker.lock();
        if let Some(error) = s.faults.get_mut(&call).and_then(VecDeque::pop_front) {
            return Err(error);
        }
        if !s.running {
            return Err(ClientError::NotRunning);
        }
        f(&mut s, self.conn)
    }
}

impl Drop for FakeClient {
    fn drop(&mut self) {
        // Closing a connection ends what it owned, as on the real pipe.
        let mut s = self.broker.lock();
        if s.monitor_owner == Some(self.conn) {
            s.monitor_owner = None;
        }
        if s.force.is_some_and(|(owner, _, _)| owner == self.conn) {
            s.force = None;
        }
    }
}

impl ControlApi for FakeClient {
    fn overview(&mut self, if_changed_since: Option<u64>) -> ClientResult<Option<Overview>> {
        self.call(Call::Overview, |s, _| {
            let overview = s.overview();
            Ok((if_changed_since != Some(overview.revision)).then_some(overview))
        })
    }

    fn select_wheel(&mut self, device: Option<DeviceId>) -> ClientResult<Overview> {
        self.call(Call::SelectWheel, |s, _| {
            if let Some(device) = device {
                let wheel = s
                    .wheels
                    .iter()
                    .find(|w| w.info.device_id == Some(device))
                    .ok_or_else(|| {
                        broker_error(
                            ResultCode::NotFound,
                            ErrorKind::WheelNotFound,
                            "deviceId",
                            "no such device",
                        )
                    })?;
                if wheel.info.identity_status != WheelIdentityStatus::Confirmed {
                    return Err(broker_error(
                        ResultCode::Conflict,
                        ErrorKind::IdentityConflict,
                        "deviceId",
                        "ambiguous wheel",
                    ));
                }
            }
            s.manual = device;
            s.force = None;
            Ok(s.overview())
        })
    }

    fn profiles(&mut self, wheel: ConfigurationId) -> ClientResult<WheelProfileSet> {
        self.call(Call::Profiles, |s, _| {
            let w = s.wheel_mut(wheel)?;
            Ok(WheelProfileSet {
                wheel_configuration_id: wheel,
                model: w.info.model,
                wheel_display_name: w.info.display_name.clone(),
                default_settings: w.default,
                profiles: w.profiles.clone(),
            })
        })
    }

    fn validate_profile(
        &mut self,
        request: &UpsertProfileRequest,
    ) -> ClientResult<ValidationReport> {
        self.call(Call::ValidateProfile, |s, _| {
            Ok(ValidationReport {
                issues: s.validate(request).0,
            })
        })
    }

    fn upsert_profile(&mut self, request: &UpsertProfileRequest) -> ClientResult<GameProfileInfo> {
        self.call(Call::UpsertProfile, |s, _| s.upsert(request))
    }

    fn delete_profile(&mut self, request: &DeleteProfileRequest) -> ClientResult<()> {
        self.call(Call::DeleteProfile, |s, _| {
            let w = s.wheel_mut(request.wheel_configuration_id)?;
            let before = w.profiles.len();
            w.profiles.retain(|p| p.id != request.profile_id);
            if w.profiles.len() == before {
                return Err(rejection(issue(
                    "profileId",
                    ErrorKind::ProfileNotFound,
                    "The profile does not exist.",
                )));
            }
            Ok(())
        })
    }

    fn set_wheel_default(
        &mut self,
        request: &SetWheelDefaultRequest,
    ) -> ClientResult<WheelProfileSet> {
        self.call(Call::SetWheelDefault, |s, _| {
            let w = s.wheel_mut(request.wheel_configuration_id)?;
            if let Err(e) = validate_tuning(&request.settings, catalog::definition(w.info.model)) {
                let field = if e.error_kind() == ErrorKind::RangeUnsupported {
                    "settings.rangeDegrees"
                } else {
                    "settings"
                };
                return Err(broker_error(
                    ResultCode::InvalidArgument,
                    e.error_kind(),
                    field,
                    &e.to_string(),
                ));
            }
            w.default = request.settings;
            Ok(WheelProfileSet {
                wheel_configuration_id: request.wheel_configuration_id,
                model: w.info.model,
                wheel_display_name: w.info.display_name.clone(),
                default_settings: w.default,
                profiles: w.profiles.clone(),
            })
        })
    }

    fn import_profiles(&mut self, request: &ImportRequest) -> ClientResult<ImportSummary> {
        self.call(Call::ImportProfiles, |s, _| s.import(request))
    }

    fn remove_wheel_configuration(&mut self, wheel: ConfigurationId) -> ClientResult<()> {
        self.call(Call::RemoveWheelConfiguration, |s, _| {
            let w = s.wheel_mut(wheel)?;
            if w.info.device_id.is_some() {
                return Err(broker_error(
                    ResultCode::Conflict,
                    ErrorKind::WheelConnected,
                    "wheelConfigurationId",
                    "wheel is connected",
                ));
            }
            s.wheels.retain(|w| w.info.configuration_id != wheel);
            Ok(())
        })
    }

    fn recent_applications(&mut self) -> ClientResult<Vec<RecentApplicationInfo>> {
        self.call(Call::RecentApplications, |s, _| Ok(s.recent.clone()))
    }

    fn start_input_monitor(&mut self) -> ClientResult<()> {
        self.call(Call::StartInputMonitor, |s, conn| {
            let ready = s
                .selected_index()
                .and_then(|i| s.wheels.get(i))
                .is_some_and(|w| w.info.is_ready);
            if !ready {
                return Err(broker_error(
                    ResultCode::DeviceNotReady,
                    ErrorKind::WheelNotReady,
                    "",
                    "no ready wheel",
                ));
            }
            match s.monitor_owner {
                Some(owner) if owner != conn => Err(broker_error(
                    ResultCode::Conflict,
                    ErrorKind::InputMonitorBusy,
                    "",
                    "another client monitors input",
                )),
                _ => {
                    s.monitor_owner = Some(conn);
                    Ok(())
                }
            }
        })
    }

    fn input_snapshot(&mut self, after_sequence: u64) -> ClientResult<Option<InputSnapshot>> {
        self.call(Call::InputSnapshot, |s, conn| {
            Ok(s.snapshot(conn, after_sequence))
        })
    }

    fn stop_input_monitor(&mut self) -> ClientResult<()> {
        self.call(Call::StopInputMonitor, |s, conn| {
            if s.monitor_owner == Some(conn) {
                s.monitor_owner = None;
            }
            Ok(())
        })
    }

    fn diagnostics(&mut self) -> ClientResult<DiagnosticSnapshot> {
        self.call(Call::Diagnostics, |s, _| {
            Ok(DiagnosticSnapshot {
                broker_version: "0.3.0 (simulated)".into(),
                operating_system: "Windows 11 (simulated)".into(),
                memory_integrity_enabled: Some(true),
                overview: s.overview(),
                telemetry: demo::telemetry(),
                recent_events: s.events.iter().take(32).cloned().collect(),
            })
        })
    }

    fn diagnostic_events(
        &mut self,
        request: &DiagnosticPageRequest,
    ) -> ClientResult<DiagnosticEventPage> {
        self.call(Call::DiagnosticEvents, |s, _| {
            if !(1..=256).contains(&request.count) {
                return Err(broker_error(
                    ResultCode::InvalidArgument,
                    ErrorKind::MalformedRequest,
                    "count",
                    "count out of range",
                ));
            }
            let filtered: Vec<&DiagnosticEntry> = s
                .events
                .iter()
                .filter(|e| request.min_severity.is_none_or(|m| e.severity >= m))
                .collect();
            Ok(DiagnosticEventPage {
                offset: request.offset,
                total_count: filtered.len() as u32,
                entries: filtered
                    .into_iter()
                    .skip(request.offset as usize)
                    .take(request.count as usize)
                    .cloned()
                    .collect(),
            })
        })
    }

    fn telemetry(&mut self) -> ClientResult<BrokerTelemetryStatus> {
        self.call(Call::Telemetry, |_, _| Ok(demo::telemetry()))
    }

    fn runtime_settings(&mut self) -> ClientResult<RuntimeSettings> {
        self.call(Call::RuntimeSettings, |_, _| Ok(RuntimeSettings::DEFAULT))
    }

    fn set_runtime_settings(&mut self, _settings: &RuntimeSettings) -> ClientResult<()> {
        self.call(Call::SetRuntimeSettings, |_, _| Ok(()))
    }

    fn emergency_stop(&mut self) -> ClientResult<()> {
        self.call(Call::EmergencyStop, |s, _| {
            s.estop = true;
            s.force = None;
            Ok(())
        })
    }

    fn reset_emergency_stop(&mut self) -> ClientResult<()> {
        self.call(Call::ResetEmergencyStop, |s, _| {
            s.estop = false;
            Ok(())
        })
    }

    fn set_force_test(&mut self, request: &ForceTestRequest) -> ClientResult<ForceTestLease> {
        self.call(Call::SetForceTest, |s, conn| s.force_test(conn, request))
    }

    fn broker_info(&mut self) -> ClientResult<BrokerInfo> {
        self.call(Call::BrokerInfo, |_, _| {
            Ok(BrokerInfo {
                version: "0.3.0 (simulated)".into(),
                protocol_major: 2,
                protocol_minor: 0,
                pid: 4242,
                executable_path: r"C:\Program Files\LogiControl\LogiControl.Broker.exe".into(),
                profile_store_path: r"C:\Users\Example\AppData\Local\LogiControl\profiles.v2.json"
                    .into(),
                log_directory: r"C:\Users\Example\AppData\Local\LogiControl\logs".into(),
                build_id: String::new(),
                fake_hid: true,
                soft_stop_enabled: false,
            })
        })
    }

    fn shutdown(&mut self, _reason: &str) -> ClientResult<()> {
        self.call(Call::Shutdown, |s, _| {
            s.running = false;
            s.force = None;
            s.monitor_owner = None;
            s.sessions.clear();
            Ok(())
        })
    }
}

/// A `ControlApi` that never reaches a broker (`NotRunning` for every call):
/// the non-mock build of this package.
#[derive(Debug, Default)]
pub struct NoBroker;

impl ControlApi for NoBroker {
    fn overview(&mut self, _: Option<u64>) -> ClientResult<Option<Overview>> {
        Err(ClientError::NotRunning)
    }
    fn select_wheel(&mut self, _: Option<DeviceId>) -> ClientResult<Overview> {
        Err(ClientError::NotRunning)
    }
    fn profiles(&mut self, _: ConfigurationId) -> ClientResult<WheelProfileSet> {
        Err(ClientError::NotRunning)
    }
    fn validate_profile(&mut self, _: &UpsertProfileRequest) -> ClientResult<ValidationReport> {
        Err(ClientError::NotRunning)
    }
    fn upsert_profile(&mut self, _: &UpsertProfileRequest) -> ClientResult<GameProfileInfo> {
        Err(ClientError::NotRunning)
    }
    fn delete_profile(&mut self, _: &DeleteProfileRequest) -> ClientResult<()> {
        Err(ClientError::NotRunning)
    }
    fn set_wheel_default(&mut self, _: &SetWheelDefaultRequest) -> ClientResult<WheelProfileSet> {
        Err(ClientError::NotRunning)
    }
    fn import_profiles(&mut self, _: &ImportRequest) -> ClientResult<ImportSummary> {
        Err(ClientError::NotRunning)
    }
    fn remove_wheel_configuration(&mut self, _: ConfigurationId) -> ClientResult<()> {
        Err(ClientError::NotRunning)
    }
    fn recent_applications(&mut self) -> ClientResult<Vec<RecentApplicationInfo>> {
        Err(ClientError::NotRunning)
    }
    fn start_input_monitor(&mut self) -> ClientResult<()> {
        Err(ClientError::NotRunning)
    }
    fn input_snapshot(&mut self, _: u64) -> ClientResult<Option<InputSnapshot>> {
        Err(ClientError::NotRunning)
    }
    fn stop_input_monitor(&mut self) -> ClientResult<()> {
        Err(ClientError::NotRunning)
    }
    fn diagnostics(&mut self) -> ClientResult<DiagnosticSnapshot> {
        Err(ClientError::NotRunning)
    }
    fn diagnostic_events(
        &mut self,
        _: &DiagnosticPageRequest,
    ) -> ClientResult<DiagnosticEventPage> {
        Err(ClientError::NotRunning)
    }
    fn telemetry(&mut self) -> ClientResult<BrokerTelemetryStatus> {
        Err(ClientError::NotRunning)
    }
    fn runtime_settings(&mut self) -> ClientResult<RuntimeSettings> {
        Err(ClientError::NotRunning)
    }
    fn set_runtime_settings(&mut self, _: &RuntimeSettings) -> ClientResult<()> {
        Err(ClientError::NotRunning)
    }
    fn emergency_stop(&mut self) -> ClientResult<()> {
        Err(ClientError::NotRunning)
    }
    fn reset_emergency_stop(&mut self) -> ClientResult<()> {
        Err(ClientError::NotRunning)
    }
    fn set_force_test(&mut self, _: &ForceTestRequest) -> ClientResult<ForceTestLease> {
        Err(ClientError::NotRunning)
    }
    fn broker_info(&mut self) -> ClientResult<BrokerInfo> {
        Err(ClientError::NotRunning)
    }
    fn shutdown(&mut self, _: &str) -> ClientResult<()> {
        Err(ClientError::NotRunning)
    }
}

/// Realistic demo records: wheels, profiles, recent applications, events.
pub mod demo {
    use super::*;

    pub const DFGT_CONFIG: ConfigurationId =
        ConfigurationId(Uuid::from_u128(0x6f1c_2a10_8d4e_4b7a_9c11_0000_0000_0001));
    pub const G27_CONFIG: ConfigurationId =
        ConfigurationId(Uuid::from_u128(0x6f1c_2a10_8d4e_4b7a_9c11_0000_0000_0002));
    pub const DFP_CONFIG: ConfigurationId =
        ConfigurationId(Uuid::from_u128(0x6f1c_2a10_8d4e_4b7a_9c11_0000_0000_0003));
    pub const DFGT_GHOST_CONFIG: ConfigurationId =
        ConfigurationId(Uuid::from_u128(0x6f1c_2a10_8d4e_4b7a_9c11_0000_0000_0004));

    pub const AC_EXE: &str = r"C:\Program Files (x86)\Steam\steamapps\common\assettocorsa\acs.exe";

    fn time(minute: u8, second: u8) -> OffsetDateTime {
        BASE_TIME
            .replace_minute(minute)
            .and_then(|t| t.replace_second(second))
            .unwrap_or(BASE_TIME)
    }

    pub fn dfgt(connected: bool) -> WheelControlInfo {
        WheelControlInfo {
            configuration_id: DFGT_CONFIG,
            device_id: if connected { DeviceId::new(3) } else { None },
            model: WheelModel::DrivingForceGT,
            display_name: "Driving Force GT".into(),
            vendor_id: 0x046D,
            presented_product_id: if connected { 0xC29A } else { 0 },
            version_number: 0x1326,
            device_path: if connected {
                r"\\?\HID#VID_046D&PID_C29A#7&2b1c3a0e&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}".into()
            } else {
                String::new()
            },
            lifecycle_state: if connected {
                DeviceLifecycleState::Attached
            } else {
                DeviceLifecycleState::Absent
            },
            lifecycle_reason: if connected {
                LifecycleReason::OutputReady
            } else {
                LifecycleReason::Saved
            },
            is_selected: false,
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

    pub fn g27() -> WheelControlInfo {
        WheelControlInfo {
            configuration_id: G27_CONFIG,
            device_id: None,
            model: WheelModel::G27,
            display_name: "G27 Racing Wheel".into(),
            vendor_id: 0x046D,
            presented_product_id: 0,
            version_number: 0x1230,
            device_path: String::new(),
            lifecycle_state: DeviceLifecycleState::Absent,
            lifecycle_reason: LifecycleReason::SelectedDeviceAbsent,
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

    pub fn dfp(connected: bool) -> WheelControlInfo {
        WheelControlInfo {
            configuration_id: DFP_CONFIG,
            device_id: if connected { DeviceId::new(5) } else { None },
            model: WheelModel::DrivingForcePro,
            display_name: "Driving Force Pro".into(),
            vendor_id: 0x046D,
            presented_product_id: if connected { 0xC298 } else { 0 },
            version_number: 0x0002,
            device_path: if connected {
                r"\\?\HID#VID_046D&PID_C298#6&1f0d27b4&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}".into()
            } else {
                String::new()
            },
            lifecycle_state: if connected {
                DeviceLifecycleState::Attached
            } else {
                DeviceLifecycleState::Absent
            },
            lifecycle_reason: if connected {
                LifecycleReason::OutputReady
            } else {
                LifecycleReason::Saved
            },
            is_selected: false,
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

    pub fn default_tuning(model: WheelModel) -> WheelTuningSettings {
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

    pub fn profiles(wheel: ConfigurationId, range: i32) -> Vec<GameProfileInfo> {
        let p = |n: u128,
                 name: &str,
                 exe: &str,
                 product: &str,
                 publisher: &str,
                 r: i32,
                 master: i32| {
            GameProfileInfo {
                id: Uuid::from_u128(
                    0x9a00_0000_0000_0000_0000_0000_0000_0000
                        + (wheel.0.as_u128() & 0xff) * 0x100
                        + n,
                ),
                wheel_configuration_id: wheel,
                name: name.into(),
                executable_path: exe.into(),
                product_name: product.into(),
                publisher: publisher.into(),
                settings: WheelTuningSettings {
                    range_degrees: if range == 200 { 200 } else { r },
                    master_percent: master,
                    ..WheelTuningSettings::DEFAULT
                },
                created_at: time(1, 0),
                updated_at: time(2, 0),
                last_used_at: None,
            }
        };
        vec![
            p(
                1,
                "Assetto Corsa",
                AC_EXE,
                "Assetto Corsa",
                "Kunos Simulazioni",
                900,
                80,
            ),
            p(
                2,
                "rFactor 2",
                r"D:\Games\rFactor 2\Bin64\rFactor2.exe",
                "rFactor 2",
                "Studio 397",
                540,
                75,
            ),
            p(
                3,
                "DiRT Rally 2.0",
                r"C:\Program Files (x86)\Steam\steamapps\common\DiRT Rally 2.0\dirtrally2.exe",
                "DiRT Rally 2.0",
                "Codemasters",
                540,
                90,
            ),
            p(
                4,
                "Euro Truck Simulator 2 — long-haul settings with a deliberately long name",
                r"C:\Program Files (x86)\Steam\steamapps\common\Euro Truck Simulator 2\bin\win_x64\eurotrucks2.exe",
                "Euro Truck Simulator 2",
                "SCS Software",
                900,
                60,
            ),
            p(
                5,
                "BeamNG.drive",
                r"C:\Program Files (x86)\Steam\steamapps\common\BeamNG.drive\BeamNG.drive.exe",
                "BeamNG.drive",
                "BeamNG GmbH",
                900,
                70,
            ),
            p(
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

    pub fn recent() -> Vec<RecentApplicationInfo> {
        let app = |exe: &str, product: &str, publisher: &str, minute: u8| RecentApplicationInfo {
            executable_path: exe.into(),
            product_name: product.into(),
            publisher: publisher.into(),
            last_seen_at: time(minute, 0),
        };
        vec![
            app(
                r"C:\Program Files (x86)\Steam\steamapps\common\Assetto Corsa Competizione\AC2\Binaries\Win64\AC2-Win64-Shipping.exe",
                "Assetto Corsa Competizione",
                "Kunos Simulazioni",
                40,
            ),
            app(AC_EXE, "Assetto Corsa", "Kunos Simulazioni", 31),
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
            app(r"D:\Tools\wheeltest\game.exe", "", "", 2),
        ]
    }

    pub fn events() -> Vec<DiagnosticEntry> {
        let e = |minute: u8, second: u8, severity: Severity, area: &str, message: &str| {
            DiagnosticEntry {
                timestamp: time(minute, second),
                severity,
                area: area.into(),
                message: message.into(),
            }
        };
        vec![
            e(
                41,
                12,
                Severity::Info,
                "Session",
                "Assetto Corsa connected and took force feedback; profile ‘Assetto Corsa’ applied.",
            ),
            e(
                40,
                58,
                Severity::Warning,
                "Runtime",
                "2 missed mixer deadlines in the last minute (maximum lateness 3.1 ms).",
            ),
            e(
                38,
                3,
                Severity::Info,
                "Device",
                "Driving Force GT is ready (PID C29A, revision 1326).",
            ),
            e(
                37,
                59,
                Severity::Info,
                "Device",
                "Switched Driving Force GT from compatibility mode to native mode.",
            ),
            e(
                37,
                57,
                Severity::Error,
                "HID",
                "Output report write failed with ERROR_DEVICE_NOT_CONNECTED; the wheel re-enumerated and output resumed.",
            ),
            e(
                30,
                0,
                Severity::Info,
                "Profiles",
                "Loaded 6 profiles for 3 saved wheels from the profile store.",
            ),
            e(
                29,
                59,
                Severity::Info,
                "Broker",
                "Broker 0.3.0 started (protocol 2.0).",
            ),
        ]
    }

    pub fn telemetry() -> BrokerTelemetryStatus {
        BrokerTelemetryStatus {
            ticks: 1_284_512,
            missed_deadlines: 2,
            overruns: 0,
            commands: 48_201,
            desired_publications: 1_284_400,
            barrier_publications: 12,
            coalesced_reports: 3_100,
            hid_submissions: 96_744,
            hid_completions: 96_744,
            write_failures: 1,
            maximum_queue_depth: 3,
        }
    }

    /// An export document for demos and tests: two new games, one that
    /// already has a profile, and one without an executable path.
    pub fn import_document(model: WheelModel) -> ProfileExportDocument {
        let p = |name: &str, path: &str, exe_name: &str| ExportedProfile {
            name: name.into(),
            executable_path: path.into(),
            executable_name: exe_name.into(),
            product_name: name.into(),
            publisher: String::new(),
            settings: default_tuning(model),
        };
        ProfileExportDocument {
            schema_version: ProfileExportDocument::SCHEMA_VERSION,
            model,
            profiles: vec![
                p(
                    "Automobilista 2",
                    r"C:\Program Files (x86)\Steam\steamapps\common\Automobilista 2\AMS2AVX.exe",
                    "AMS2AVX.exe",
                ),
                p(
                    "Richard Burns Rally",
                    r"C:\Games\RBR\RichardBurnsRally_SSE.exe",
                    "RichardBurnsRally_SSE.exe",
                ),
                p("Assetto Corsa", AC_EXE, "acs.exe"),
                p("Gran Turismo 4 (PCSX2)", "", "pcsx2-qt.exe"),
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(name: &str, exe: &str) -> UpsertProfileRequest {
        UpsertProfileRequest {
            wheel_configuration_id: demo::DFGT_CONFIG,
            id: None,
            name: name.into(),
            executable_path: exe.into(),
            product_name: String::new(),
            publisher: String::new(),
            settings: WheelTuningSettings::DEFAULT,
        }
    }

    fn kind(e: ClientError) -> ErrorKind {
        match e {
            ClientError::Broker { kind, .. } => kind,
            other => panic!("not a broker error: {other:?}"),
        }
    }

    #[test]
    fn overview_revision_only_changes_with_content() {
        let fake = FakeBroker::demo();
        let mut c = fake.connect();
        let first = c.overview(None).unwrap().unwrap();
        assert_eq!(c.overview(Some(first.revision)).unwrap(), None);
        fake.add_provider_session("Game", r"C:\g.exe");
        let second = c.overview(Some(first.revision)).unwrap().unwrap();
        assert!(second.revision > first.revision);
        assert_eq!(second.provider_session_count, 1);
        assert!(
            second.wheels[0].is_selected,
            "automatic selection picks the only connected wheel, the DFGT"
        );
    }

    #[test]
    fn profile_rules() {
        let fake = FakeBroker::demo();
        let mut c = fake.connect();
        assert_eq!(
            kind(c.upsert_profile(&request(" ", r"C:\a.exe")).unwrap_err()),
            ErrorKind::NameRequired
        );
        assert_eq!(
            kind(
                c.upsert_profile(&request(&"x".repeat(129), r"C:\a.exe"))
                    .unwrap_err()
            ),
            ErrorKind::TextTooLong
        );
        assert_eq!(
            kind(c.upsert_profile(&request("A", r"C:\a.bat")).unwrap_err()),
            ErrorKind::PathNotExecutable
        );
        let dup = c
            .upsert_profile(&request("A", &demo::AC_EXE.to_uppercase()))
            .unwrap_err();
        assert!(matches!(
            dup,
            ClientError::Broker {
                code: ResultCode::Conflict,
                kind: ErrorKind::DuplicateExecutable,
                ..
            }
        ));
        let mut dfp = request("A", r"C:\a.exe");
        dfp.wheel_configuration_id = demo::DFP_CONFIG;
        dfp.settings.range_degrees = 540;
        assert_eq!(
            kind(c.upsert_profile(&dfp).unwrap_err()),
            ErrorKind::RangeUnsupported
        );
        let report = c.validate_profile(&request("", "x")).unwrap();
        assert_eq!(
            report.issues.len(),
            2,
            "all issues are reported: {report:?}"
        );
        assert!(
            c.validate_profile(&request("Ok", r"C:\new.exe"))
                .unwrap()
                .issues
                .is_empty()
        );
        let saved = c.upsert_profile(&request("New", r"C:\new.exe")).unwrap();
        assert_eq!(fake.stored_profiles(demo::DFGT_CONFIG).len(), 7);
        c.delete_profile(&DeleteProfileRequest {
            wheel_configuration_id: demo::DFGT_CONFIG,
            profile_id: saved.id,
        })
        .unwrap();
        assert_eq!(fake.stored_profiles(demo::DFGT_CONFIG).len(), 6);
    }

    #[test]
    fn import_is_all_or_nothing() {
        let fake = FakeBroker::demo();
        let mut c = fake.connect();
        let doc = demo::import_document(WheelModel::DrivingForceGT);
        let mut r = ImportRequest {
            wheel_configuration_id: demo::DFGT_CONFIG,
            document: doc.clone(),
            conflict: ImportConflictPolicy::Skip,
            dry_run: false,
        };
        let s = c.import_profiles(&r).unwrap();
        assert!(!s.committed);
        assert_eq!((s.added, s.skipped, s.rejected), (2, 1, 1));
        assert_eq!(
            s.entries[3].issue.as_ref().unwrap().kind,
            ErrorKind::PathRequired
        );
        assert_eq!(
            fake.stored_profiles(demo::DFGT_CONFIG).len(),
            6,
            "nothing written"
        );
        r.document.profiles.pop();
        r.conflict = ImportConflictPolicy::Replace;
        let s = c.import_profiles(&r).unwrap();
        assert!(s.committed);
        assert_eq!((s.added, s.replaced), (2, 1));
        assert_eq!(fake.stored_profiles(demo::DFGT_CONFIG).len(), 8);
        r.document.model = WheelModel::G27;
        assert_eq!(
            kind(c.import_profiles(&r).unwrap_err()),
            ErrorKind::ImportModelMismatch
        );
    }

    fn fields(report: &ValidationReport) -> Vec<(&str, ErrorKind)> {
        report
            .issues
            .iter()
            .map(|i| (i.field.as_str(), i.kind))
            .collect()
    }

    #[test]
    fn profile_checks_follow_the_store() {
        let fake = FakeBroker::demo();
        let mut c = fake.connect();
        // Names count characters, not UTF-16 units.
        let wide = "🚗".repeat(128);
        assert!(
            c.validate_profile(&request(&wide, r"C:\wide.exe"))
                .unwrap()
                .issues
                .is_empty()
        );
        // An unknown wheel is an issue, reported with the field issues.
        let mut unknown = request("", r"C:\x.exe");
        unknown.wheel_configuration_id = ConfigurationId(Uuid::from_u128(99));
        let report = c.validate_profile(&unknown).unwrap();
        assert_eq!(
            fields(&report),
            [
                ("wheelConfigurationId", ErrorKind::WheelNotFound),
                ("name", ErrorKind::NameRequired),
            ]
        );
        // Paths must be fully qualified; they are stored normalised, and a
        // duplicate is any path with the same lowercase form, reported after
        // the profile ID.
        let report = c.validate_profile(&request("A", "game.exe")).unwrap();
        assert_eq!(
            report.issues[0].message,
            "The executable path must be fully qualified."
        );
        let saved = c
            .upsert_profile(&request("  Kůň  ", r" C:/Hry/x/../Kůň.exe "))
            .unwrap();
        assert_eq!(
            (saved.name.as_str(), saved.executable_path.as_str()),
            ("Kůň", r"C:\Hry\Kůň.exe")
        );
        let mut dup = request("B", r"C:\HRY\KŮŇ.EXE");
        dup.id = Some(Uuid::from_u128(77));
        assert_eq!(
            fields(&c.validate_profile(&dup).unwrap()),
            [
                ("id", ErrorKind::ProfileNotFound),
                ("executablePath", ErrorKind::DuplicateExecutable),
            ]
        );
        // Each bad percentage under its own path, after the range.
        let mut settings = request("C", r"C:\c.exe");
        settings.settings.range_degrees = 12;
        settings.settings.spring_percent = 101;
        settings.settings.soft_stop_percent = -1;
        assert_eq!(
            fields(&c.validate_profile(&settings).unwrap()),
            [
                ("settings.rangeDegrees", ErrorKind::RangeUnsupported),
                ("settings.springPercent", ErrorKind::PercentOutOfRange),
                ("settings.softStopPercent", ErrorKind::PercentOutOfRange),
            ]
        );
        // A nil ID is a new profile.
        let mut nil = request("D", r"C:\d.exe");
        nil.id = Some(Uuid::nil());
        assert_ne!(c.upsert_profile(&nil).unwrap().id, Uuid::nil());
    }

    #[test]
    fn the_profile_limit_is_a_conflict_without_a_field() {
        let template = demo::profiles(demo::DFGT_CONFIG, 900)[0].clone();
        let fake = FakeBroker::with_wheels(vec![FakeWheel {
            info: demo::dfgt(true),
            default: demo::default_tuning(WheelModel::DrivingForceGT),
            profiles: (0..MAX_PROFILES_PER_WHEEL as u128)
                .map(|i| GameProfileInfo {
                    id: Uuid::from_u128(i + 1),
                    executable_path: format!(r"C:\Games\g{i}.exe"),
                    ..template.clone()
                })
                .collect(),
        }]);
        let mut c = fake.connect();
        let error = c
            .upsert_profile(&request("New", r"C:\new.exe"))
            .unwrap_err();
        assert_eq!(
            error,
            ClientError::Broker {
                code: ResultCode::Conflict,
                kind: ErrorKind::ProfileLimit,
                field: None,
                message: "The wheel profile limit has been reached.".into(),
            }
        );
    }

    #[test]
    fn import_checks_the_wheel_first_and_reports_normalised_entries() {
        let fake = FakeBroker::demo();
        let mut c = fake.connect();
        let mut document = demo::import_document(WheelModel::DrivingForceGT);
        document.schema_version += 1;
        let mut r = ImportRequest {
            wheel_configuration_id: ConfigurationId(Uuid::from_u128(99)),
            document,
            conflict: ImportConflictPolicy::Skip,
            dry_run: true,
        };
        assert_eq!(
            kind(c.import_profiles(&r).unwrap_err()),
            ErrorKind::WheelNotFound
        );
        r.wheel_configuration_id = demo::DFGT_CONFIG;
        assert_eq!(
            kind(c.import_profiles(&r).unwrap_err()),
            ErrorKind::ImportSchemaUnsupported
        );
        r.document.schema_version -= 1;
        r.document.profiles.truncate(1);
        r.document.profiles[0].name = "  Padded  ".into();
        r.document.profiles[0].executable_path = r" C:/Games/New/./padded.exe ".into();
        let summary = c.import_profiles(&r).unwrap();
        let entry = &summary.entries[0];
        assert_eq!(
            (entry.name.as_str(), entry.executable_path.as_str()),
            ("Padded", r"C:\Games\New\padded.exe")
        );
    }

    #[test]
    fn automatic_selection_needs_a_single_connected_wheel() {
        let wheel = |info| FakeWheel {
            info,
            default: WheelTuningSettings::DEFAULT,
            profiles: Vec::new(),
        };
        let fake = FakeBroker::with_wheels(vec![wheel(demo::dfgt(true)), wheel(demo::dfp(true))]);
        let overview = fake.connect().overview(None).unwrap().unwrap();
        assert_eq!(overview.active_configuration_id, None);
        assert_eq!(
            overview.lifecycle_reason,
            LifecycleReason::SelectionRequired
        );
        fake.disconnect_wheel(demo::DFP_CONFIG);
        let overview = fake.connect().overview(None).unwrap().unwrap();
        assert_eq!(overview.active_configuration_id, Some(demo::DFGT_CONFIG));
    }

    #[test]
    fn force_test_rules_and_lease() {
        let fake = FakeBroker::demo();
        let mut c = fake.connect();
        let ok = ForceTestRequest {
            wheel_configuration_id: demo::DFGT_CONFIG,
            direction: ForceTestDirection::Left,
            model: WheelModel::DrivingForceGT,
            vendor_id: 0x046D,
            product_id: 0xC29A,
            revision: 0x1326,
        };
        c.set_force_test(&ok).unwrap();
        assert_eq!(fake.force_active(), Some(ForceTestDirection::Left));
        fake.advance_ms(400);
        assert_eq!(fake.force_active(), None, "lease expired");
        let bad = ForceTestRequest {
            revision: 0x1327,
            ..ok
        };
        assert_eq!(
            kind(c.set_force_test(&bad).unwrap_err()),
            ErrorKind::ForceTestIdentityMismatch
        );
        fake.add_provider_session("Game", r"C:\g.exe");
        assert_eq!(
            kind(c.set_force_test(&ok).unwrap_err()),
            ErrorKind::ProviderActive
        );
        fake.clear_provider_sessions();
        c.emergency_stop().unwrap();
        assert_eq!(
            kind(c.set_force_test(&ok).unwrap_err()),
            ErrorKind::EmergencyStopLatched
        );
        c.reset_emergency_stop().unwrap();
        c.set_force_test(&ok).unwrap();
        drop(c);
        assert_eq!(
            fake.force_active(),
            None,
            "closing the connection ends the test"
        );
        fake.disconnect_wheel(demo::DFGT_CONFIG);
        let mut c = fake.connect();
        assert_eq!(
            kind(c.set_force_test(&ok).unwrap_err()),
            ErrorKind::WheelNotReady
        );
    }

    #[test]
    fn input_monitor_ownership_and_sequence() {
        let fake = FakeBroker::demo();
        let mut a = fake.connect();
        let mut b = fake.connect();
        a.start_input_monitor().unwrap();
        assert_eq!(
            kind(b.start_input_monitor().unwrap_err()),
            ErrorKind::InputMonitorBusy
        );
        fake.set_synthetic_motion(false);
        fake.advance_input();
        let snap = a.input_snapshot(0).unwrap().unwrap();
        assert_eq!(
            a.input_snapshot(snap.sequence).unwrap(),
            None,
            "unchanged snapshot costs nothing"
        );
        a.stop_input_monitor().unwrap();
        b.start_input_monitor().unwrap();
    }

    #[test]
    fn faults_running_and_removal() {
        let fake = FakeBroker::demo();
        let mut c = fake.connect();
        fake.fail_next(Call::Overview, ClientError::Timeout, 1);
        assert_eq!(c.overview(None), Err(ClientError::Timeout));
        assert!(c.overview(None).is_ok());
        fake.set_running(false);
        assert_eq!(c.overview(None), Err(ClientError::NotRunning));
        fake.set_running(true);
        assert_eq!(
            kind(c.remove_wheel_configuration(demo::DFGT_CONFIG).unwrap_err()),
            ErrorKind::WheelConnected
        );
        c.remove_wheel_configuration(demo::G27_CONFIG).unwrap();
        assert_eq!(c.overview(None).unwrap().unwrap().wheels.len(), 2);
        let events = c
            .diagnostic_events(&DiagnosticPageRequest {
                offset: 0,
                count: 10,
                min_severity: Some(Severity::Warning),
            })
            .unwrap();
        assert_eq!(events.total_count, 2);
    }
}
