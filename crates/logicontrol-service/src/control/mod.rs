// SPDX-License-Identifier: GPL-3.0-or-later

//! One control-pipe connection (the UI or the CLI).
//!
//! Every connection gets its own control session ID (in a range separate from
//! provider sessions) that owns its force test and, if started, the input
//! monitor. When the connection ends for any reason a guard releases both
//! (`Coordinator::release_control_session` ends that connection's force test
//! with a StopAll).
//!
//! A JSON payload that does not decode is answered `InvalidArgument` /
//! `MalformedRequest` and counted as a protocol error. Requests defined as
//! empty must be empty. Provider opcodes never reach this module: the
//! transport answers them with `WrongRole`.

use crate::failure::Failure;
use crate::input::MonitorStart;
use crate::overview;
use crate::service::Service;
use logicontrol_common::{ConfigurationId, DiagnosticSink, SessionId, Severity};
use logicontrol_devices::SelectError;
use logicontrol_hid::{DriverInfo, HidDeviceInfo};
use logicontrol_ipc::{HelloAccept, ServerConnection, ServerSession};
use logicontrol_protocol::control::{
    BrokerInfo, BrokerTelemetryStatus, DeleteProfileRequest, DiagnosticPageRequest,
    DiagnosticSnapshot, ForceTestLease, ForceTestRequest, ImportRequest, InputSnapshotRequest,
    OverviewRequest, ResetEmergencyStopRequest, SelectWheelRequest, SetWheelDefaultRequest,
    ShutdownRequest, UpsertProfileRequest, ValidationIssue, WheelConfigurationRequest,
};
use logicontrol_protocol::ipc::hello;
use logicontrol_protocol::ipc::limits::FORCE_TEST_LEASE_MS;
use logicontrol_protocol::ipc::{ErrorKind, PROTOCOL_MAJOR, PROTOCOL_MINOR, ResultCode, opcode};
use logicontrol_protocol::validate::{
    MAXIMUM_RANGE_DEGREES, MINIMUM_RANGE_DEGREES, validate_runtime_settings,
};
use logicontrol_protocol::{ForceTestDirection, NOMINAL_MAX, RuntimeSettings};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Releases the connection's force test and input monitor when dropped.
struct ControlGuard {
    service: Arc<Service>,
    session: SessionId,
}

impl Drop for ControlGuard {
    fn drop(&mut self) {
        self.service.monitor.release(self.session.get());
        if !self.service.is_faulted() {
            let session = self.session;
            self.service
                .cleanup("releasing a control session", move |c, _| {
                    c.release_control_session(session)
                });
        }
    }
}

enum Reply {
    Payload(Vec<u8>),
    Error(Failure),
    /// A payload that does not decode (counted protocol error).
    Malformed(Failure),
    /// Reply, then ask the host to shut down.
    Shutdown(String),
}

fn json<T: Serialize>(value: &T) -> Reply {
    match serde_json::to_vec(value) {
        Ok(bytes) => Reply::Payload(bytes),
        Err(error) => Reply::Error(Failure::internal(format!(
            "cannot encode the reply: {error}"
        ))),
    }
}

fn result<T: Serialize>(value: Result<T, Failure>) -> Reply {
    match value {
        Ok(value) => json(&value),
        Err(failure) => Reply::Error(failure),
    }
}

fn empty(value: Result<(), Failure>) -> Reply {
    match value {
        Ok(()) => Reply::Payload(Vec::new()),
        Err(failure) => Reply::Error(failure),
    }
}

fn decode<T: DeserializeOwned>(payload: &[u8]) -> Result<T, Failure> {
    serde_json::from_slice(payload)
        .map_err(|error| Failure::malformed(format!("invalid JSON request: {error}")))
}

/// An optional request: empty means the default.
fn decode_optional<T: DeserializeOwned + Default>(payload: &[u8]) -> Result<T, Failure> {
    if payload.is_empty() {
        Ok(T::default())
    } else {
        decode(payload)
    }
}

