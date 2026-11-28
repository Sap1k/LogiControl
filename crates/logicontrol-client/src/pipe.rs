// SPDX-License-Identifier: GPL-3.0-or-later

//! [`PipeControlClient`]: [`ControlApi`] over the IPC v2 control pipe.

use crate::api::{ClientError, ClientResult, ControlApi};
use logicontrol_common::{ConfigurationId, DeviceId};
use logicontrol_ipc::{ClientConnection, ConnectError, InstanceName, PipeName, RequestError};
use logicontrol_protocol::control::{
    BrokerInfo, BrokerTelemetryStatus, DeleteProfileRequest, DiagnosticEventPage,
    DiagnosticPageRequest, DiagnosticSnapshot, ForceTestLease, ForceTestRequest, GameProfileInfo,
    ImportRequest, ImportSummary, InputSnapshot, InputSnapshotRequest, Overview, OverviewRequest,
    RecentApplicationInfo, ResetEmergencyStopRequest, RuntimeSettingsDto, SelectWheelRequest,
    SetWheelDefaultRequest, ShutdownRequest, UpsertProfileRequest, ValidationReport,
    WheelConfigurationRequest, WheelProfileSet,
};
use logicontrol_protocol::ipc::error_body::ErrorBody;
use logicontrol_protocol::ipc::hello::{BUILD_ID_LEN, HelloRequest, HelloResponse, pack_version};
use logicontrol_protocol::ipc::limits::CONTROL_REQUEST_DEADLINE_MS;
use logicontrol_protocol::ipc::{Arch, PROTOCOL_MINOR, ResultCode, Role, opcode};
use logicontrol_protocol::model::RuntimeSettings;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::time::Duration;

/// Default per-request deadline (5 s).
pub const DEFAULT_REQUEST_DEADLINE: Duration =
    Duration::from_millis(CONTROL_REQUEST_DEADLINE_MS as u64);

/// A short deadline for safety-critical calls (Emergency Stop, force-test
/// renewals) on a dedicated client instance; see
/// [`PipeControlClient::set_request_deadline`].
pub const SHORT_REQUEST_DEADLINE: Duration = Duration::from_millis(250);

/// How long `connect` waits for a free pipe instance.
pub const DEFAULT_CONNECT_WAIT: Duration = Duration::from_millis(1_000);

/// Deadline for the best-effort Goodbye sent on drop.
pub const GOODBYE_DEADLINE: Duration = Duration::from_millis(250);

/// Compile-time environment variable holding the 40-hex-digit git commit
/// (`LOGICONTROL_BUILD_ID`); absent or malformed means a build ID of zeros.
pub const BUILD_ID_ENV_VAR: &str = "LOGICONTROL_BUILD_ID";

/// This crate's version packed for Hello (`major << 24 | minor << 16 | patch`).
pub fn client_version() -> u32 {
    let part = |text: &str| text.parse::<u32>().unwrap_or(0);
    let major = part(env!("CARGO_PKG_VERSION_MAJOR")).min(u32::from(u8::MAX)) as u8;
    let minor = part(env!("CARGO_PKG_VERSION_MINOR")).min(u32::from(u8::MAX)) as u8;
    let patch = part(env!("CARGO_PKG_VERSION_PATCH")).min(u32::from(u16::MAX)) as u16;
    pack_version(major, minor, patch)
}

/// The build ID baked in at compile time, or zeros.
pub fn client_build_id() -> [u8; BUILD_ID_LEN] {
    option_env!("LOGICONTROL_BUILD_ID")
        .and_then(parse_build_id)
        .unwrap_or([0; BUILD_ID_LEN])
}

