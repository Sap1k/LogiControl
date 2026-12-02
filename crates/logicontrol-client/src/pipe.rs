// SPDX-License-Identifier: GPL-3.0-or-later

//! [`PipeControlClient`]: [`ControlApi`] over the IPC v2 control pipe.

use crate::api::{ClientError, ClientResult, ControlApi};
use logicontrol_common::{ConfigurationId, DeviceId};
use logicontrol_ipc::{
    ClientConnection, ConnectError, InstanceName, NameError, PipeName, RequestError,
};
use logicontrol_protocol::control::{
    BrokerInfo, BrokerTelemetryStatus, ControlRequest, DeleteProfile, DeleteProfileRequest,
    DiagnosticEventPage, DiagnosticPageRequest, DiagnosticSnapshot, EmergencyStop, ForceTestLease,
    ForceTestRequest, GameProfileInfo, GetBrokerInfo, GetDiagnosticEvents, GetDiagnostics,
    GetInputSnapshot, GetOverview, GetProfiles, GetRecentApplications, GetRuntimeSettings,
    GetTelemetry, ImportProfiles, ImportRequest, ImportSummary, InputSnapshot,
    InputSnapshotRequest, Overview, OverviewRequest, RecentApplicationInfo,
    RemoveWheelConfiguration, ResetEmergencyStop, ResetEmergencyStopRequest, SelectWheel,
    SelectWheelRequest, SetForceTest, SetRuntimeSettings, SetWheelDefault, SetWheelDefaultRequest,
    Shutdown, ShutdownRequest, StartInputMonitor, StopInputMonitor, UpsertProfile,
    UpsertProfileRequest, ValidateProfile, ValidationReport, WheelConfigurationRequest,
    WheelProfileSet,
};
use logicontrol_protocol::ipc::error_body::ErrorBody;
use logicontrol_protocol::ipc::hello::{HELLO_BUILD_ID, HelloRequest, HelloResponse, VERSION};
use logicontrol_protocol::ipc::limits::CONTROL_REQUEST_DEADLINE_MS;
use logicontrol_protocol::ipc::{Arch, PROTOCOL_MINOR, ResultCode, Role};
use logicontrol_protocol::model::RuntimeSettings;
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

/// The Hello this client sends on the control pipe: this build's
/// [`VERSION`] and [`HELLO_BUILD_ID`].
pub fn control_hello() -> HelloRequest {
    HelloRequest::new(
        Role::Control,
        Arch::current(),
        PROTOCOL_MINOR,
        VERSION,
        HELLO_BUILD_ID,
    )
}

/// Whether the broker's control pipe exists for `instance` (`None` = the
/// production name). Connects to nothing. A pipe name that cannot be built
/// (the current user's SID is unavailable) is a [`ClientError::Protocol`] error.
pub fn control_pipe_exists(instance: Option<&InstanceName>) -> ClientResult<bool> {
    let name = PipeName::for_current_user(Role::Control, instance)?;
    Ok(logicontrol_ipc::pipe_exists(&name))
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
    pub fn connect(instance: Option<&InstanceName>) -> ClientResult<Self> {
        let mut client = Self::disconnected(instance)?;
        client.reconnect()?;
        Ok(client)
    }

    /// Connects to the instance named by `LOGICONTROL_IPC_INSTANCE`, or the
    /// production pipe when it is unset.
    pub fn connect_default() -> ClientResult<Self> {
        let instance = InstanceName::from_env()?;
        Self::connect(instance.as_ref())
    }

    /// A client for `instance` that has not connected yet; the first call (or
    /// [`Self::reconnect`]) connects. Fails only when the pipe name cannot
    /// be built (the current user's SID is unavailable).
    pub fn disconnected(instance: Option<&InstanceName>) -> ClientResult<Self> {
        Ok(Self {
            name: PipeName::for_current_user(Role::Control, instance)?,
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

    /// The deadline for each request and the Hello exchange.
    pub fn request_deadline(&self) -> Duration {
        self.request_deadline
    }

    /// Sets how long a connect waits for a free pipe instance.
    pub fn set_connect_wait(&mut self, wait: Duration) {
        self.connect_wait = wait;
    }

    /// Whether a connection is open and not poisoned by an earlier failure.
    pub fn is_connected(&self) -> bool {
        self.connection.as_ref().is_some_and(|c| !c.is_poisoned())
    }

    /// The broker's Hello response from the last successful connect.
    pub fn hello(&self) -> Option<&HelloResponse> {
        self.hello.as_ref()
    }

    /// The control pipe this client connects to.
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
        )?;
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
            // Nothing was sent; the connection stays usable.
            Err(error @ RequestError::PayloadTooLarge { .. }) => return Err(error.into()),
            Err(error) => {
                self.connection = None;
                return Err(error.into());
            }
        };
        if response.status.is_ok() {
            return Ok(response.payload);
        }
        match ErrorBody::decode(&response.payload) {
            Ok(body) => Err(broker_error(response.status, body)),
            Err(error) => Err(ClientError::Protocol(format!(
                "undecodable error body for {}: {error}",
                response.status
            ))),
        }
    }

    /// One typed exchange: encodes `request`, sends it with its opcode and
    /// decodes the successful reply. An unparsable reply is a
    /// [`ClientError::Protocol`] error and leaves the connection open.
    fn send<R: ControlRequest>(&mut self, request: &R) -> ClientResult<R::Response> {
        let payload = request
            .encode()
            .map_err(|e| ClientError::Protocol(format!("cannot encode request: {e}")))?;
        let reply = self.call(R::OPCODE, &payload)?;
        R::decode_response(&reply)
            .map_err(|e| ClientError::Protocol(format!("reply to opcode {:#06x}: {e}", R::OPCODE)))
    }
}