fn expect_empty(payload: &[u8]) -> Result<(), Failure> {
    if payload.is_empty() {
        Ok(())
    } else {
        Err(Failure::malformed("this request takes no payload"))
    }
}

macro_rules! parse {
    ($expr:expr) => {
        match $expr {
            Ok(value) => value,
            Err(failure) => return Reply::Malformed(failure),
        }
    };
}

fn identity_conflict() -> Failure {
    Failure::new(
        ResultCode::Conflict,
        ErrorKind::IdentityConflict,
        "wheelConfigurationId",
        "this wheel's identity matches more than one saved wheel; resolve the conflict first",
    )
}

fn has_identity_conflict(service: &Service, wheel: ConfigurationId) -> bool {
    service
        .store
        .wheel_configuration(wheel)
        .is_some_and(|info| info.has_identity_conflict)
        || service
            .devices
            .snapshot()
            .candidates
            .iter()
            .any(|c| c.configuration_id == wheel && c.has_identity_conflict)
}

fn ensure_editable(service: &Service, wheel: ConfigurationId) -> Result<(), Failure> {
    if has_identity_conflict(service, wheel) {
        Err(identity_conflict())
    } else {
        Ok(())
    }
}

/// After a profile or default change on `wheel`: when it is the selected
/// wheel, applies whatever is now in effect (the owner's profile, or the
/// wheel default when there is no owner or no matching profile) through the
/// device layer, which checks range support and remembers it for the wheel.
fn reapply(service: &Service, wheel: ConfigurationId) {
    let snapshot = service.devices.snapshot();
    if snapshot.selected().map(|c| c.configuration_id) != Some(wheel) {
        return;
    }
    let Ok((current, owner)) = service.call(|c, _| {
        (
            c.runtime_settings(),
            c.owner_executable_path().map(str::to_owned),
        )
    }) else {
        return;
    };
    // A game's profile must never become what the wheel is re-attached with,
    // so the device layer is told which kind of change this is.
    let profile = owner
        .as_deref()
        .and_then(|path| service.store.resolve_for_executable(wheel, path))
        .map(|(_, settings)| settings);
    let from_profile = profile.is_some();
    let desired = profile.or_else(|| service.store.default_runtime_settings(wheel));
    let Some(desired) = desired.filter(|desired| *desired != current) else {
        return;
    };
    let applied = match service.devices.get() {
        Some(devices) if from_profile => devices
            .apply_profile_settings(desired)
            .map_err(Failure::coordinator),
        Some(devices) => devices.set_settings(desired).map_err(Failure::coordinator),
        None => service
            .call(move |c, _| c.set_runtime_settings(desired))
            .and_then(|r| r.map_err(Failure::coordinator)),
    };
    match applied {
        Ok(()) => service.log(
            Severity::Info,
            "profiles",
            format!(
                "the edited settings are in effect now (range {} degrees)",
                desired.range_degrees
            ),
        ),
        Err(error) => service.log(
            Severity::Warning,
            "profiles",
            format!("the edited settings could not be applied now: {error}"),
        ),
    }
}

fn select_wheel(
    service: &Service,
    request: SelectWheelRequest,
) -> Result<logicontrol_protocol::control::Overview, Failure> {
    let Some(devices) = service.devices.get() else {
        return Err(Failure::internal("the device manager is not running"));
    };
    match devices.select(request.device_id) {
        // A transition still running is not an error: the selection holds.
        Ok(()) | Err(SelectError::Timeout) => {
            service.log(
                Severity::Info,
                "wheels",
                match request.device_id {
                    None => "automatic wheel selection".to_owned(),
                    Some(device) => format!("wheel {device} selected"),
                },
            );
            Ok(overview::current(service))
        }
        Err(SelectError::UnknownDevice) => Err(Failure::new(
            ResultCode::NotFound,
            ErrorKind::WheelNotFound,
            "deviceId",
            "no connected wheel has that ID",
        )),
        Err(SelectError::ShutDown) => Err(Failure::internal("the broker is shutting down")),
    }
}

