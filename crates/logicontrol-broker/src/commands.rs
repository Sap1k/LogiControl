// SPDX-License-Identifier: GPL-3.0-or-later

//! The client commands: one request (or two, for `settings` changes) through
//! [`ControlApi`], rendered as text or JSON.
//!
//! [`execute`] is pure over the API so that tests drive it with a fake; the
//! process entry point [`run`] connects a [`PipeControlClient`].

use crate::cli::{ClientArgs, Command, SettingsArgs, instance_env_error, resolve_instance};
use crate::exit::Exit;
use crate::format;
use logicontrol_client::{ClientError, ControlApi, PipeControlClient};
use logicontrol_common::{ConfigurationId, DeviceId, Severity};
use logicontrol_protocol::control::DiagnosticPageRequest;
use logicontrol_protocol::validate::{
    MAXIMUM_RANGE_DEGREES, MINIMUM_RANGE_DEGREES, validate_runtime_settings,
};
use logicontrol_protocol::{NOMINAL_MAX, RuntimeSettings};

/// A client command with its arguments, independent of clap.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Request {
    Status,
    Devices,
    /// `None` selects automatic mode.
    Select(Option<DeviceId>),
    Profiles(ConfigurationId),
    Settings(SettingsChange),
    Telemetry,
    Diagnostics {
        events: u32,
        min_severity: Option<Severity>,
    },
    EmergencyStop,
    ResetEmergencyStop {
        confirm: bool,
    },
    Info,
    Shutdown(String),
}

/// Requested setting changes (`None` keeps the current value).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SettingsChange {
    pub range: Option<i32>,
    pub master: Option<i32>,
    pub periodic: Option<i32>,
    pub spring: Option<i32>,
    pub damper: Option<i32>,
    pub friction: Option<i32>,
    pub boundary: Option<i32>,
    pub idle_autocenter: Option<i32>,
}

impl SettingsChange {
    fn from_args(args: &SettingsArgs) -> Self {
        Self {
            range: args.range,
            master: args.master,
            periodic: args.periodic,
            spring: args.spring,
            damper: args.damper,
            friction: args.friction,
            boundary: args.boundary,
            idle_autocenter: args.idle_autocenter,
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// `current` with the requested fields replaced.
    pub fn apply(&self, current: RuntimeSettings) -> RuntimeSettings {
        RuntimeSettings {
            range_degrees: self.range.unwrap_or(current.range_degrees),
            master_gain: self.master.unwrap_or(current.master_gain),
            periodic_gain: self.periodic.unwrap_or(current.periodic_gain),
            spring_gain: self.spring.unwrap_or(current.spring_gain),
            damper_gain: self.damper.unwrap_or(current.damper_gain),
            friction_gain: self.friction.unwrap_or(current.friction_gain),
            boundary_force: self.boundary.unwrap_or(current.boundary_force),
            idle_autocenter: self.idle_autocenter.unwrap_or(current.idle_autocenter),
        }
    }
}

/// What a command prints and how the process exits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Outcome {
    pub stdout: String,
    pub stderr: String,
    pub exit: Exit,
}

impl Outcome {
    fn ok(stdout: String) -> Self {
        Self {
            stdout,
            stderr: String::new(),
            exit: Exit::Ok,
        }
    }

