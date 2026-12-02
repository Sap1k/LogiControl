// SPDX-License-Identifier: GPL-3.0-or-later

//! The client commands: one request (or two, for `settings` changes) through
//! [`ControlApi`], rendered as text or JSON.
//!
//! The commands are executed straight from clap's parsed [`Command`].
//! [`execute`] is pure over the API so that tests drive it with a fake; the
//! process entry point [`run`] connects a [`PipeControlClient`].

use crate::cli::{ClientArgs, Command, SettingsArgs, instance_env_error, resolve_instance};
use crate::exit::Exit;
use crate::format;
use logicontrol_client::{ClientError, ControlApi, PipeControlClient};
use logicontrol_common::Severity;
use logicontrol_protocol::control::DiagnosticPageRequest;
use logicontrol_protocol::validate::{
    MAXIMUM_RANGE_DEGREES, MINIMUM_RANGE_DEGREES, validate_runtime_settings,
};
use logicontrol_protocol::{NOMINAL_MAX, RuntimeSettings};

/// The reason `shutdown` sends when `--reason` is not given.
const DEFAULT_SHUTDOWN_REASON: &str = "LogiControl.Broker shutdown";

/// The options shared by the client commands; `None` for `serve`, `list`
/// and `bench-runtime`, which do not talk to a broker.
pub fn client_args(command: &Command) -> Option<&ClientArgs> {
    match command {
        Command::Status(client)
        | Command::Devices(client)
        | Command::Telemetry(client)
        | Command::EmergencyStop(client)
        | Command::Info(client)
        | Command::Select { client, .. }
        | Command::Profiles { client, .. }
        | Command::Diagnostics { client, .. }
        | Command::ResetEmergencyStop { client, .. }
        | Command::Shutdown { client, .. } => Some(client),
        Command::Settings(args) => Some(&args.client),
        Command::Serve(_) | Command::List { .. } | Command::BenchRuntime(_) => None,
    }
}

/// Whether `settings` was given no value to change (it then only shows them).
fn changes_nothing(args: &SettingsArgs) -> bool {
    [
        args.range,
        args.master,
        args.periodic,
        args.spring,
        args.damper,
        args.friction,
        args.boundary,
        args.idle_autocenter,
    ]
    .iter()
    .all(Option::is_none)
}