fn remove_wheel(service: &Service, wheel: ConfigurationId) -> Result<(), Failure> {
    if service.store.wheel_configuration(wheel).is_none() {
        return Err(Failure::new(
            ResultCode::NotFound,
            ErrorKind::WheelNotFound,
            "wheelConfigurationId",
            "the wheel configuration does not exist",
        ));
    }
    if service
        .devices
        .snapshot()
        .candidates
        .iter()
        .any(|c| c.configuration_id == wheel)
    {
        return Err(Failure::new(
            ResultCode::Conflict,
            ErrorKind::WheelConnected,
            "wheelConfigurationId",
            "a connected wheel cannot be removed",
        ));
    }
    let removed = match service.devices.get() {
        Some(devices) => devices.remove_configuration(wheel).map_err(|code| match code {
            ResultCode::Timeout => Failure::new(code, ErrorKind::Unspecified, "", "the device manager did not answer"),
            _ => Failure::new(
                ResultCode::Conflict,
                ErrorKind::Unspecified,
                "",
                "the wheel cannot be removed while a wheel transition is in progress; try again",
            ),
        }),
        None => service.store.remove_wheel_configuration(wheel).map_err(Failure::from),
    };
    if removed.is_ok() {
        service.log(
            Severity::Info,
            "wheels",
            format!("saved wheel {wheel} removed"),
        );
    }
    removed
}

fn runtime_settings(service: &Service) -> RuntimeSettings {
    service
        .call(|c, _| c.runtime_settings())
        .unwrap_or_else(|_| service.runtime.view().settings)
}

fn set_runtime_settings(service: &Service, settings: RuntimeSettings) -> Result<(), Failure> {
    if validate_runtime_settings(&settings).is_err() {
        let field =
            if !(MINIMUM_RANGE_DEGREES..=MAXIMUM_RANGE_DEGREES).contains(&settings.range_degrees) {
                "rangeDegrees"
            } else {
                ""
            };
        return Err(Failure::invalid(
            field,
            format!(
                "runtime settings are outside their supported ranges \
                 (range {MINIMUM_RANGE_DEGREES}..={MAXIMUM_RANGE_DEGREES}, gains 0..={NOMINAL_MAX})"
            ),
        ));
    }
    let applied = match service.devices.get() {
        Some(devices) => devices.set_settings(settings).map_err(|code| match code {
            ResultCode::InvalidArgument => Failure::new(
                code,
                ErrorKind::RangeUnsupported,
                "rangeDegrees",
                format!(
                    "the selected wheel does not support a {}-degree range",
                    settings.range_degrees
                ),
            ),
            ResultCode::Timeout => Failure::new(
                code,
                ErrorKind::Unspecified,
                "",
                "the device manager did not answer",
            ),
            other => Failure::coordinator(other),
        }),
        None => service
            .call(move |c, _| c.set_runtime_settings(settings))
            .and_then(|r| r.map_err(Failure::coordinator)),
    };
    if applied.is_ok() {
        service.log(
            Severity::Info,
            "runtime",
            format!(
                "live runtime settings set by a control client (range {} degrees)",
                settings.range_degrees
            ),
        );
    }
    applied
}

fn telemetry(service: &Service) -> BrokerTelemetryStatus {
    let telemetry = service.runtime.handle().telemetry();
    let output = telemetry.output.unwrap_or_default();
    BrokerTelemetryStatus {
        ticks: telemetry.ticks,
        missed_deadlines: telemetry.missed_deadlines,
        overruns: telemetry.overruns,
        commands: telemetry.commands,
        desired_publications: output.desired_publications,
        barrier_publications: output.barrier_publications,
        coalesced_reports: output.coalesced_reports,
        hid_submissions: output.hid_submissions,
        hid_completions: output.hid_completions,
        write_failures: output.write_failures,
        maximum_queue_depth: output.maximum_queue_depth,
    }
}

