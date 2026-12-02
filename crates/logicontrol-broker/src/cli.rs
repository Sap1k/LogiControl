// SPDX-License-Identifier: GPL-3.0-or-later

//! The command-line model (clap derive) and the checks that belong to parsing.

use crate::exit::HELP_TEXT;
use crate::version;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use logicontrol_common::{ConfigurationId, DeviceId, Severity};
use logicontrol_ipc::{INSTANCE_ENV_VAR, InstanceName, NameError};
use logicontrol_protocol::validate::{MAXIMUM_RANGE_DEGREES, MINIMUM_RANGE_DEGREES};
use std::ffi::OsString;
use std::path::PathBuf;

/// Largest `--reason` accepted by `shutdown`, in bytes.
pub const MAX_SHUTDOWN_REASON_BYTES: usize = 256;
/// `diagnostics --events` bounds (the control protocol allows 1..=256 per page).
pub const MAX_DIAGNOSTIC_EVENTS: u32 = 256;
/// `bench-runtime --seconds` upper bound.
pub const MAX_BENCH_SECONDS: u64 = 3_600;
/// `bench-runtime --runs` upper bound.
pub const MAX_BENCH_RUNS: u32 = 100;

const ABOUT: &str = "LogiControl broker: the per-user process that owns force-feedback output \
for classic Logitech wheels.";

const LONG_ABOUT: &str = "LogiControl broker: the per-user process that owns force-feedback \
output for classic Logitech wheels.\n\nWith no command (or `serve`) it runs the broker. The other \
commands talk to a running broker over its control pipe, except `list` (read-only HID \
enumeration) and `bench-runtime` (timing benchmark, no HID).";

/// The parsed command line.
#[derive(Parser, Debug)]
#[command(
    name = "logicontrol-broker",
    bin_name = "LogiControl.Broker",
    display_name = "LogiControl Broker",
    about = ABOUT,
    long_about = LONG_ABOUT,
    after_help = HELP_TEXT,
    args_conflicts_with_subcommands = true,
    subcommand_value_name = "COMMAND"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
    /// Options for the default `serve` command.
    #[command(flatten)]
    pub serve: ServeArgs,
}

/// Every command.
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Run the broker (the default when no command is given).
    Serve(ServeArgs),
    /// Show the broker's overview: wheel, safety state and sessions.
    Status(ClientArgs),
    /// List connected and saved wheels with state, selection and identity.
    Devices(ClientArgs),
    /// Select a wheel by device ID, or `auto` for automatic selection.
    Select {
        /// A device ID from `devices`, or `auto`.
        // `None` is `auto`. Fully qualified so that clap does not treat the
        // argument as optional.
        #[arg(value_name = "DEVICE-ID|auto", value_parser = parse_select_target)]
        target: ::std::option::Option<DeviceId>,
        #[command(flatten)]
        client: ClientArgs,
    },
    /// List the game profiles of a saved wheel.
    Profiles {
        /// The wheel's configuration ID (from `devices`).
        #[arg(value_name = "WHEEL", value_parser = parse_configuration_id)]
        wheel: ConfigurationId,
        #[command(flatten)]
        client: ClientArgs,
    },
    /// Show the live runtime settings, or change them (not saved to a profile).
    Settings(SettingsArgs),
    /// Show the effect runtime and HID output counters.
    Telemetry(ClientArgs),
    /// Show recent diagnostic events, newest first.
    Diagnostics {
        /// How many events to show.
        #[arg(long, value_name = "N", default_value_t = 20,
              value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_DIAGNOSTIC_EVENTS)))]
        events: u32,
        /// Show only events of at least this severity.
        #[arg(long, value_name = "S", value_enum)]
        min_severity: Option<SeverityArg>,
        #[command(flatten)]
        client: ClientArgs,
    },
    /// Latch Emergency Stop: all force output stops until it is reset.
    EmergencyStop(ClientArgs),
    /// Clear the Emergency Stop latch (requires --confirm).
    ResetEmergencyStop {
        /// Confirm that the wheel is safe to receive force again.
        #[arg(long)]
        confirm: bool,
        #[command(flatten)]
        client: ClientArgs,
    },
    /// Show the broker's version, process and file locations.
    Info(ClientArgs),
    /// Ask the broker to stop all force output and exit.
    Shutdown {
        /// Reason recorded in the broker's diagnostics.
        #[arg(long, value_name = "TEXT", value_parser = parse_reason)]
        reason: Option<String>,
        #[command(flatten)]
        client: ClientArgs,
    },
    /// List Logitech HID joysticks without a broker (read-only; opens nothing for output).
    List {
        /// Print JSON instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Measure 500 Hz runtime timing with 16 effects and a discarding output (no HID).
    BenchRuntime(BenchArgs),
}