/// Parses 40 hex digits into a SHA-1.
pub fn parse_build_id(text: &str) -> Option<[u8; BUILD_ID_LEN]> {
    let text = text.trim();
    if text.len() != BUILD_ID_LEN * 2 || !text.is_ascii() {
        return None;
    }
    let mut out = [0u8; BUILD_ID_LEN];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// The Hello this client sends on the control pipe.
pub fn control_hello() -> HelloRequest {
    HelloRequest::new(
        Role::Control,
        Arch::current(),
        PROTOCOL_MINOR,
        client_version(),
        client_build_id(),
    )
}

/// Whether the broker's control pipe exists for `instance` (`None` = the
/// production name). Connects to nothing. An invalid instance name is a
/// [`ClientError::Protocol`] error.
pub fn control_pipe_exists(instance: Option<&str>) -> ClientResult<bool> {
    let name = control_pipe_name(instance)?;
    Ok(logicontrol_ipc::pipe_exists(&name))
}

fn control_pipe_name(instance: Option<&str>) -> ClientResult<PipeName> {
    let instance = instance
        .map(InstanceName::new)
        .transpose()
        .map_err(|e| ClientError::Protocol(e.to_string()))?;
    PipeName::for_current_user(Role::Control, instance.as_ref())
        .map_err(|e| ClientError::Protocol(e.to_string()))
}

/// The control-plane client over the named pipe.
///
/// Connection behaviour:
/// - After `Timeout`, `Disconnected` or `Protocol` from the transport the
///   client is disconnected ([`Self::is_connected`] is false). A failed call
///   never reconnects by itself.
/// - A call made while disconnected first attempts exactly one connect. If
///   that fails the call returns the connect error (`NotRunning` when no
///   broker pipe exists; `ServerNotOwnedByUser` or `VersionMismatch` when
///   those apply) and sends nothing.
/// - [`Self::reconnect`] drops any current connection and connects again.
/// - Dropping the client sends Goodbye with [`GOODBYE_DEADLINE`].
///
/// A broker error reply (`ClientError::Broker`) and an unparsable JSON reply
/// (`ClientError::Protocol` from JSON) leave the connection open.
pub struct PipeControlClient {
    name: PipeName,
    connection: Option<ClientConnection>,
    hello: Option<HelloResponse>,
    request_deadline: Duration,
    connect_wait: Duration,
}

impl std::fmt::Debug for PipeControlClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipeControlClient")
            .field("pipe", &self.name.as_str())
            .field("connected", &self.is_connected())
            .field("request_deadline", &self.request_deadline)
            .finish()
    }
}

impl PipeControlClient {
    /// Connects to the control pipe of `instance` (`None` = production).
    pub fn connect(instance: Option<&str>) -> ClientResult<Self> {
        let mut client = Self::disconnected(instance)?;
        client.reconnect()?;
        Ok(client)
    }

    /// Connects to the instance named by `LOGICONTROL_IPC_INSTANCE`, or the
    /// production pipe when it is unset.
    pub fn connect_default() -> ClientResult<Self> {
        let instance =
            InstanceName::from_env().map_err(|e| ClientError::Protocol(e.to_string()))?;
        Self::connect(instance.as_ref().map(InstanceName::as_str))
    }

    /// A client for `instance` that has not connected yet; the first call (or
    /// [`Self::reconnect`]) connects.
    pub fn disconnected(instance: Option<&str>) -> ClientResult<Self> {
        Ok(Self {
            name: control_pipe_name(instance)?,
            connection: None,
            hello: None,
            request_deadline: DEFAULT_REQUEST_DEADLINE,
            connect_wait: DEFAULT_CONNECT_WAIT,
        })
    }

    /// Sets the deadline for every later request (and the Hello exchange).
    pub fn set_request_deadline(&mut self, deadline: Duration) {
        self.request_deadline = deadline;
    }

    pub fn request_deadline(&self) -> Duration {
        self.request_deadline
    }

    /// Sets how long a connect waits for a free pipe instance.
    pub fn set_connect_wait(&mut self, wait: Duration) {
        self.connect_wait = wait;
    }

    pub fn is_connected(&self) -> bool {
        self.connection.as_ref().is_some_and(|c| !c.is_poisoned())
    }

    /// The broker's Hello response from the last successful connect.
    pub fn hello(&self) -> Option<&HelloResponse> {
        self.hello.as_ref()
    }

    pub fn pipe_name(&self) -> &PipeName {
        &self.name
    }