/// Emergency Stop: latch through the runtime with a short timeout; when the
/// runtime does not answer, stop the output directly (pump shutdown: final
/// StopAll, transport closed), tell the device layer to detach, keep a
/// host-side latch that refuses providers, and retry the coordinator latch.
pub(crate) fn emergency_stop(service: &Service) {
    match service
        .runtime
        .call(service.options.emergency_stop_timeout, |c, _| {
            c.emergency_stop()
        }) {
        Ok(()) => service.log(
            Severity::Warning,
            "safety",
            "Emergency Stop requested by a control client",
        ),
        Err(error) => {
            service.host_latched.store(true, Ordering::SeqCst);
            service.log(
                Severity::Error,
                "safety",
                format!("Emergency Stop: the runtime did not answer ({error}); stopping the HID output directly"),
            );
            if let Some(attach) = service.link.force_output_stop()
                && let Some(devices) = service.devices.get()
            {
                devices.report_output_fault(attach);
            }
            if !service.is_faulted() {
                let _ = service
                    .runtime
                    .call(service.options.cleanup_timeout, |c, _| c.emergency_stop());
            }
        }
    }
}

fn reset_emergency_stop(
    service: &Service,
    request: ResetEmergencyStopRequest,
) -> Result<(), Failure> {
    if !request.confirm {
        return Err(Failure::new(
            ResultCode::InvalidArgument,
            ErrorKind::ConfirmationRequired,
            "confirm",
            "confirm that the wheel is safe before resetting Emergency Stop",
        ));
    }
    service.call(|c, _| c.reset_emergency_stop())?;
    service.host_latched.store(false, Ordering::SeqCst);
    service.log(
        Severity::Warning,
        "safety",
        "Emergency Stop was reset by a control client after confirmation",
    );
    Ok(())
}

fn force_test(
    service: &Service,
    control: SessionId,
    request: ForceTestRequest,
) -> Result<ForceTestLease, Failure> {
    if request.direction == ForceTestDirection::Stop {
        let code =
            service.call(move |c, now| c.set_force_test(now, control, ForceTestDirection::Stop))?;
        code.map_err(Failure::force_test)?;
        return Ok(ForceTestLease { lease_ms: 0 });
    }
    let snapshot = service.devices.snapshot();
    let wheel_not_ready = || {
        Failure::new(
            ResultCode::DeviceNotReady,
            ErrorKind::WheelNotReady,
            "",
            "the selected wheel is not ready",
        )
    };
    let ambiguous = || {
        Failure::new(
            ResultCode::Conflict,
            ErrorKind::AmbiguousWheel,
            "",
            "select one uniquely identified wheel first",
        )
    };
    let Some(wheel) = snapshot.selected() else {
        return Err(if snapshot.candidates.len() > 1 {
            ambiguous()
        } else {
            wheel_not_ready()
        });
    };
    if wheel.has_identity_conflict {
        return Err(ambiguous());
    }
    if !wheel.is_ready || !snapshot.ready {
        return Err(wheel_not_ready());
    }
    let mismatch = if request.wheel_configuration_id != wheel.configuration_id {
        Some("wheelConfigurationId")
    } else if request.model != wheel.definition.model {
        Some("model")
    } else if request.vendor_id != wheel.vendor_id {
        Some("vendorId")
    } else if request.product_id != wheel.presented_product_id {
        Some("productId")
    } else if request.revision != wheel.version_number {
        Some("revision")
    } else {
        None
    };
    if let Some(field) = mismatch {
        return Err(Failure::new(
            ResultCode::InvalidArgument,
            ErrorKind::ForceTestIdentityMismatch,
            field,
            "the wheel shown does not match the selected wheel; refresh and try again",
        ));
    }
    if service.host_latched.load(Ordering::SeqCst) {
        return Err(Failure::force_test(ResultCode::EmergencyStopLatched));
    }
    let direction = request.direction;
    let code = service.call(move |c, now| {
        let was_active = c.is_force_test_active();
        c.set_force_test(now, control, direction)
            .map(|()| was_active)
    })?;
    let was_active = code.map_err(Failure::force_test)?;
    if !was_active {
        service.log(
            Severity::Info,
            "force-test",
            format!(
                "force test started ({direction:?}) on {}",
                wheel.definition.display_name
            ),
        );
    }
    Ok(ForceTestLease {
        lease_ms: FORCE_TEST_LEASE_MS,
    })
}