/// Options of `serve`.
#[derive(Args, Debug, Default, Clone)]
pub struct ServeArgs {
    /// Use the synthetic Driving Force GT instead of real HID devices.
    #[arg(long)]
    pub fake_hid: bool,
    /// IPC instance name, [a-z0-9-]{1,32} (tests). Default: LOGICONTROL_IPC_INSTANCE, else
    /// the production pipes.
    #[arg(long, value_name = "NAME", value_parser = parse_instance)]
    pub instance: Option<InstanceName>,
    /// Data directory for profiles and logs. Default: %LOCALAPPDATA%\LogiControl.
    #[arg(long, value_name = "PATH")]
    pub data_dir: Option<PathBuf>,
    /// Enable the experimental soft stop (also LOGICONTROL_ENABLE_SOFT_STOP=1).
    #[arg(long)]
    pub enable_soft_stop: bool,
    /// Mirror every diagnostic event to stderr (default: warnings and errors only).
    #[arg(long, short = 'v')]
    pub verbose: bool,
}

/// Options shared by the client commands.
#[derive(Args, Debug, Default, Clone)]
pub struct ClientArgs {
    /// IPC instance name. Default: LOGICONTROL_IPC_INSTANCE, else the production pipes.
    #[arg(long, value_name = "NAME", value_parser = parse_instance)]
    pub instance: Option<InstanceName>,
    /// Print the broker's records as JSON.
    #[arg(long)]
    pub json: bool,
}

/// Options of `settings`. Gains are `0..=10000`; the range is in degrees.
#[derive(Args, Debug, Default, Clone)]
pub struct SettingsArgs {
    /// Steering range in degrees.
    #[arg(long, value_name = "DEGREES", value_parser = range_parser())]
    pub range: Option<i32>,
    /// Master gain.
    #[arg(long, value_name = "N", value_parser = gain_parser())]
    pub master: Option<i32>,
    /// Periodic effects gain.
    #[arg(long, value_name = "N", value_parser = gain_parser())]
    pub periodic: Option<i32>,
    /// Spring gain.
    #[arg(long, value_name = "N", value_parser = gain_parser())]
    pub spring: Option<i32>,
    /// Damper gain.
    #[arg(long, value_name = "N", value_parser = gain_parser())]
    pub damper: Option<i32>,
    /// Friction gain.
    #[arg(long, value_name = "N", value_parser = gain_parser())]
    pub friction: Option<i32>,
    /// Soft-stop boundary force (only used with --enable-soft-stop).
    #[arg(long, value_name = "N", value_parser = gain_parser())]
    pub boundary: Option<i32>,
    /// Idle autocenter strength.
    #[arg(long, value_name = "N", value_parser = gain_parser())]
    pub idle_autocenter: Option<i32>,
    #[command(flatten)]
    pub client: ClientArgs,
}

/// Options of `bench-runtime`.
#[derive(Args, Debug, Clone)]
pub struct BenchArgs {
    /// Measured seconds per run.
    #[arg(long, value_name = "N", default_value_t = 60,
          value_parser = clap::value_parser!(u64).range(1..=MAX_BENCH_SECONDS))]
    pub seconds: u64,
    /// Number of runs.
    #[arg(long, value_name = "N", default_value_t = 10,
          value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_BENCH_RUNS)))]
    pub runs: u32,
    /// Add CPU load on half of the logical processors while measuring.
    #[arg(long)]
    pub stress: bool,
    /// Print JSON instead of text.
    #[arg(long)]
    pub json: bool,
}

/// `--min-severity` values.
#[derive(Copy, Clone, Eq, PartialEq, Debug, ValueEnum)]
pub enum SeverityArg {
    Trace,
    Info,
    Warning,
    Error,
}