    /// Drops any connection (sending Goodbye if it is healthy) and connects again.
    pub fn reconnect(&mut self) -> ClientResult<()> {
        self.disconnect();
        let (connection, hello) = ClientConnection::connect_with_deadline(
            &self.name,
            &control_hello(),
            self.connect_wait,
            self.request_deadline,
        )
        .map_err(map_connect)?;
        self.connection = Some(connection);
        self.hello = Some(hello);
        Ok(())
    }

    /// Sends Goodbye (best effort) and closes the connection.
    pub fn disconnect(&mut self) {
        if let Some(connection) = self.connection.take() {
            connection.close(GOODBYE_DEADLINE.min(self.request_deadline));
        }
    }

    /// One raw exchange: returns the `Ok` payload, or the decoded broker error.
    fn call(&mut self, opcode: u16, payload: &[u8]) -> ClientResult<Vec<u8>> {
        if !self.is_connected() {
            self.connection = None;
            self.reconnect()?;
        }
        let Some(connection) = self.connection.as_mut() else {
            return Err(ClientError::NotRunning);
        };
        let response = match connection.request(opcode, payload, self.request_deadline) {
            Ok(response) => response,
            Err(RequestError::PayloadTooLarge { len, max }) => {
                return Err(ClientError::Protocol(format!(
                    "request of {len} bytes exceeds the {max}-byte limit"
                )));
            }
            Err(error) => {
                self.connection = None;
                return Err(map_request(error));
            }
        };
        if response.status.is_ok() {
            return Ok(response.payload);
        }
        match ErrorBody::decode(&response.payload) {
            Ok(body) => Err(ClientError::Broker {
                code: response.status,
                kind: body.kind,
                field: (!body.field.is_empty()).then_some(body.field),
                message: body.message,
            }),
            Err(error) => Err(ClientError::Protocol(format!(
                "undecodable error body for {}: {error}",
                response.status
            ))),
        }
    }

    fn call_json<T: DeserializeOwned>(&mut self, opcode: u16, payload: &[u8]) -> ClientResult<T> {
        let reply = self.call(opcode, payload)?;
        parse(opcode, &reply)
    }

    /// A reply that may be empty ("not modified").
    fn call_optional<T: DeserializeOwned>(
        &mut self,
        opcode: u16,
        payload: &[u8],
    ) -> ClientResult<Option<T>> {
        let reply = self.call(opcode, payload)?;
        if reply.is_empty() {
            Ok(None)
        } else {
            parse(opcode, &reply).map(Some)
        }
    }

    /// For responses the protocol defines as empty; any payload is ignored.
    fn call_empty(&mut self, opcode: u16, payload: &[u8]) -> ClientResult<()> {
        self.call(opcode, payload).map(drop)
    }
}

impl Drop for PipeControlClient {
    fn drop(&mut self) {
        self.disconnect();
    }
}

fn to_json<T: Serialize>(value: &T) -> ClientResult<Vec<u8>> {
    serde_json::to_vec(value)
        .map_err(|e| ClientError::Protocol(format!("cannot encode request: {e}")))
}

fn parse<T: DeserializeOwned>(opcode: u16, payload: &[u8]) -> ClientResult<T> {
    serde_json::from_slice(payload)
        .map_err(|e| ClientError::Protocol(format!("reply to opcode {opcode:#06x}: {e}")))
}

fn map_connect(error: ConnectError) -> ClientError {
    match error {
        ConnectError::NotFound => ClientError::NotRunning,
        ConnectError::Busy | ConnectError::Timeout => ClientError::Timeout,
        ConnectError::AccessDenied | ConnectError::ServerNotOwnedByUser => {
            ClientError::ServerNotOwnedByUser
        }
        ConnectError::VersionMismatch {
            broker_major,
            broker_minor,
        } => ClientError::VersionMismatch {
            broker_major,
            broker_minor,
        },
        ConnectError::WrongRole { body } => refused(ResultCode::WrongRole, body),
        ConnectError::ConnectionLimit { body } => refused(ResultCode::DeviceFull, body),
        ConnectError::EmergencyStopLatched { body } => {
            refused(ResultCode::EmergencyStopLatched, body)
        }
        ConnectError::Refused { status, body } => refused(status, body),
        ConnectError::Disconnected => ClientError::Disconnected,
        ConnectError::Protocol(fault) => ClientError::Protocol(fault.to_string()),
        ConnectError::Io(error) => ClientError::Protocol(format!("cannot connect: {error}")),
    }
}

