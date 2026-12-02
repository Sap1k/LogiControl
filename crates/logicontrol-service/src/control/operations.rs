// SPDX-License-Identifier: GPL-3.0-or-later

//! Wheel selection and removal, live runtime settings, the input monitor,
//! telemetry and the broker's own facts.

use crate::failure::Failure;
use crate::input::MonitorStart;
use crate::overview;
use crate::service::Service;
use logicontrol_common::{ConfigurationId, SessionId, Severity};
use logicontrol_devices::SelectError;
use logicontrol_hid::{DriverInfo, HidDeviceInfo};
use logicontrol_protocol::control::{
    BrokerInfo, BrokerTelemetryStatus, DiagnosticSnapshot, Overview, SelectWheelRequest,
};
use logicontrol_protocol::ipc::{ErrorKind, PROTOCOL_MAJOR, PROTOCOL_MINOR, ResultCode};
use logicontrol_protocol::validate::{
    MAXIMUM_RANGE_DEGREES, MINIMUM_RANGE_DEGREES, validate_runtime_settings,
};
use logicontrol_protocol::{NOMINAL_MAX, RuntimeSettings};
use std::sync::Arc;

/// `SelectWheel`: the overview once the selection is in effect.
pub(super) fn select_wheel(
    service: &Service,
    request: SelectWheelRequest,
) -> Result<Overview, Failure> {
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

/// `RemoveWheelConfiguration`: only a saved wheel that is not connected.
pub(super) fn remove_wheel(service: &Service, wheel: ConfigurationId) -> Result<(), Failure> {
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

/// `GetRuntimeSettings`: from the runtime, or the cached view when it does
/// not answer.
pub(super) fn runtime_settings(service: &Service) -> RuntimeSettings {
    service
        .call(|c, _| c.runtime_settings())
        .unwrap_or_else(|_| service.runtime.view().settings)
}

/// `SetRuntimeSettings`: checked against the protocol bounds, then applied
/// through the device layer (which checks the wheel's range support).
pub(super) fn set_runtime_settings(
    service: &Service,
    settings: RuntimeSettings,
) -> Result<(), Failure> {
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

/// `GetTelemetry`: the runtime and output counters.
pub(super) fn telemetry(service: &Service) -> BrokerTelemetryStatus {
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

/// `GetDiagnostics`: the support snapshot.
pub(super) fn diagnostics(service: &Service) -> DiagnosticSnapshot {
    DiagnosticSnapshot {
        broker_version: env!("CARGO_PKG_VERSION").to_owned(),
        operating_system: service.system_info.operating_system(),
        memory_integrity_enabled: service.system_info.memory_integrity_enabled(),
        overview: overview::current(service),
        telemetry: telemetry(service),
        recent_events: service.diagnostics.snapshot(),
    }
}

/// `StartInputMonitor` for the control session `control`, on the attached
/// interface of the selected wheel (or the wheel's own path before attach).
pub(super) fn start_monitor(service: &Service, control: SessionId) -> Result<(), Failure> {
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

/// `GetBrokerInfo`.
pub(super) fn broker_info(service: &Service) -> BrokerInfo {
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