impl From<SeverityArg> for Severity {
    fn from(value: SeverityArg) -> Self {
        match value {
            SeverityArg::Trace => Severity::Trace,
            SeverityArg::Info => Severity::Info,
            SeverityArg::Warning => Severity::Warning,
            SeverityArg::Error => Severity::Error,
        }
    }
}

fn gain_parser() -> clap::builder::RangedI64ValueParser<i32> {
    clap::value_parser!(i32).range(0..=10_000)
}

fn range_parser() -> clap::builder::RangedI64ValueParser<i32> {
    clap::value_parser!(i32)
        .range(i64::from(MINIMUM_RANGE_DEGREES)..=i64::from(MAXIMUM_RANGE_DEGREES))
}

fn parse_instance(value: &str) -> Result<InstanceName, String> {
    InstanceName::new(value).map_err(|error| error.to_string())
}

fn parse_select_target(value: &str) -> Result<Option<DeviceId>, String> {
    if value.eq_ignore_ascii_case("auto") {
        return Ok(None);
    }
    match value.parse::<u64>().ok().and_then(DeviceId::new) {
        Some(id) => Ok(Some(id)),
        None => Err("expected a positive device ID or `auto`".to_owned()),
    }
}

fn parse_configuration_id(value: &str) -> Result<ConfigurationId, String> {
    uuid::Uuid::parse_str(value)
        .map(ConfigurationId)
        .map_err(|_| "expected a wheel configuration ID (a UUID, see `devices`)".to_owned())
}

fn parse_reason(value: &str) -> Result<String, String> {
    if value.len() > MAX_SHUTDOWN_REASON_BYTES {
        Err(format!(
            "the reason is longer than {MAX_SHUTDOWN_REASON_BYTES} bytes"
        ))
    } else {
        Ok(value.to_owned())
    }
}

/// The clap command with the runtime version string attached.
pub fn command() -> clap::Command {
    Cli::command()
        .version(version::version_string())
        .mut_subcommands(|sub| sub.after_help(HELP_TEXT))
}

/// Parses `args` (including the program name).
pub fn parse_from<I, T>(args: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let mut command = command();
    let matches = command.try_get_matches_from_mut(args)?;
    Cli::from_arg_matches(&matches).map_err(|error| error.format(&mut command))
}

/// The IPC instance: the explicit option, else [`INSTANCE_ENV_VAR`] (validated,
/// never a silent fallback to production), else `None` (production).
pub fn resolve_instance(
    explicit: Option<&InstanceName>,
) -> Result<Option<InstanceName>, NameError> {
    match explicit {
        Some(instance) => Ok(Some(instance.clone())),
        None => InstanceName::from_env(),
    }
}