fn refused(code: ResultCode, body: Option<ErrorBody>) -> ClientError {
    match body {
        Some(body) => ClientError::Broker {
            code,
            kind: body.kind,
            field: (!body.field.is_empty()).then_some(body.field),
            message: body.message,
        },
        None => ClientError::Protocol(format!("Hello refused with {code} and no valid error body")),
    }
}

fn map_request(error: RequestError) -> ClientError {
    match error {
        RequestError::Timeout => ClientError::Timeout,
        RequestError::Poisoned | RequestError::Disconnected => ClientError::Disconnected,
        RequestError::Protocol(fault) => ClientError::Protocol(fault.to_string()),
        RequestError::PayloadTooLarge { len, max } => ClientError::Protocol(format!(
            "request of {len} bytes exceeds the {max}-byte limit"
        )),
        RequestError::Io(_) => ClientError::Disconnected,
    }
}

impl ControlApi for PipeControlClient {
    fn overview(&mut self, if_changed_since: Option<u64>) -> ClientResult<Option<Overview>> {
        let payload = match if_changed_since {
            None => Vec::new(),
            Some(revision) => to_json(&OverviewRequest {
                if_changed_since: Some(revision),
            })?,
        };
        self.call_optional(opcode::GET_OVERVIEW, &payload)
    }

    fn select_wheel(&mut self, device: DeviceId) -> ClientResult<Overview> {
        let payload = to_json(&SelectWheelRequest { device_id: device })?;
        self.call_json(opcode::SELECT_WHEEL, &payload)
    }

    fn profiles(&mut self, wheel: ConfigurationId) -> ClientResult<WheelProfileSet> {
        let payload = to_json(&WheelConfigurationRequest {
            wheel_configuration_id: wheel,
        })?;
        self.call_json(opcode::GET_PROFILES, &payload)
    }

    fn validate_profile(
        &mut self,
        request: &UpsertProfileRequest,
    ) -> ClientResult<ValidationReport> {
        let payload = to_json(request)?;
        self.call_json(opcode::VALIDATE_PROFILE, &payload)
    }

    fn upsert_profile(&mut self, request: &UpsertProfileRequest) -> ClientResult<GameProfileInfo> {
        let payload = to_json(request)?;
        self.call_json(opcode::UPSERT_PROFILE, &payload)
    }

    fn delete_profile(&mut self, request: &DeleteProfileRequest) -> ClientResult<()> {
        let payload = to_json(request)?;
        self.call_empty(opcode::DELETE_PROFILE, &payload)
    }

    fn set_wheel_default(
        &mut self,
        request: &SetWheelDefaultRequest,
    ) -> ClientResult<WheelProfileSet> {
        let payload = to_json(request)?;
        self.call_json(opcode::SET_WHEEL_DEFAULT, &payload)
    }

    fn import_profiles(&mut self, request: &ImportRequest) -> ClientResult<ImportSummary> {
        let payload = to_json(request)?;
        self.call_json(opcode::IMPORT_PROFILES, &payload)
    }

    fn remove_wheel_configuration(&mut self, wheel: ConfigurationId) -> ClientResult<()> {
        let payload = to_json(&WheelConfigurationRequest {
            wheel_configuration_id: wheel,
        })?;
        self.call_empty(opcode::REMOVE_WHEEL_CONFIGURATION, &payload)
    }

    fn recent_applications(&mut self) -> ClientResult<Vec<RecentApplicationInfo>> {
        self.call_json(opcode::GET_RECENT_APPLICATIONS, &[])
    }