fn start_monitor(service: &Service, control: SessionId) -> Result<(), Failure> {
    let snapshot = service.devices.snapshot();
    let Some(wheel) = snapshot.selected() else {
        return Err(Failure::new(
            ResultCode::DeviceNotReady,
            ErrorKind::WheelNotFound,
            "",
            "select a connected wheel first",
        ));
    };
    let device = service
        .link
        .attached_device()
        .filter(|device| {
            snapshot
                .attached_device_path
                .as_deref()
                .is_some_and(|path| path.eq_ignore_ascii_case(&device.path))
        })
        .unwrap_or_else(|| HidDeviceInfo {
            path: wheel.device_path.clone(),
            instance_id: String::new(),
            vendor_id: wheel.vendor_id,
            product_id: wheel.presented_product_id,
            version: wheel.version_number,
            usage_page: 0x01,
            usage: 0x04,
            input_report_len: wheel.input_report_len,
            output_report_len: wheel.output_report_len,
            feature_report_len: wheel.feature_report_len,
            container_id: None,
            location_paths: Vec::new(),
            parent_instance_id: None,
            bus_reported_description: None,
            driver: DriverInfo::default(),
        });
    service.monitor.start(
        control.get(),
        MonitorStart {
            device,
            selected: wheel.device_id,
            devices: Arc::clone(&service.devices),
            counters: Arc::clone(&service.counters),
            diagnostics: Arc::clone(&service.diagnostics),
            wall_clock: Arc::clone(&service.wall_clock),
        },
    )
}

fn broker_info(service: &Service) -> BrokerInfo {
    let facts = &service.facts;
    BrokerInfo {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_major: PROTOCOL_MAJOR,
        protocol_minor: PROTOCOL_MINOR,
        pid: std::process::id(),
        executable_path: facts.executable_path.clone(),
        profile_store_path: facts.profile_store_path.clone(),
        log_directory: facts.log_directory.clone(),
        build_id: facts.build_id.clone(),
        fake_hid: facts.fake_hid,
        soft_stop_enabled: facts.soft_stop_enabled,
    }
}

