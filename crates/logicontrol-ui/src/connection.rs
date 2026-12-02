// SPDX-License-Identifier: GPL-3.0-or-later

//! The real broker connection: [`ApiFactory`]s over [`PipeControlClient`].
//!
//! Connection handling lives in the client, not in the reducer: a client
//! starts disconnected and connects lazily on its first request; after a
//! transport failure the next request makes exactly one connect attempt
//! (no retry loops). `ClientError`s reach the state model unchanged, so
//! `VersionMismatch` and `ServerNotOwnedByUser` become their own connection
//! states there.
//!
//! The safety worker gets its own client with
//! [`SHORT_REQUEST_DEADLINE`], so Emergency Stop and force-test renewals never
//! wait behind a slow request on the main connection.

use logicontrol_client::{
    ClientError, ClientResult, ControlApi, PipeControlClient, SHORT_REQUEST_DEADLINE,
};
use logicontrol_common::{ConfigurationId, DeviceId};
use logicontrol_ipc::InstanceName;
use logicontrol_protocol::control::{
    BrokerInfo, BrokerTelemetryStatus, DeleteProfileRequest, DiagnosticEventPage,
    DiagnosticPageRequest, DiagnosticSnapshot, ForceTestLease, ForceTestRequest, GameProfileInfo,
    ImportRequest, ImportSummary, InputSnapshot, Overview, RecentApplicationInfo,
    SetWheelDefaultRequest, UpsertProfileRequest, ValidationReport, WheelProfileSet,
};
use logicontrol_protocol::model::RuntimeSettings;

use crate::worker::ApiFactory;

/// A client for the main request worker (default 5 s deadline).
pub fn main_client(instance: Option<&str>) -> Box<dyn ControlApi> {
    match disconnected(instance) {
        Ok(client) => Box::new(client),
        Err(error) => Box::new(Unusable(error)),
    }
}

/// A client for the safety worker ([`SHORT_REQUEST_DEADLINE`]).
pub fn safety_client(instance: Option<&str>) -> Box<dyn ControlApi> {
    match disconnected(instance) {
        Ok(mut client) => {
            client.set_request_deadline(SHORT_REQUEST_DEADLINE);
            Box::new(client)
        }
        Err(error) => Box::new(Unusable(error)),
    }
}

/// A client for the instance named `instance` (`None` = production) that
/// has not connected yet. An invalid name is a [`ClientError::Protocol`] error.
pub(crate) fn disconnected(instance: Option<&str>) -> ClientResult<PipeControlClient> {
    let instance = instance.map(InstanceName::new).transpose()?;
    PipeControlClient::disconnected(instance.as_ref())
}

/// The two factories for [`crate::app::Backend::Threaded`]; each client is
/// created on its worker thread. `instance` is the IPC instance name
/// (`None` = the production pipes).
pub fn pipe_factories(instance: Option<String>) -> (ApiFactory, ApiFactory) {
    let safety_instance = instance.clone();
    (
        Box::new(move || main_client(instance.as_deref())),
        Box::new(move || safety_client(safety_instance.as_deref())),
    )
}

/// A client that cannot exist (invalid instance name): every call returns
/// the construction error.
struct Unusable(ClientError);

impl Unusable {
    fn fail<T>(&self) -> ClientResult<T> {
        Err(self.0.clone())
    }
}

impl ControlApi for Unusable {
    fn overview(&mut self, _: Option<u64>) -> ClientResult<Option<Overview>> {
        self.fail()
    }
    fn select_wheel(&mut self, _: Option<DeviceId>) -> ClientResult<Overview> {
        self.fail()
    }
    fn profiles(&mut self, _: ConfigurationId) -> ClientResult<WheelProfileSet> {
        self.fail()
    }
    fn validate_profile(&mut self, _: &UpsertProfileRequest) -> ClientResult<ValidationReport> {
        self.fail()
    }
    fn upsert_profile(&mut self, _: &UpsertProfileRequest) -> ClientResult<GameProfileInfo> {
        self.fail()
    }
    fn delete_profile(&mut self, _: &DeleteProfileRequest) -> ClientResult<()> {
        self.fail()
    }
    fn set_wheel_default(&mut self, _: &SetWheelDefaultRequest) -> ClientResult<WheelProfileSet> {
        self.fail()
    }
    fn import_profiles(&mut self, _: &ImportRequest) -> ClientResult<ImportSummary> {
        self.fail()
    }
    fn remove_wheel_configuration(&mut self, _: ConfigurationId) -> ClientResult<()> {
        self.fail()
    }
    fn recent_applications(&mut self) -> ClientResult<Vec<RecentApplicationInfo>> {
        self.fail()
    }
    fn start_input_monitor(&mut self) -> ClientResult<()> {
        self.fail()
    }
    fn input_snapshot(&mut self, _: u64) -> ClientResult<Option<InputSnapshot>> {
        self.fail()
    }
    fn stop_input_monitor(&mut self) -> ClientResult<()> {
        self.fail()
    }
    fn diagnostics(&mut self) -> ClientResult<DiagnosticSnapshot> {
        self.fail()
    }
    fn diagnostic_events(
        &mut self,
        _: &DiagnosticPageRequest,
    ) -> ClientResult<DiagnosticEventPage> {
        self.fail()
    }
    fn telemetry(&mut self) -> ClientResult<BrokerTelemetryStatus> {
        self.fail()
    }
    fn runtime_settings(&mut self) -> ClientResult<RuntimeSettings> {
        self.fail()
    }
    fn set_runtime_settings(&mut self, _: &RuntimeSettings) -> ClientResult<()> {
        self.fail()
    }
    fn emergency_stop(&mut self) -> ClientResult<()> {
        self.fail()
    }
    fn reset_emergency_stop(&mut self) -> ClientResult<()> {
        self.fail()
    }
    fn set_force_test(&mut self, _: &ForceTestRequest) -> ClientResult<ForceTestLease> {
        self.fail()
    }
    fn broker_info(&mut self) -> ClientResult<BrokerInfo> {
        self.fail()
    }
    fn shutdown(&mut self, _: &str) -> ClientResult<()> {
        self.fail()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_instance_reports_its_error_on_every_call() {
        let mut api = main_client(Some("Not Valid"));
        assert!(matches!(api.overview(None), Err(ClientError::Protocol(_))));
        assert!(matches!(
            api.emergency_stop(),
            Err(ClientError::Protocol(_))
        ));
    }
}