/// `current` with the values given to `settings` replaced.
fn apply(args: &SettingsArgs, current: RuntimeSettings) -> RuntimeSettings {
    RuntimeSettings {
        range_degrees: args.range.unwrap_or(current.range_degrees),
        master_gain: args.master.unwrap_or(current.master_gain),
        periodic_gain: args.periodic.unwrap_or(current.periodic_gain),
        spring_gain: args.spring.unwrap_or(current.spring_gain),
        damper_gain: args.damper.unwrap_or(current.damper_gain),
        friction_gain: args.friction.unwrap_or(current.friction_gain),
        boundary_force: args.boundary.unwrap_or(current.boundary_force),
        idle_autocenter: args.idle_autocenter.unwrap_or(current.idle_autocenter),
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

/// Checks that need no broker. `Some` is the final outcome.
pub fn precheck(command: &Command) -> Option<Outcome> {
    match command {
        Command::ResetEmergencyStop { confirm: false, .. } => {
            Some(Outcome::fail(RESET_NEEDS_CONFIRM.to_owned(), Exit::Usage))
        }
        _ => None,
    }
}

/// Runs the client `command` against `api`, printing JSON when `json`.
pub fn execute(api: &mut dyn ControlApi, command: &Command, json: bool) -> Outcome {
    if let Some(outcome) = precheck(command) {
        return outcome;
    }
    match perform(api, command, json) {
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
    command: &Command,
    json: bool,
) -> Result<Outcome, ClientError> {
    let render = |text: String, json_text: String| Outcome::ok(if json { json_text } else { text });
    Ok(match command {
        Command::Status(_) => {
            let overview = overview(api)?;
            render(format::overview_text(&overview), format::json(&overview))
        }
        Command::Devices(_) => {
            let overview = overview(api)?;
            render(
                format::devices_text(&overview),
                format::json(&overview.wheels),
            )
        }
        Command::Select { target, .. } => {
            let overview = api.select_wheel(*target)?;
            render(format::selected_text(&overview), format::json(&overview))
        }
        Command::Profiles { wheel, .. } => {
            let set = api.profiles(*wheel)?;
            render(format::profiles_text(&set), format::json(&set))
        }
        Command::Settings(args) => {
            let current = api.runtime_settings()?;
            if changes_nothing(args) {
                render(
                    format::settings_text(&current),
                    format::settings_json(&current),
                )
            } else {
                let updated = apply(args, current);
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
        Command::Telemetry(_) => {
            let telemetry = api.telemetry()?;
            render(format::telemetry_text(&telemetry), format::json(&telemetry))
        }
        Command::Diagnostics {
            events,
            min_severity,
            ..
        } => {
            let page = api.diagnostic_events(&DiagnosticPageRequest {
                offset: 0,
                count: *events,
                min_severity: min_severity.map(Severity::from),
            })?;
            render(format::diagnostics_text(&page), format::json(&page))
        }
        Command::EmergencyStop(_) => {
            api.emergency_stop()?;
            render(
                "Emergency Stop is latched. All force output stays off until it is reset \
                 (`reset-emergency-stop --confirm` or the LogiControl window).\n"
                    .to_owned(),
                format::json(&serde_json::json!({ "emergencyStopLatched": true })),
            )
        }
        Command::ResetEmergencyStop { .. } => {
            api.reset_emergency_stop()?;
            render(
                "Emergency Stop was reset. Games can drive the wheel again.\n".to_owned(),
                format::json(&serde_json::json!({ "emergencyStopLatched": false })),
            )
        }
        Command::Info(_) => {
            let info = api.broker_info()?;
            render(format::info_text(&info), format::json(&info))
        }
        Command::Shutdown { reason, .. } => {
            api.shutdown(reason.as_deref().unwrap_or(DEFAULT_SHUTDOWN_REASON))?;
            render(
                "The broker accepted the shutdown request. It stops all force output and exits.\n"
                    .to_owned(),
                format::json(&serde_json::json!({ "shutdownRequested": true })),
            )
        }
        // Not client commands (see `client_args`); `main` never sends them here.
        Command::Serve(_) | Command::List { .. } | Command::BenchRuntime(_) => {
            Outcome::fail("error: not a client command.\n".to_owned(), Exit::Usage)
        }
    })
}

/// Process entry point for a client `command` with its shared options.
pub fn run(command: &Command, client: &ClientArgs) -> Outcome {
    if let Some(outcome) = precheck(command) {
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
    execute(&mut api, command, client.json)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::SettingsArgs;
    use crate::format::tests::overview;
    use logicontrol_client::ClientResult;
    use logicontrol_common::{ConfigurationId, DeviceId};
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

    /// The command `args` parse to (program name and `--json` not included).
    fn command(args: &[&str]) -> Command {
        crate::cli::parse_from(std::iter::once("LogiControl.Broker").chain(args.iter().copied()))
            .unwrap()
            .command
            .unwrap()
    }

    fn settings(args: SettingsArgs) -> Command {
        Command::Settings(args)
    }

    fn run_fake(command: Command, json: bool) -> (Outcome, FakeApi) {
        let mut api = FakeApi::default();
        let outcome = execute(&mut api, &command, json);
        (outcome, api)
    }

    #[test]
    fn every_request_succeeds_in_text_and_json() {
        let commands = [
            vec!["status"],
            vec!["devices"],
            vec!["select", "1"],
            vec!["select", "auto"],
            vec!["profiles", "00000000-0000-0000-0000-000000000000"],
            vec!["settings"],
            vec!["telemetry"],
            vec!["diagnostics", "--events", "5"],
            vec!["emergency-stop"],
            vec!["reset-emergency-stop", "--confirm"],
            vec!["info"],
            vec!["shutdown", "--reason", "bye"],
        ];
        for args in commands {
            let (text, _) = run_fake(command(&args), false);
            assert_eq!(text.exit, Exit::Ok, "{args:?}");
            assert!(
                !text.stdout.is_empty() && text.stderr.is_empty(),
                "{args:?}"
            );
            assert!(
                serde_json::from_str::<serde_json::Value>(&text.stdout).is_err(),
                "{args:?}: text output must not be JSON"
            );
            let (json, _) = run_fake(command(&args), true);
            assert_eq!(json.exit, Exit::Ok);
            serde_json::from_str::<serde_json::Value>(&json.stdout)
                .unwrap_or_else(|e| panic!("{args:?}: {e}: {}", json.stdout));
        }
    }

    #[test]
    fn status_and_devices_render_the_overview() {
        let (outcome, api) = run_fake(command(&["status"]), false);
        assert!(
            outcome
                .stdout
                .contains("Driving Force GT, attached and ready")
        );
        assert_eq!(api.calls, ["overview"]);
        let (outcome, _) = run_fake(command(&["devices"]), true);
        let value: serde_json::Value = serde_json::from_str(&outcome.stdout).unwrap();
        assert_eq!(value[0]["displayName"], "Driving Force GT");
        assert_eq!(value[0]["isReady"], true);
    }

    #[test]
    fn select_and_shutdown_pass_their_arguments() {
        let (outcome, api) = run_fake(command(&["select", "3"]), false);
        assert_eq!(api.calls, ["select 3"]);
        assert_eq!(outcome.stdout, "Selected wheel 1 (Driving Force GT).\n");
        let (outcome, api) = run_fake(command(&["select", "auto"]), false);
        assert_eq!(api.calls, ["select auto"]);
        assert_eq!(outcome.stdout, "Automatic wheel selection is on.\n");
        let (_, api) = run_fake(command(&["shutdown", "--reason", "maintenance"]), false);
        assert_eq!(api.calls, ["shutdown maintenance"]);
    }

    #[test]
    fn settings_get_and_merge_then_set() {
        let (outcome, api) = run_fake(command(&["settings"]), false);
        assert_eq!(api.calls, ["runtime_settings"]);
        assert!(outcome.stdout.contains("Range:           900 degrees"));

        let (outcome, api) = run_fake(
            command(&["settings", "--range", "540", "--master", "5000"]),
            true,
        );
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
        // Built directly: the command line already refuses a 10-degree range.
        let out_of_range = settings(SettingsArgs {
            range: Some(10),
            ..SettingsArgs::default()
        });
        let (outcome, api) = run_fake(out_of_range, false);
        assert_eq!(outcome.exit, Exit::Usage);
        assert_eq!(
            outcome.stderr,
            "error: the resulting settings are out of range (gains 0..=10000, \
             range 40..=900 degrees).\n"
        );
        assert_eq!(api.calls, ["runtime_settings"], "nothing was set");
    }

    #[test]
    fn diagnostics_requests_one_page() {
        let (_, api) = run_fake(
            command(&["diagnostics", "--events", "17", "--min-severity", "warning"]),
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
        let (outcome, api) = run_fake(command(&["reset-emergency-stop"]), false);
        assert_eq!(outcome.exit, Exit::Usage);
        assert!(outcome.stderr.contains("--confirm"));
        assert!(outcome.stderr.contains("safe"));
        assert!(api.calls.is_empty());
        let outcome = run(&command(&["reset-emergency-stop"]), &ClientArgs::default());
        assert_eq!(outcome.exit, Exit::Usage, "no pipe is touched");
    }

    #[test]
    fn not_running_prints_the_hint() {
        let mut api = FakeApi::fail_with(ClientError::NotRunning);
        let outcome = execute(&mut api, &command(&["status"]), false);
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
        let outcome = execute(&mut api, &command(&["settings", "--range", "540"]), true);
        assert_eq!(outcome.exit, Exit::RequestFailed);
        assert_eq!(
            outcome.stderr,
            "error: the Driving Force Pro supports only 200 and 900 degrees (field: rangeDegrees).\n"
        );
        let mut api = FakeApi::fail_with(ClientError::Timeout);
        let outcome = execute(&mut api, &command(&["emergency-stop"]), false);
        assert_eq!(outcome.exit, Exit::RequestFailed);
        assert!(outcome.stderr.contains("did not answer in time"));
    }

    #[test]
    fn client_commands_map_from_the_command_line() {
        let select = command(&["select", "auto", "--json", "--instance", "a-1"]);
        let client = client_args(&select).unwrap();
        assert!(client.json);
        assert_eq!(client.instance.as_ref().unwrap().as_str(), "a-1");
        let (_, api) = run_fake(select, false);
        assert_eq!(api.calls, ["select auto"]);
        let (_, api) = run_fake(command(&["shutdown"]), false);
        assert_eq!(api.calls, ["shutdown LogiControl.Broker shutdown"]);
        let settings = command(&["settings", "--json"]);
        assert!(client_args(&settings).unwrap().json);
        assert!(client_args(&command(&["list"])).is_none());
        assert!(client_args(&command(&["serve"])).is_none());
    }
}