fn dispatch(service: &Service, control: SessionId, op: u16, payload: &[u8]) -> Reply {
    match op {
        opcode::GET_OVERVIEW => {
            let request: OverviewRequest = parse!(decode_optional(payload));
            let overview = overview::current(service);
            if request.if_changed_since == Some(overview.revision) {
                Reply::Payload(Vec::new())
            } else {
                json(&overview)
            }
        }
        opcode::SELECT_WHEEL => {
            let request: SelectWheelRequest = parse!(decode(payload));
            result(select_wheel(service, request))
        }
        opcode::GET_PROFILES => {
            let request: WheelConfigurationRequest = parse!(decode(payload));
            result(
                service
                    .store
                    .profiles(request.wheel_configuration_id)
                    .map_err(Failure::from),
            )
        }
        opcode::VALIDATE_PROFILE => {
            let request: UpsertProfileRequest = parse!(decode(payload));
            let mut report = service.store.validate_profile(&request);
            if has_identity_conflict(service, request.wheel_configuration_id) {
                let failure = identity_conflict();
                report.issues.insert(
                    0,
                    ValidationIssue {
                        field: failure.field,
                        kind: failure.kind,
                        message: failure.message,
                    },
                );
            }
            json(&report)
        }
        opcode::UPSERT_PROFILE => {
            let request: UpsertProfileRequest = parse!(decode(payload));
            let saved = ensure_editable(service, request.wheel_configuration_id).and_then(|()| {
                service
                    .store
                    .upsert_profile(&request)
                    .map_err(Failure::from)
            });
            if let Ok(profile) = &saved {
                service.log(
                    Severity::Info,
                    "profiles",
                    format!("profile \"{}\" saved", profile.name),
                );
                reapply(service, request.wheel_configuration_id);
            }
            result(saved)
        }
        opcode::DELETE_PROFILE => {
            let request: DeleteProfileRequest = parse!(decode(payload));
            let deleted = ensure_editable(service, request.wheel_configuration_id).and_then(|()| {
                service
                    .store
                    .delete_profile(&request)
                    .map_err(Failure::from)
            });
            if let Ok(profile) = &deleted {
                service.log(
                    Severity::Info,
                    "profiles",
                    format!("profile \"{}\" deleted", profile.name),
                );
                reapply(service, request.wheel_configuration_id);
            }
            empty(deleted.map(drop))
        }
        opcode::SET_WHEEL_DEFAULT => {
            let request: SetWheelDefaultRequest = parse!(decode(payload));
            let saved = ensure_editable(service, request.wheel_configuration_id).and_then(|()| {
                service
                    .store
                    .set_wheel_default(&request)
                    .map_err(Failure::from)
            });
            if saved.is_ok() {
                service.log(Severity::Info, "profiles", "wheel default settings saved");
                reapply(service, request.wheel_configuration_id);
            }
            result(saved)
        }
        opcode::IMPORT_PROFILES => {
            let request: ImportRequest = parse!(decode(payload));
            let imported =
                ensure_editable(service, request.wheel_configuration_id).and_then(|()| {
                    service
                        .store
                        .import_profiles(&request)
                        .map_err(Failure::from)
                });
            if let Ok(summary) = &imported
                && summary.committed
            {
                service.log(
                    Severity::Info,
                    "profiles",
                    format!(
                        "imported profiles: {} added, {} replaced",
                        summary.added, summary.replaced
                    ),
                );
                reapply(service, request.wheel_configuration_id);
            }
            result(imported)
        }
        opcode::REMOVE_WHEEL_CONFIGURATION => {
            let request: WheelConfigurationRequest = parse!(decode(payload));
            empty(remove_wheel(service, request.wheel_configuration_id))
        }
        opcode::GET_RECENT_APPLICATIONS => {
            parse!(expect_empty(payload));
            json(&service.store.recent_applications())
        }
        opcode::START_INPUT_MONITOR => {
            parse!(expect_empty(payload));
            empty(start_monitor(service, control))
        }
        opcode::GET_INPUT_SNAPSHOT => {
            let request: InputSnapshotRequest = parse!(decode_optional(payload));
            match service.monitor.snapshot(request.after_sequence) {
                Some(snapshot) => json(&snapshot),
                None => Reply::Payload(Vec::new()),
            }
        }
        opcode::STOP_INPUT_MONITOR => {
            parse!(expect_empty(payload));
            empty(service.monitor.stop(control.get()))
        }
        opcode::GET_DIAGNOSTICS => {
            parse!(expect_empty(payload));
            json(&DiagnosticSnapshot {
                broker_version: env!("CARGO_PKG_VERSION").to_owned(),
                operating_system: service.system_info.operating_system(),
                memory_integrity_enabled: service.system_info.memory_integrity_enabled(),
                overview: overview::current(service),
                telemetry: telemetry(service),
                recent_events: service.diagnostics.snapshot(),
            })
        }
        opcode::GET_DIAGNOSTIC_EVENTS => {
            let request: DiagnosticPageRequest = parse!(decode(payload));
            result(
                service
                    .diagnostics
                    .page(request.offset, request.count, request.min_severity)
                    .map_err(Failure::from),
            )
        }
        opcode::GET_TELEMETRY => {
            parse!(expect_empty(payload));
            json(&telemetry(service))
        }
        opcode::GET_RUNTIME_SETTINGS => {
            parse!(expect_empty(payload));
            json(&runtime_settings(service))
        }
        opcode::SET_RUNTIME_SETTINGS => {
            let request: RuntimeSettings = parse!(decode(payload));
            empty(set_runtime_settings(service, request))
        }
        opcode::EMERGENCY_STOP => {
            // Always succeeds; a payload is ignored rather than delaying the stop.
            emergency_stop(service);
            Reply::Payload(Vec::new())
        }
        opcode::RESET_EMERGENCY_STOP => {
            let request: ResetEmergencyStopRequest = if payload.is_empty() {
                ResetEmergencyStopRequest { confirm: false }
            } else {
                parse!(decode(payload))
            };
            empty(reset_emergency_stop(service, request))
        }
        opcode::SET_FORCE_TEST => {
            let request: ForceTestRequest = parse!(decode(payload));
            result(force_test(service, control, request))
        }
        opcode::SHUTDOWN => {
            let request: ShutdownRequest = parse!(decode_optional(payload));
            let outcome = service
                .runtime
                .handle()
                .stop_all_and_drain(service.options.drain_timeout);
            service.log(
                Severity::Warning,
                "lifecycle",
                format!(
                    "shutdown requested by a control client ({}); output drained: {outcome:?}",
                    if request.reason.is_empty() {
                        "no reason given"
                    } else {
                        &request.reason
                    }
                ),
            );
            Reply::Shutdown(request.reason)
        }
        opcode::GET_BROKER_INFO => {
            parse!(expect_empty(payload));
            json(&broker_info(service))
        }
        other => Reply::Error(Failure::new(
            ResultCode::Unsupported,
            ErrorKind::UnsupportedOperation,
            "",
            format!("opcode {other:#06x} is not supported"),
        )),
    }
}