    fn start_input_monitor(&mut self) -> ClientResult<()> {
        self.call_empty(opcode::START_INPUT_MONITOR, &[])
    }

    fn input_snapshot(&mut self, after_sequence: u64) -> ClientResult<Option<InputSnapshot>> {
        let payload = to_json(&InputSnapshotRequest { after_sequence })?;
        self.call_optional(opcode::GET_INPUT_SNAPSHOT, &payload)
    }

    fn stop_input_monitor(&mut self) -> ClientResult<()> {
        self.call_empty(opcode::STOP_INPUT_MONITOR, &[])
    }

    fn diagnostics(&mut self) -> ClientResult<DiagnosticSnapshot> {
        self.call_json(opcode::GET_DIAGNOSTICS, &[])
    }

    fn diagnostic_events(
        &mut self,
        request: &DiagnosticPageRequest,
    ) -> ClientResult<DiagnosticEventPage> {
        let payload = to_json(request)?;
        self.call_json(opcode::GET_DIAGNOSTIC_EVENTS, &payload)
    }

    fn telemetry(&mut self) -> ClientResult<BrokerTelemetryStatus> {
        self.call_json(opcode::GET_TELEMETRY, &[])
    }

    fn runtime_settings(&mut self) -> ClientResult<RuntimeSettings> {
        self.call_json::<RuntimeSettingsDto>(opcode::GET_RUNTIME_SETTINGS, &[])
            .map(RuntimeSettings::from)
    }

    fn set_runtime_settings(&mut self, settings: &RuntimeSettings) -> ClientResult<()> {
        let payload = to_json(&RuntimeSettingsDto::from(*settings))?;
        self.call_empty(opcode::SET_RUNTIME_SETTINGS, &payload)
    }

    fn emergency_stop(&mut self) -> ClientResult<()> {
        self.call_empty(opcode::EMERGENCY_STOP, &[])
    }

    fn reset_emergency_stop(&mut self) -> ClientResult<()> {
        let payload = to_json(&ResetEmergencyStopRequest { confirm: true })?;
        self.call_empty(opcode::RESET_EMERGENCY_STOP, &payload)
    }

    fn set_force_test(&mut self, request: &ForceTestRequest) -> ClientResult<ForceTestLease> {
        let payload = to_json(request)?;
        self.call_json(opcode::SET_FORCE_TEST, &payload)
    }

    fn broker_info(&mut self) -> ClientResult<BrokerInfo> {
        self.call_json(opcode::GET_BROKER_INFO, &[])
    }

    fn shutdown(&mut self, reason: &str) -> ClientResult<()> {
        let payload = to_json(&ShutdownRequest {
            reason: reason.to_owned(),
        })?;
        self.call_empty(opcode::SHUTDOWN, &payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_ids_parse_only_full_sha1_hex() {
        let hex = "0123456789abcdef0123456789ABCDEF01234567";
        let id = parse_build_id(hex).unwrap();
        assert_eq!(id[0], 0x01);
        assert_eq!(id[19], 0x67);
        assert_eq!(parse_build_id(&hex[..39]), None);
        assert_eq!(parse_build_id(&hex.replace('0', "g")), None);
        assert_eq!(parse_build_id(""), None);
    }

    #[test]
    fn hello_carries_the_crate_version() {
        let hello = control_hello();
        assert_eq!(hello.role(), Some(Role::Control));
        assert_eq!(hello.arch(), Some(Arch::current()));
        assert_eq!(hello.proto_major, 2);
        let (major, minor, patch) =
            logicontrol_protocol::ipc::hello::unpack_version(hello.client_version);
        assert_eq!(
            format!("{major}.{minor}.{patch}"),
            env!("CARGO_PKG_VERSION")
        );
    }

    #[test]
    fn invalid_instances_are_rejected() {
        assert!(matches!(
            control_pipe_exists(Some("Bad Name")),
            Err(ClientError::Protocol(_))
        ));
        assert!(matches!(
            PipeControlClient::connect(Some("")),
            Err(ClientError::Protocol(_))
        ));
    }
}