impl Drop for PipeControlClient {
    fn drop(&mut self) {
        self.disconnect();
    }
}

/// A broker refusal carried in an [`ErrorBody`].
fn broker_error(code: ResultCode, body: ErrorBody) -> ClientError {
    ClientError::Broker {
        code,
        kind: body.kind,
        field: (!body.field.is_empty()).then_some(body.field),
        message: body.message,
    }
}

/// A refused Hello: the broker's error body, or a protocol error without one.
fn refused(code: ResultCode, body: Option<ErrorBody>) -> ClientError {
    match body {
        Some(body) => broker_error(code, body),
        None => ClientError::Protocol(format!("Hello refused with {code} and no valid error body")),
    }
}

/// An instance name or pipe name that cannot be built.
impl From<NameError> for ClientError {
    fn from(error: NameError) -> Self {
        Self::Protocol(error.to_string())
    }
}

impl From<ConnectError> for ClientError {
    fn from(error: ConnectError) -> Self {
        match error {
            ConnectError::NotFound => Self::NotRunning,
            ConnectError::Busy | ConnectError::Timeout => Self::Timeout,
            ConnectError::AccessDenied | ConnectError::ServerNotOwnedByUser => {
                Self::ServerNotOwnedByUser
            }
            ConnectError::VersionMismatch {
                broker_major,
                broker_minor,
            } => Self::VersionMismatch {
                broker_major,
                broker_minor,
            },
            ConnectError::WrongRole { body } => refused(ResultCode::WrongRole, body),
            ConnectError::ConnectionLimit { body } => refused(ResultCode::DeviceFull, body),
            ConnectError::EmergencyStopLatched { body } => {
                refused(ResultCode::EmergencyStopLatched, body)
            }
            ConnectError::Refused { status, body } => refused(status, body),
            ConnectError::Disconnected => Self::Disconnected,
            ConnectError::Protocol(fault) => Self::Protocol(fault.to_string()),
            ConnectError::Io(error) => Self::Protocol(format!("cannot connect: {error}")),
        }
    }
}

impl From<RequestError> for ClientError {
    fn from(error: RequestError) -> Self {
        match error {
            RequestError::Timeout => Self::Timeout,
            RequestError::Poisoned | RequestError::Disconnected | RequestError::Io(_) => {
                Self::Disconnected
            }
            RequestError::Protocol(fault) => Self::Protocol(fault.to_string()),
            RequestError::PayloadTooLarge { len, max } => Self::Protocol(format!(
                "request of {len} bytes exceeds the {max}-byte limit"
            )),
        }
    }
}