/// Text for an invalid [`INSTANCE_ENV_VAR`].
pub fn instance_env_error(error: &NameError) -> String {
    format!("{INSTANCE_ENV_VAR} is invalid: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        parse_from(std::iter::once("LogiControl.Broker").chain(args.iter().copied()))
    }

    fn command_of(args: &[&str]) -> Command {
        parse(args).unwrap().command.unwrap()
    }

    fn usage_error(args: &[&str]) -> ErrorKind {
        parse(args).unwrap_err().kind()
    }

    #[test]
    fn no_command_is_serve_with_top_level_options() {
        let cli = parse(&[]).unwrap();
        assert!(cli.command.is_none());
        assert!(!cli.serve.fake_hid);

        let cli = parse(&[
            "--fake-hid",
            "--instance",
            "t-1",
            "--data-dir",
            "C:\\x",
            "--enable-soft-stop",
            "--verbose",
        ])
        .unwrap();
        assert!(cli.command.is_none());
        assert!(cli.serve.fake_hid && cli.serve.enable_soft_stop && cli.serve.verbose);
        assert_eq!(cli.serve.instance.unwrap().as_str(), "t-1");
        assert_eq!(cli.serve.data_dir.unwrap(), PathBuf::from("C:\\x"));
    }

    #[test]
    fn serve_subcommand_takes_the_same_options() {
        let Command::Serve(args) = command_of(&["serve", "--fake-hid", "-v"]) else {
            panic!("not serve");
        };
        assert!(args.fake_hid && args.verbose);
        assert_eq!(
            usage_error(&["--fake-hid", "status"]),
            ErrorKind::ArgumentConflict
        );
    }

    #[test]
    fn invalid_instances_are_usage_errors() {
        for bad in [
            "UPPER",
            "with space",
            "",
            "0123456789abcdefghijklmnopqrstuvw",
        ] {
            assert_eq!(
                usage_error(&["status", "--instance", bad]),
                ErrorKind::ValueValidation,
                "{bad:?}"
            );
        }
        assert_eq!(
            usage_error(&["--instance", "Bad"]),
            ErrorKind::ValueValidation
        );
    }

    #[test]
    fn client_commands_parse_instance_and_json() {
        for name in ["status", "devices", "telemetry", "emergency-stop", "info"] {
            let command = command_of(&[name, "--instance", "abc", "--json"]);
            let client = match command {
                Command::Status(c)
                | Command::Devices(c)
                | Command::Telemetry(c)
                | Command::EmergencyStop(c)
                | Command::Info(c) => c,
                other => panic!("{name}: {other:?}"),
            };
            assert!(client.json, "{name}");
            assert_eq!(client.instance.unwrap().as_str(), "abc");
        }
        let Command::Status(client) = command_of(&["status"]) else {
            panic!()
        };
        assert!(!client.json && client.instance.is_none());
    }

    #[test]
    fn select_accepts_auto_and_positive_ids() {
        let Command::Select { target, .. } = command_of(&["select", "auto"]) else {
            panic!()
        };
        assert_eq!(target, None);
        let Command::Select { target, .. } = command_of(&["select", "AUTO"]) else {
            panic!()
        };
        assert_eq!(target, None);
        let Command::Select { target, .. } = command_of(&["select", "42", "--json"]) else {
            panic!()
        };
        assert_eq!(target, DeviceId::new(42));
        for bad in ["0", "x", "1.5"] {
            assert_eq!(
                usage_error(&["select", bad]),
                ErrorKind::ValueValidation,
                "{bad}"
            );
        }
        // A leading dash reads as an (unknown) option.
        assert_eq!(usage_error(&["select", "-1"]), ErrorKind::UnknownArgument);
        assert_eq!(usage_error(&["select"]), ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn profiles_needs_a_configuration_uuid() {
        let id = "4322029f-bbeb-48df-9757-9cb1d9bfd0ad";
        let Command::Profiles { wheel, .. } = command_of(&["profiles", id]) else {
            panic!()
        };
        assert_eq!(wheel.to_string(), id);
        assert_eq!(
            usage_error(&["profiles", "dfgt"]),
            ErrorKind::ValueValidation
        );
        assert_eq!(
            usage_error(&["profiles"]),
            ErrorKind::MissingRequiredArgument
        );
    }

    #[test]
    fn settings_values_are_bounded() {
        let Command::Settings(args) = command_of(&["settings"]) else {
            panic!()
        };
        assert!(args.range.is_none() && args.master.is_none());
        let Command::Settings(args) = command_of(&[
            "settings",
            "--range",
            "540",
            "--master",
            "0",
            "--periodic",
            "10000",
            "--spring",
            "1",
            "--damper",
            "2",
            "--friction",
            "3",
            "--boundary",
            "4",
            "--idle-autocenter",
            "5",
        ]) else {
            panic!()
        };
        assert_eq!(
            (
                args.range,
                args.master,
                args.periodic,
                args.spring,
                args.damper,
                args.friction,
                args.boundary,
                args.idle_autocenter
            ),
            (
                Some(540),
                Some(0),
                Some(10_000),
                Some(1),
                Some(2),
                Some(3),
                Some(4),
                Some(5)
            )
        );
        for (flag, value) in [
            ("--master", "10001"),
            ("--spring", "x"),
            ("--range", "39"),
            ("--range", "901"),
        ] {
            assert_eq!(
                usage_error(&["settings", flag, value]),
                ErrorKind::ValueValidation,
                "{flag} {value}"
            );
        }
        assert_eq!(
            usage_error(&["settings", "--master", "-1"]),
            ErrorKind::UnknownArgument
        );
    }

    #[test]
    fn diagnostics_options_are_bounded() {
        let Command::Diagnostics {
            events,
            min_severity,
            ..
        } = command_of(&["diagnostics"])
        else {
            panic!()
        };
        assert_eq!((events, min_severity), (20, None));
        let Command::Diagnostics {
            events,
            min_severity,
            ..
        } = command_of(&[
            "diagnostics",
            "--events",
            "256",
            "--min-severity",
            "warning",
        ])
        else {
            panic!()
        };
        assert_eq!((events, min_severity), (256, Some(SeverityArg::Warning)));
        assert_eq!(Severity::from(SeverityArg::Warning), Severity::Warning);
        for bad in ["0", "257"] {
            assert_eq!(
                usage_error(&["diagnostics", "--events", bad]),
                ErrorKind::ValueValidation
            );
        }
        assert_eq!(
            usage_error(&["diagnostics", "--min-severity", "fatal"]),
            ErrorKind::InvalidValue
        );
    }

    #[test]
    fn reset_and_shutdown_options() {
        let Command::ResetEmergencyStop { confirm, .. } = command_of(&["reset-emergency-stop"])
        else {
            panic!()
        };
        assert!(!confirm);
        let Command::ResetEmergencyStop { confirm, .. } =
            command_of(&["reset-emergency-stop", "--confirm"])
        else {
            panic!()
        };
        assert!(confirm);
        let Command::Shutdown { reason, .. } = command_of(&["shutdown", "--reason", "bye"]) else {
            panic!()
        };
        assert_eq!(reason.as_deref(), Some("bye"));
        let long = "x".repeat(MAX_SHUTDOWN_REASON_BYTES + 1);
        assert_eq!(
            usage_error(&["shutdown", "--reason", &long]),
            ErrorKind::ValueValidation
        );
    }

    #[test]
    fn list_and_bench_options() {
        let Command::List { json } = command_of(&["list", "--json"]) else {
            panic!()
        };
        assert!(json);
        let Command::BenchRuntime(args) = command_of(&["bench-runtime"]) else {
            panic!()
        };
        assert_eq!((args.seconds, args.runs, args.stress), (60, 10, false));
        let Command::BenchRuntime(args) = command_of(&[
            "bench-runtime",
            "--seconds",
            "1",
            "--runs",
            "100",
            "--stress",
        ]) else {
            panic!()
        };
        assert_eq!((args.seconds, args.runs, args.stress), (1, 100, true));
        for (flag, value) in [
            ("--seconds", "0"),
            ("--seconds", "3601"),
            ("--runs", "0"),
            ("--runs", "101"),
        ] {
            assert_eq!(
                usage_error(&["bench-runtime", flag, value]),
                ErrorKind::ValueValidation
            );
        }
    }

    #[test]
    fn unknown_commands_and_flags_are_usage_errors() {
        assert_eq!(usage_error(&["frobnicate"]), ErrorKind::InvalidSubcommand);
        assert_eq!(
            usage_error(&["status", "--bogus"]),
            ErrorKind::UnknownArgument
        );
        assert_eq!(usage_error(&["--bogus"]), ErrorKind::UnknownArgument);
        assert_eq!(usage_error(&["list", "extra"]), ErrorKind::UnknownArgument);
    }

    #[test]
    fn version_and_help_are_reported_as_such() {
        let error = parse(&["--version"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::DisplayVersion);
        assert_eq!(error.exit_code(), 0);
        let rendered = error.to_string();
        assert!(
            rendered.starts_with(&format!("LogiControl Broker {}", env!("CARGO_PKG_VERSION"))),
            "{rendered}"
        );
        let error = parse(&["--help"]).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::DisplayHelp);
        assert_eq!(error.exit_code(), 0);
        assert!(error.to_string().contains("Exit codes:"));
        assert_eq!(parse(&["--bogus"]).unwrap_err().exit_code(), 2);
    }

    #[test]
    fn explicit_instance_wins_over_the_environment() {
        let explicit = InstanceName::new("explicit-1").unwrap();
        assert_eq!(
            resolve_instance(Some(&explicit)).unwrap(),
            Some(explicit.clone())
        );
    }

    #[test]
    fn clap_definition_is_consistent() {
        command().debug_assert();
    }
}
