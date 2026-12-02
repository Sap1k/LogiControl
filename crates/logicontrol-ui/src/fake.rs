// SPDX-License-Identifier: GPL-3.0-or-later

//! An in-memory broker implementing [`ControlApi`], shared by the tests and
//! by `--mock` / demo mode.
//!
//! [`FakeBroker`] holds the shared state; [`FakeBroker::connect`] returns a
//! [`FakeClient`] (one per "connection", so input-monitor and force-test
//! ownership behave as on the real pipe). The rules follow `docs/ipc-v2.md`
//! and the legacy profile store: profile validation with specific
//! `ErrorKind`s, `ValidateProfile`, all-or-nothing imports with a dry run,
//! overview revisions, the input monitor, the Emergency Stop latch and the
//! force-test refusals and lease. Scripting hooks inject errors, latency,
//! provider sessions and wheel removal. Nothing here touches hardware.

use std::collections::{HashMap, HashSet, VecDeque};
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
    automatic: bool,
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
                automatic: true,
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
            w.info.device_id = DeviceId(0);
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
    pub fn select_manual(&self, device: DeviceId) {
        let mut s = self.lock();
        s.automatic = device.is_automatic();
        s.manual = (!device.is_automatic()).then_some(device);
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
        if self.automatic {
            self.wheels.iter().position(|w| {
                w.info.device_id.0 != 0
                    && w.info.is_ready
                    && w.info.identity_status == WheelIdentityStatus::Confirmed
            })
        } else {
            let manual = self.manual?;
            self.wheels
                .iter()
                .position(|w| w.info.device_id == manual && manual.0 != 0)
        }
    }

    fn wheel_mut(&mut self, id: ConfigurationId) -> ClientResult<&mut FakeWheel> {
        self.wheels
            .iter_mut()
            .find(|w| w.info.configuration_id == id)
            .ok_or_else(|| {
                broker_error(
                    ResultCode::NotFound,
                    ErrorKind::WheelNotFound,
                    "wheelConfigurationId",
                    "unknown wheel configuration",
                )
            })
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
                .find(|p| p.executable_path.eq_ignore_ascii_case(&s.executable)),
            _ => None,
        };
        let mut overview = Overview {
            revision: 0,
            device_ready: sel.is_some_and(|w| w.info.is_ready),
            emergency_stop_latched: self.estop,
            has_active_effects: !self.sessions.is_empty(),
            provider_session_count: self.sessions.len() as u32,
            downloaded_effect_count: self.sessions.len() as u32 * 2,
            is_automatic_selection: self.automatic,
            selected_device_id: sel.map_or(DeviceId(0), |w| w.info.device_id),
            active_configuration_id: sel.map(|w| w.info.configuration_id),
            lifecycle_state: sel.map_or(DeviceLifecycleState::Absent, |w| w.info.lifecycle_state),
            lifecycle_reason: sel.map_or_else(
                || {
                    if self.wheels.iter().any(|w| w.info.device_id.0 != 0) {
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

    /// Exactly the checks UpsertProfile runs.
    fn validate(&self, r: &UpsertProfileRequest) -> ClientResult<Vec<ValidationIssue>> {
        let wheel = self
            .wheels
            .iter()
            .find(|w| w.info.configuration_id == r.wheel_configuration_id)
            .ok_or_else(|| {
                broker_error(
                    ResultCode::NotFound,
                    ErrorKind::WheelNotFound,
                    "wheelConfigurationId",
                    "unknown wheel configuration",
                )
            })?;
        let mut issues = Vec::new();
        let name = r.name.trim();
        if name.is_empty() {
            issues.push(issue(
                "name",
                ErrorKind::NameRequired,
                "A profile name is required.",
            ));
        } else if name.encode_utf16().count() > 128 {
            issues.push(issue(
                "name",
                ErrorKind::TextTooLong,
                "Text cannot exceed 128 characters.",
            ));
        }
        let exe = r.executable_path.trim();
        if exe.is_empty() {
            issues.push(issue(
                "executablePath",
                ErrorKind::PathRequired,
                "An executable is required.",
            ));
        } else if !exe.to_ascii_lowercase().ends_with(".exe") {
            issues.push(issue(
                "executablePath",
                ErrorKind::PathNotExecutable,
                "A profile executable must have an .exe extension.",
            ));
        } else if exe.encode_utf16().count() > 1024 {
            issues.push(issue(
                "executablePath",
                ErrorKind::PathTooLong,
                "Text cannot exceed 1024 characters.",
            ));
        } else if wheel
            .profiles
            .iter()
            .any(|p| Some(p.id) != r.id && p.executable_path.eq_ignore_ascii_case(exe))
        {
            issues.push(issue(
                "executablePath",
                ErrorKind::DuplicateExecutable,
                "A profile already exists for this executable.",
            ));
        }
        for (field, text) in [
            ("productName", &r.product_name),
            ("publisher", &r.publisher),
        ] {
            if text.trim().encode_utf16().count() > 256 {
                issues.push(issue(
                    field,
                    ErrorKind::TextTooLong,
                    "Text cannot exceed 256 characters.",
                ));
            }
        }
        if let Err(e) = validate_tuning(&r.settings, catalog::definition(wheel.info.model)) {
            let field = if e.error_kind() == ErrorKind::RangeUnsupported {
                "settings.rangeDegrees"
            } else {
                "settings"
            };
            issues.push(issue(field, e.error_kind(), &e.to_string()));
        }
        match r.id {
            Some(id) if !wheel.profiles.iter().any(|p| p.id == id) => issues.push(issue(
                "id",
                ErrorKind::ProfileNotFound,
                "The profile does not exist.",
            )),
            None if wheel.profiles.len() >= 256 => issues.push(issue(
                "id",
                ErrorKind::ProfileLimit,
                "The wheel profile limit has been reached.",
            )),
            _ => {}
        }
        Ok(issues)
    }

    fn upsert(&mut self, r: &UpsertProfileRequest) -> ClientResult<GameProfileInfo> {
        let issues = self.validate(r)?;
        if let Some(first) = issues.first() {
            let code = match first.kind {
                ErrorKind::DuplicateExecutable => ResultCode::Conflict,
                ErrorKind::ProfileNotFound => ResultCode::NotFound,
                _ => ResultCode::InvalidArgument,
            };
            return Err(broker_error(code, first.kind, &first.field, &first.message));
        }
        let now = self.now();
        let new_id = self.uuid();
        let wheel = self.wheel_mut(r.wheel_configuration_id)?;
        let profile = match r
            .id
            .and_then(|id| wheel.profiles.iter_mut().find(|p| p.id == id))
        {
            Some(p) => p,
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
        profile.name = r.name.trim().to_owned();
        profile.executable_path = r.executable_path.trim().to_owned();
        profile.product_name = r.product_name.trim().to_owned();
        profile.publisher = r.publisher.trim().to_owned();
        profile.settings = r.settings;
        profile.updated_at = now;
        Ok(profile.clone())
    }

    fn import(&mut self, r: &ImportRequest) -> ClientResult<ImportSummary> {
        let doc = &r.document;
        if doc.schema_version != ProfileExportDocument::SCHEMA_VERSION {
            return Err(broker_error(
                ResultCode::InvalidArgument,
                ErrorKind::ImportSchemaUnsupported,
                "document.schemaVersion",
                "unsupported export schema",
            ));
        }
        if doc.profiles.len() > 256 {
            return Err(broker_error(
                ResultCode::InvalidArgument,
                ErrorKind::ImportTooLarge,
                "document.profiles",
                "too many profiles",
            ));
        }
        let wheel = self
            .wheels
            .iter()
            .find(|w| w.info.configuration_id == r.wheel_configuration_id)
            .cloned()
            .ok_or_else(|| {
                broker_error(
                    ResultCode::NotFound,
                    ErrorKind::WheelNotFound,
                    "wheelConfigurationId",
                    "unknown wheel",
                )
            })?;
        if doc.model != wheel.info.model {
            return Err(broker_error(
                ResultCode::InvalidArgument,
                ErrorKind::ImportModelMismatch,
                "document.model",
                "the document was exported for another wheel model",
            ));
        }
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        let mut count = wheel.profiles.len();
        for (index, p) in doc.profiles.iter().enumerate() {
            let path = p.executable_path.trim().to_owned();
            let existing = wheel
                .profiles
                .iter()
                .find(|e| e.executable_path.eq_ignore_ascii_case(&path));
            let request = UpsertProfileRequest {
                wheel_configuration_id: r.wheel_configuration_id,
                id: if r.conflict == ImportConflictPolicy::Replace {
                    existing.map(|e| e.id)
                } else {
                    None
                },
                name: p.name.clone(),
                executable_path: path.clone(),
                product_name: p.product_name.clone(),
                publisher: p.publisher.clone(),
                settings: p.settings,
            };
            let mut problem = if path.is_empty() {
                Some(issue(
                    "executablePath",
                    ErrorKind::PathRequired,
                    "the entry has no executable path",
                ))
            } else if !seen.insert(path.to_ascii_lowercase()) {
                Some(issue(
                    "executablePath",
                    ErrorKind::DuplicateExecutable,
                    "listed twice in the document",
                ))
            } else {
                self.validate(&request)?
                    .into_iter()
                    .find(|i| existing.is_none() || i.kind != ErrorKind::DuplicateExecutable)
            };
            let action = match (&problem, existing, r.conflict) {
                (Some(_), _, _) => ImportAction::Reject,
                (None, Some(_), ImportConflictPolicy::Skip) => ImportAction::Skip,
                (None, Some(_), ImportConflictPolicy::Replace) => ImportAction::Replace,
                (None, None, _) if count >= 256 => {
                    problem = Some(issue("id", ErrorKind::ProfileLimit, "profile limit"));
                    ImportAction::Reject
                }
                (None, None, _) => {
                    count += 1;
                    ImportAction::Add
                }
            };
            entries.push(ImportEntry {
                index: index as u32,
                name: p.name.clone(),
                executable_path: path,
                action,
                issue: problem,
            });
        }
        let n = |a: ImportAction| entries.iter().filter(|e| e.action == a).count() as u32;
        let rejected = n(ImportAction::Reject);
        let committed = !r.dry_run && rejected == 0;
        if committed {
            for (entry, p) in entries.iter().zip(&doc.profiles) {
                if matches!(entry.action, ImportAction::Add | ImportAction::Replace) {
                    let id = (entry.action == ImportAction::Replace)
                        .then(|| {
                            wheel
                                .profiles
                                .iter()
                                .find(|e| {
                                    e.executable_path
                                        .eq_ignore_ascii_case(&entry.executable_path)
                                })
                                .map(|e| e.id)
                        })
                        .flatten();
                    self.upsert(&UpsertProfileRequest {
                        wheel_configuration_id: r.wheel_configuration_id,
                        id,
                        name: p.name.clone(),
                        executable_path: entry.executable_path.clone(),
                        product_name: p.product_name.clone(),
                        publisher: p.publisher.clone(),
                        settings: p.settings,
                    })?;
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

    fn select_wheel(&mut self, device: DeviceId) -> ClientResult<Overview> {
        self.call(Call::SelectWheel, |s, _| {
            if device.is_automatic() {
                s.automatic = true;
                s.manual = None;
            } else {
                let wheel = s
                    .wheels
                    .iter()
                    .find(|w| w.info.device_id == device)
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
                s.automatic = false;
                s.manual = Some(device);
            }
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
                issues: s.validate(request)?,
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
                return Err(broker_error(
                    ResultCode::NotFound,
                    ErrorKind::ProfileNotFound,
                    "profileId",
                    "no such profile",
                ));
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
            if w.info.device_id.0 != 0 {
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
    fn select_wheel(&mut self, _: DeviceId) -> ClientResult<Overview> {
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

/// Realistic demo records (previously E1's mock data).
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
            device_id: DeviceId(if connected { 3 } else { 0 }),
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
            device_id: DeviceId(0),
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
            device_id: DeviceId(if connected { 5 } else { 0 }),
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
            "automatic selection picks the ready DFGT"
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