/// Serves one control connection until it ends.
pub(crate) fn run(service: &Arc<Service>, connection: ServerConnection) {
    let Some(session_id) = SessionId::new(service.next_control_session()) else {
        return;
    };
    let _guard = ControlGuard {
        service: Arc::clone(service),
        session: session_id,
    };
    let mut session = ServerSession::new(connection, service.options.session);
    if let Err(end) = session.handshake(|_| {
        Ok(HelloAccept {
            session_id: session_id.into(),
            broker_version: hello::VERSION,
            capabilities: 0,
        })
    }) {
        service.log_violation(format!("control connection refused: {end}"));
        return;
    }
    loop {
        let frame = match session.next_request() {
            Ok(frame) => frame,
            Err(end) => {
                if matches!(
                    end,
                    logicontrol_ipc::SessionEnd::Closed(_)
                        | logicontrol_ipc::SessionEnd::TooManyProtocolErrors
                ) {
                    service.log_violation(format!("control connection closed: {end}"));
                }
                break;
            }
        };
        if frame.header.opcode == opcode::GOODBYE {
            let _ = session.reply(&frame.header, &[]);
            break;
        }
        let sent = match dispatch(service, session_id, frame.header.opcode, &frame.payload) {
            Reply::Payload(payload) => session.reply(&frame.header, &payload),
            Reply::Error(failure) => {
                session.reply_error(&frame.header, failure.code, &failure.body())
            }
            Reply::Malformed(failure) => {
                service.log_violation(format!(
                    "control request {:#06x}: {}",
                    frame.header.opcode, failure.message
                ));
                session.reply_malformed(&frame.header, failure.code, &failure.body())
            }
            Reply::Shutdown(reason) => {
                let sent = session.reply(&frame.header, &[]);
                if let Some(hook) = service.shutdown_hook.get() {
                    hook(reason);
                }
                sent
            }
        };
        if sent.is_err() {
            break;
        }
    }
    service.diagnostics.record(
        Severity::Trace,
        "ipc",
        format!("control session {session_id} ended"),
    );
}