impl ControlApi for PipeControlClient {
    fn overview(&mut self, if_changed_since: Option<u64>) -> ClientResult<Option<Overview>> {
        self.send(&GetOverview(OverviewRequest { if_changed_since }))
    }

    fn select_wheel(&mut self, device: Option<DeviceId>) -> ClientResult<Overview> {
        self.send(&SelectWheel(SelectWheelRequest { device_id: device }))
    }

    fn profiles(&mut self, wheel: ConfigurationId) -> ClientResult<WheelProfileSet> {
        self.send(&GetProfiles(WheelConfigurationRequest {
            wheel_configuration_id: wheel,
        }))
    }

    fn validate_profile(
        &mut self,
        request: &UpsertProfileRequest,
    ) -> ClientResult<ValidationReport> {
        self.send(&ValidateProfile(request.clone()))
    }

    fn upsert_profile(&mut self, request: &UpsertProfileRequest) -> ClientResult<GameProfileInfo> {
        self.send(&UpsertProfile(request.clone()))
    }

    fn delete_profile(&mut self, request: &DeleteProfileRequest) -> ClientResult<()> {
        self.send(&DeleteProfile(*request))
    }

    fn set_wheel_default(
        &mut self,
        request: &SetWheelDefaultRequest,
    ) -> ClientResult<WheelProfileSet> {
        self.send(&SetWheelDefault(*request))
    }

    fn import_profiles(&mut self, request: &ImportRequest) -> ClientResult<ImportSummary> {
        self.send(&ImportProfiles(request.clone()))
    }

    fn remove_wheel_configuration(&mut self, wheel: ConfigurationId) -> ClientResult<()> {
        self.send(&RemoveWheelConfiguration(WheelConfigurationRequest {
            wheel_configuration_id: wheel,
        }))
    }

    fn recent_applications(&mut self) -> ClientResult<Vec<RecentApplicationInfo>> {
        self.send(&GetRecentApplications)
    }

    fn start_input_monitor(&mut self) -> ClientResult<()> {
        self.send(&StartInputMonitor)
    }

    fn input_snapshot(&mut self, after_sequence: u64) -> ClientResult<Option<InputSnapshot>> {
        self.send(&GetInputSnapshot(InputSnapshotRequest { after_sequence }))
    }

    fn stop_input_monitor(&mut self) -> ClientResult<()> {
        self.send(&StopInputMonitor)
    }

    fn diagnostics(&mut self) -> ClientResult<DiagnosticSnapshot> {
        self.send(&GetDiagnostics)
    }

    fn diagnostic_events(
        &mut self,
        request: &DiagnosticPageRequest,
    ) -> ClientResult<DiagnosticEventPage> {
        self.send(&GetDiagnosticEvents(*request))
    }

    fn telemetry(&mut self) -> ClientResult<BrokerTelemetryStatus> {
        self.send(&GetTelemetry)
    }

    fn runtime_settings(&mut self) -> ClientResult<RuntimeSettings> {
        self.send(&GetRuntimeSettings)
    }

    fn set_runtime_settings(&mut self, settings: &RuntimeSettings) -> ClientResult<()> {
        self.send(&SetRuntimeSettings(*settings))
    }

    fn emergency_stop(&mut self) -> ClientResult<()> {
        self.send(&EmergencyStop)
    }

    fn reset_emergency_stop(&mut self) -> ClientResult<()> {
        self.send(&ResetEmergencyStop(ResetEmergencyStopRequest {
            confirm: true,
        }))
    }

    fn set_force_test(&mut self, request: &ForceTestRequest) -> ClientResult<ForceTestLease> {
        self.send(&SetForceTest(*request))
    }

    fn broker_info(&mut self) -> ClientResult<BrokerInfo> {
        self.send(&GetBrokerInfo)
    }

    fn shutdown(&mut self, reason: &str) -> ClientResult<()> {
        self.send(&Shutdown(ShutdownRequest {
            reason: reason.to_owned(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // The client takes validated names; a rejected name maps to `Protocol`.
        for bad in ["Bad Name", ""] {
            assert!(matches!(
                InstanceName::new(bad).map_err(ClientError::from),
                Err(ClientError::Protocol(_))
            ));
        }
    }
}