    fn fail(stderr: String, exit: Exit) -> Self {
        Self {
            stdout: String::new(),
            stderr,
            exit,
        }
    }
}

/// Hint printed when no broker answers.
pub const NOT_RUNNING_HINT: &str = "hint: start the broker (run `LogiControl.Broker` or open \
LogiControl). If it runs under a test instance, pass the same --instance.";

/// Text explaining why `reset-emergency-stop` needs `--confirm`.
pub const RESET_NEEDS_CONFIRM: &str = "error: reset-emergency-stop needs --confirm.\n\
Emergency Stop keeps all force output off. Resetting it lets games drive the wheel \
again, so first make sure the wheel is clear and safe to move, then run \
`LogiControl.Broker reset-emergency-stop --confirm`.\n";

/// Renders a failed request: the broker's message, the offending field, and a hint.
pub fn error_text(error: &ClientError) -> String {
    let mut text = format!("error: {error}");
    if let ClientError::Broker {
        field: Some(field), ..
    } = error
        && !field.is_empty()
    {
        text.push_str(&format!(" (field: {field})"));
    }
    text.push_str(".\n");
    match error {
        ClientError::NotRunning => {
            text.push_str(NOT_RUNNING_HINT);
            text.push('\n');
        }
        ClientError::VersionMismatch { .. } => {
            text.push_str(
                "hint: the broker and this tool come from different LogiControl versions.\n",
            );
        }
        _ => {}
    }
    text
}

/// Splits a parsed client command into its request and shared options.
/// `None` for `serve`, `list` and `bench-runtime`.
pub fn request_of(command: &Command) -> Option<(Request, ClientArgs)> {
    Some(match command {
        Command::Status(client) => (Request::Status, client.clone()),
        Command::Devices(client) => (Request::Devices, client.clone()),
        Command::Select { target, client } => (Request::Select(*target), client.clone()),
        Command::Profiles { wheel, client } => (Request::Profiles(*wheel), client.clone()),
        Command::Settings(args) => (
            Request::Settings(SettingsChange::from_args(args)),
            args.client.clone(),
        ),
        Command::Telemetry(client) => (Request::Telemetry, client.clone()),
        Command::Diagnostics {
            events,
            min_severity,
            client,
        } => (
            Request::Diagnostics {
                events: *events,
                min_severity: min_severity.map(Severity::from),
            },
            client.clone(),
        ),
        Command::EmergencyStop(client) => (Request::EmergencyStop, client.clone()),
        Command::ResetEmergencyStop { confirm, client } => (
            Request::ResetEmergencyStop { confirm: *confirm },
            client.clone(),
        ),
        Command::Info(client) => (Request::Info, client.clone()),
        Command::Shutdown { reason, client } => (
            Request::Shutdown(
                reason
                    .clone()
                    .unwrap_or_else(|| "LogiControl.Broker shutdown".into()),
            ),
            client.clone(),
        ),
        Command::Serve(_) | Command::List { .. } | Command::BenchRuntime(_) => return None,
    })
}

/// Checks that need no broker. `Some` is the final outcome.
pub fn precheck(request: &Request) -> Option<Outcome> {
    match request {
        Request::ResetEmergencyStop { confirm: false } => {
            Some(Outcome::fail(RESET_NEEDS_CONFIRM.to_owned(), Exit::Usage))
        }
        _ => None,
    }
}

/// Runs `request` against `api`.
pub fn execute(api: &mut dyn ControlApi, request: &Request, json: bool) -> Outcome {
    if let Some(outcome) = precheck(request) {
        return outcome;
    }
    match perform(api, request, json) {
        Ok(outcome) => outcome,
        Err(error) => Outcome::fail(error_text(&error), Exit::from_client_error(&error)),
    }
}

fn overview(
    api: &mut dyn ControlApi,
) -> Result<logicontrol_protocol::control::Overview, ClientError> {
    api.overview(None)?
        .ok_or_else(|| ClientError::Protocol("the broker sent no overview".to_owned()))
}

fn perform(
    api: &mut dyn ControlApi,
    request: &Request,
    json: bool,
) -> Result<Outcome, ClientError> {
    let render = |text: String, json_text: String| Outcome::ok(if json { json_text } else { text });
    Ok(match request {
        Request::Status => {
            let overview = overview(api)?;
            render(format::overview_text(&overview), format::json(&overview))
        }
        Request::Devices => {
            let overview = overview(api)?;
            render(
                format::devices_text(&overview),
                format::json(&overview.wheels),
            )
        }
        Request::Select(device) => {
            let overview = api.select_wheel(*device)?;
            render(format::selected_text(&overview), format::json(&overview))
        }
        Request::Profiles(wheel) => {
            let set = api.profiles(*wheel)?;
            render(format::profiles_text(&set), format::json(&set))
        }
        Request::Settings(change) => {
            let current = api.runtime_settings()?;
            if change.is_empty() {
                render(
                    format::settings_text(&current),
                    format::settings_json(&current),
                )
            } else {
                let updated = change.apply(current);
                if validate_runtime_settings(&updated).is_err() {
                    return Ok(Outcome::fail(
                        format!(
                            "error: the resulting settings are out of range (gains 0..={NOMINAL_MAX}, \
                             range {MINIMUM_RANGE_DEGREES}..={MAXIMUM_RANGE_DEGREES} degrees).\n"
                        ),
                        Exit::Usage,
                    ));
                }
                api.set_runtime_settings(&updated)?;
                render(
                    format!(
                        "Live runtime settings applied (not saved to a profile):\n{}",
                        format::settings_text(&updated)
                    ),
                    format::settings_json(&updated),
                )
            }
        }
        Request::Telemetry => {
            let telemetry = api.telemetry()?;
            render(format::telemetry_text(&telemetry), format::json(&telemetry))
        }
        Request::Diagnostics {
            events,
            min_severity,
        } => {
            let page = api.diagnostic_events(&DiagnosticPageRequest {
                offset: 0,
                count: *events,
                min_severity: *min_severity,
            })?;
            render(format::diagnostics_text(&page), format::json(&page))
        }
        Request::EmergencyStop => {
            api.emergency_stop()?;
            render(
                "Emergency Stop is latched. All force output stays off until it is reset \
                 (`reset-emergency-stop --confirm` or the LogiControl window).\n"
                    .to_owned(),
                format::json(&serde_json::json!({ "emergencyStopLatched": true })),
            )
        }
        Request::ResetEmergencyStop { .. } => {
            api.reset_emergency_stop()?;
            render(
                "Emergency Stop was reset. Games can drive the wheel again.\n".to_owned(),
                format::json(&serde_json::json!({ "emergencyStopLatched": false })),
            )
        }
        Request::Info => {
            let info = api.broker_info()?;
            render(format::info_text(&info), format::json(&info))
        }
        Request::Shutdown(reason) => {
            api.shutdown(reason)?;
            render(
                "The broker accepted the shutdown request. It stops all force output and exits.\n"
                    .to_owned(),
                format::json(&serde_json::json!({ "shutdownRequested": true })),
            )
        }
    })
}

/// Process entry point for a client command.
pub fn run(request: Request, client: ClientArgs) -> Outcome {
    if let Some(outcome) = precheck(&request) {
        return outcome;
    }
    let instance = match resolve_instance(client.instance.as_ref()) {
        Ok(instance) => instance,
        Err(error) => {
            return Outcome::fail(
                format!("error: {}.\n", instance_env_error(&error)),
                Exit::Usage,
            );
        }
    };
    let mut api = match PipeControlClient::disconnected(instance.as_ref()) {
        Ok(api) => api,
        Err(error) => return Outcome::fail(error_text(&error), Exit::from_client_error(&error)),
    };
    execute(&mut api, &request, client.json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::tests::overview;
    use logicontrol_client::ClientResult;
    use logicontrol_protocol::control::*;
    use logicontrol_protocol::ipc::{ErrorKind, ResultCode};
    use std::collections::VecDeque;

    /// Records calls and answers from a script.
    #[derive(Default)]
    struct FakeApi {
        calls: Vec<String>,
        error: Option<ClientError>,
        settings: RuntimeSettings,
        set_to: Option<RuntimeSettings>,
        pages: VecDeque<DiagnosticPageRequest>,
    }

    impl FakeApi {
        fn fail_with(error: ClientError) -> Self {
            Self {
                error: Some(error),
                ..Self::default()
            }
        }

        fn call(&mut self, name: &str) -> ClientResult<()> {
            self.calls.push(name.to_owned());
            match &self.error {
                Some(error) => Err(error.clone()),
                None => Ok(()),
            }
        }
    }

    fn info() -> BrokerInfo {
        BrokerInfo {
            version: "0.3.0".into(),
            protocol_major: 2,
            protocol_minor: 0,
            pid: 7,
            executable_path: "b.exe".into(),
            profile_store_path: "p".into(),
            log_directory: "l".into(),
            build_id: String::new(),
            fake_hid: true,
            soft_stop_enabled: false,
        }
    }

    impl ControlApi for FakeApi {
        fn overview(&mut self, _: Option<u64>) -> ClientResult<Option<Overview>> {
            self.call("overview")?;
            Ok(Some(overview()))
        }
        fn select_wheel(&mut self, device: Option<DeviceId>) -> ClientResult<Overview> {
            match device {
                Some(device) => self.call(&format!("select {device}"))?,
                None => self.call("select auto")?,
            }
            let mut o = overview();
            o.pinned_device_id = device;
            Ok(o)
        }
        fn profiles(&mut self, wheel: ConfigurationId) -> ClientResult<WheelProfileSet> {
            self.call("profiles")?;
            Ok(WheelProfileSet {
                wheel_configuration_id: wheel,
                model: logicontrol_protocol::WheelModel::DrivingForceGT,
                wheel_display_name: "Driving Force GT".into(),
                default_settings: WheelTuningSettings::DEFAULT,
                profiles: Vec::new(),
            })
        }
        fn validate_profile(&mut self, _: &UpsertProfileRequest) -> ClientResult<ValidationReport> {
            unreachable!()
        }
        fn upsert_profile(&mut self, _: &UpsertProfileRequest) -> ClientResult<GameProfileInfo> {
            unreachable!()
        }
        fn delete_profile(&mut self, _: &DeleteProfileRequest) -> ClientResult<()> {
            unreachable!()
        }
        fn set_wheel_default(
            &mut self,
            _: &SetWheelDefaultRequest,
        ) -> ClientResult<WheelProfileSet> {
            unreachable!()
        }
        fn import_profiles(&mut self, _: &ImportRequest) -> ClientResult<ImportSummary> {
            unreachable!()
        }
        fn remove_wheel_configuration(&mut self, _: ConfigurationId) -> ClientResult<()> {
            unreachable!()
        }
        fn recent_applications(&mut self) -> ClientResult<Vec<RecentApplicationInfo>> {
            unreachable!()
        }
        fn start_input_monitor(&mut self) -> ClientResult<()> {
            unreachable!()
        }
        fn input_snapshot(&mut self, _: u64) -> ClientResult<Option<InputSnapshot>> {
            unreachable!()
        }
        fn stop_input_monitor(&mut self) -> ClientResult<()> {
            unreachable!()
        }
        fn diagnostics(&mut self) -> ClientResult<DiagnosticSnapshot> {
            unreachable!()
        }
        fn diagnostic_events(
            &mut self,
            request: &DiagnosticPageRequest,
        ) -> ClientResult<DiagnosticEventPage> {
            self.call("diagnostic_events")?;
            self.pages.push_back(*request);
            Ok(DiagnosticEventPage {
                offset: 0,
                total_count: 0,
                entries: Vec::new(),
            })
        }
        fn telemetry(&mut self) -> ClientResult<BrokerTelemetryStatus> {
            self.call("telemetry")?;
            Ok(BrokerTelemetryStatus {
                ticks: 9,
                ..Default::default()
            })
        }
        fn runtime_settings(&mut self) -> ClientResult<RuntimeSettings> {
            self.call("runtime_settings")?;
            Ok(self.settings)
        }
        fn set_runtime_settings(&mut self, settings: &RuntimeSettings) -> ClientResult<()> {
            self.call("set_runtime_settings")?;
            self.set_to = Some(*settings);
            Ok(())
        }
        fn emergency_stop(&mut self) -> ClientResult<()> {
            self.call("emergency_stop")
        }
        fn reset_emergency_stop(&mut self) -> ClientResult<()> {
            self.call("reset_emergency_stop")
        }
        fn set_force_test(&mut self, _: &ForceTestRequest) -> ClientResult<ForceTestLease> {
            unreachable!()
        }
        fn broker_info(&mut self) -> ClientResult<BrokerInfo> {
            self.call("broker_info")?;
            Ok(info())
        }
        fn shutdown(&mut self, reason: &str) -> ClientResult<()> {
            self.call(&format!("shutdown {reason}"))
        }
    }

    fn run_fake(request: Request, json: bool) -> (Outcome, FakeApi) {
        let mut api = FakeApi::default();
        let outcome = execute(&mut api, &request, json);
        (outcome, api)
    }

    #[test]
    fn every_request_succeeds_in_text_and_json() {
        let requests = [
            Request::Status,
            Request::Devices,
            Request::Select(DeviceId::new(1)),
            Request::Select(None),
            Request::Profiles(ConfigurationId(uuid::Uuid::nil())),
            Request::Settings(SettingsChange::default()),
            Request::Telemetry,
            Request::Diagnostics {
                events: 5,
                min_severity: None,
            },
            Request::EmergencyStop,
            Request::ResetEmergencyStop { confirm: true },
            Request::Info,
            Request::Shutdown("bye".into()),
        ];
        for request in requests {
            let (text, _) = run_fake(request.clone(), false);
            assert_eq!(text.exit, Exit::Ok, "{request:?}");
            assert!(
                !text.stdout.is_empty() && text.stderr.is_empty(),
                "{request:?}"
            );
            assert!(
                serde_json::from_str::<serde_json::Value>(&text.stdout).is_err(),
                "{request:?}: text output must not be JSON"
            );
            let (json, _) = run_fake(request.clone(), true);
            assert_eq!(json.exit, Exit::Ok);
            serde_json::from_str::<serde_json::Value>(&json.stdout)
                .unwrap_or_else(|e| panic!("{request:?}: {e}: {}", json.stdout));
        }
    }

    #[test]
    fn status_and_devices_render_the_overview() {
        let (outcome, api) = run_fake(Request::Status, false);
        assert!(
            outcome
                .stdout
                .contains("Driving Force GT, attached and ready")
        );
        assert_eq!(api.calls, ["overview"]);
        let (outcome, _) = run_fake(Request::Devices, true);
        let value: serde_json::Value = serde_json::from_str(&outcome.stdout).unwrap();
        assert_eq!(value[0]["displayName"], "Driving Force GT");
        assert_eq!(value[0]["isReady"], true);
    }

    #[test]
    fn select_and_shutdown_pass_their_arguments() {
        let (outcome, api) = run_fake(Request::Select(DeviceId::new(3)), false);
        assert_eq!(api.calls, ["select 3"]);
        assert_eq!(outcome.stdout, "Selected wheel 1 (Driving Force GT).\n");
        let (outcome, api) = run_fake(Request::Select(None), false);
        assert_eq!(api.calls, ["select auto"]);
        assert_eq!(outcome.stdout, "Automatic wheel selection is on.\n");
        let (_, api) = run_fake(Request::Shutdown("maintenance".into()), false);
        assert_eq!(api.calls, ["shutdown maintenance"]);
    }

    #[test]
    fn settings_get_and_merge_then_set() {
        let (outcome, api) = run_fake(Request::Settings(SettingsChange::default()), false);
        assert_eq!(api.calls, ["runtime_settings"]);
        assert!(outcome.stdout.contains("Range:           900 degrees"));

        let change = SettingsChange {
            range: Some(540),
            master: Some(5_000),
            ..SettingsChange::default()
        };
        let (outcome, api) = run_fake(Request::Settings(change), true);
        assert_eq!(api.calls, ["runtime_settings", "set_runtime_settings"]);
        let expected = RuntimeSettings {
            range_degrees: 540,
            master_gain: 5_000,
            ..RuntimeSettings::DEFAULT
        };
        assert_eq!(api.set_to, Some(expected));
        let value: serde_json::Value = serde_json::from_str(&outcome.stdout).unwrap();
        assert_eq!(value["rangeDegrees"], 540);
        assert_eq!(value["masterGain"], 5_000);
        assert_eq!(value["springGain"], 10_000);
    }

    #[test]
    fn settings_out_of_range_are_refused_locally() {
        let change = SettingsChange {
            range: Some(10),
            ..SettingsChange::default()
        };
        let (outcome, api) = run_fake(Request::Settings(change), false);
        assert_eq!(outcome.exit, Exit::Usage);
        assert_eq!(api.calls, ["runtime_settings"], "nothing was set");
    }

    #[test]
    fn diagnostics_requests_one_page() {
        let (_, api) = run_fake(
            Request::Diagnostics {
                events: 17,
                min_severity: Some(Severity::Warning),
            },
            false,
        );
        assert_eq!(
            api.pages.front(),
            Some(&DiagnosticPageRequest {
                offset: 0,
                count: 17,
                min_severity: Some(Severity::Warning)
            })
        );
    }

    #[test]
    fn reset_without_confirm_is_refused_before_connecting() {
        let (outcome, api) = run_fake(Request::ResetEmergencyStop { confirm: false }, false);
        assert_eq!(outcome.exit, Exit::Usage);
        assert!(outcome.stderr.contains("--confirm"));
        assert!(outcome.stderr.contains("safe"));
        assert!(api.calls.is_empty());
        let outcome = run(
            Request::ResetEmergencyStop { confirm: false },
            ClientArgs::default(),
        );
        assert_eq!(outcome.exit, Exit::Usage, "no pipe is touched");
    }

    #[test]
    fn not_running_prints_the_hint() {
        let mut api = FakeApi::fail_with(ClientError::NotRunning);
        let outcome = execute(&mut api, &Request::Status, false);
        assert_eq!(outcome.exit, Exit::NotRunning);
        assert!(outcome.stdout.is_empty());
        assert!(
            outcome
                .stderr
                .starts_with("error: the LogiControl broker is not running.\n")
        );
        assert!(outcome.stderr.contains(NOT_RUNNING_HINT));
    }

    #[test]
    fn broker_errors_show_message_and_field() {
        let mut api = FakeApi::fail_with(ClientError::Broker {
            code: ResultCode::InvalidArgument,
            kind: ErrorKind::RangeUnsupported,
            field: Some("rangeDegrees".into()),
            message: "the Driving Force Pro supports only 200 and 900 degrees".into(),
        });
        let outcome = execute(
            &mut api,
            &Request::Settings(SettingsChange {
                range: Some(540),
                ..Default::default()
            }),
            true,
        );
        assert_eq!(outcome.exit, Exit::RequestFailed);
        assert_eq!(
            outcome.stderr,
            "error: the Driving Force Pro supports only 200 and 900 degrees (field: rangeDegrees).\n"
        );
        let mut api = FakeApi::fail_with(ClientError::Timeout);
        let outcome = execute(&mut api, &Request::EmergencyStop, false);
        assert_eq!(outcome.exit, Exit::RequestFailed);
        assert!(outcome.stderr.contains("did not answer in time"));
    }

    #[test]
    fn client_commands_map_from_the_command_line() {
        let cli =
            crate::cli::parse_from(["x", "select", "auto", "--json", "--instance", "a-1"]).unwrap();
        let (request, client) = request_of(cli.command.as_ref().unwrap()).unwrap();
        assert_eq!(request, Request::Select(None));
        assert!(client.json);
        assert_eq!(client.instance.unwrap().as_str(), "a-1");
        let cli = crate::cli::parse_from(["x", "shutdown"]).unwrap();
        let (request, _) = request_of(cli.command.as_ref().unwrap()).unwrap();
        assert_eq!(
            request,
            Request::Shutdown("LogiControl.Broker shutdown".into())
        );
        let cli = crate::cli::parse_from(["x", "list"]).unwrap();
        assert!(request_of(cli.command.as_ref().unwrap()).is_none());
    }
}
