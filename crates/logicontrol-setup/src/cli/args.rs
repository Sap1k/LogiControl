// SPDX-License-Identifier: GPL-3.0-or-later

//! The command-line definition (clap derive) and its usage errors.
//!
//! Usage errors are worded by this module, not by clap, because their text
//! is the result document's `summary`, which a launcher reads.
//!
//! Help exists only at the top level (`help`, `--help`, `-h`, `/?`, no
//! arguments) and lists every command with its options; after a command,
//! `-h`/`--help` is a usage error like any other unknown option, so that a
//! launcher's command line either runs or fails with exit code 2.

use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

const ABOUT: &str = "Installs LogiControl's DirectInput force-feedback provider.";

const NOTES: &str = "\
install, repair and uninstall need an elevated (administrator) process; status and plan do not.
Without --x64-dll/--x86-dll the DLLs are looked for next to this program:
LogiControl.Ffb.x64.dll / LogiControl.Ffb.x86.dll, or the cargo build outputs.

Exit codes: 0 success, 1 failure, 2 usage error, 3 not elevated, 4 conflict,
5 DLL validation error, 6 write failed and rolled back, 7 rollback failed, 8 state error.
";

/// The parsed command line.
#[derive(Parser, Debug)]
#[command(
    name = "logicontrol-setup",
    version,
    about = ABOUT,
    subcommand_value_name = "COMMAND",
    disable_help_subcommand = true,
    disable_version_flag = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<TopLevel>,
    /// Print version
    #[arg(long, action = clap::ArgAction::Version)]
    version: Option<bool>,
}

/// The commands, `help` and `version`.
#[derive(Subcommand, Debug)]
enum TopLevel {
    #[command(flatten)]
    Run(Command),
    /// Print this help.
    Help,
    /// Print the version.
    #[command(hide = true)]
    Version,
}

/// Every command that does something.
#[derive(Subcommand, Debug)]
pub(super) enum Command {
    /// Register the provider for all users and this account (backup first).
    #[command(visible_alias = "register")]
    Install(InstallArgs),
    /// The same as install: completes, updates or re-checks an installation.
    Repair(InstallArgs),
    /// Remove what install wrote and put back what it replaced.
    #[command(visible_alias = "unregister")]
    Uninstall(UninstallArgs),
    /// Show whether the provider is installed (read-only).
    Status(StatusArgs),
    /// Print every registry key and value install writes (read-only).
    Plan(PlanArgs),
}

/// Where the provider DLLs are.
#[derive(clap::Args, Debug)]
pub(super) struct DllArgs {
    /// The x64 provider DLL, for 64-bit games. Default: next to this program.
    #[arg(long = "x64-dll", value_name = "PATH", allow_hyphen_values = true)]
    pub(super) x64: Option<PathBuf>,
    /// The x86 provider DLL, for 32-bit games. Default: next to this program.
    #[arg(long = "x86-dll", value_name = "PATH", allow_hyphen_values = true)]
    pub(super) x86: Option<PathBuf>,
}

/// How the outcome is reported.
#[derive(clap::Args, Debug)]
pub(super) struct ReportArgs {
    /// Also write the result document (JSON) to this file, which must not exist.
    #[arg(long, value_name = "PATH", allow_hyphen_values = true)]
    pub(super) result_file: Option<PathBuf>,
    /// Print the result document (JSON) instead of text.
    #[arg(long)]
    json: bool,
    /// Print nothing.
    #[arg(long)]
    quiet: bool,
}

/// Options of `install` and `repair`.
#[derive(clap::Args, Debug)]
pub(super) struct InstallArgs {
    #[command(flatten)]
    pub(super) dlls: DllArgs,
    /// Back up and replace entries of a provider this tool did not register
    /// (only after the user agreed).
    #[arg(long)]
    pub(super) replace_existing_provider: bool,
    /// Where the installation record is kept. Default: %ProgramFiles%\LogiControl\Setup.
    #[arg(long, value_name = "DIR", allow_hyphen_values = true)]
    pub(super) state_dir: Option<PathBuf>,
    #[command(flatten)]
    report: ReportArgs,
    /// Also list every registry change.
    #[arg(long)]
    verbose: bool,
}

/// Options of `uninstall`.
#[derive(clap::Args, Debug)]
pub(super) struct UninstallArgs {
    /// Where the installation record is kept. Default: %ProgramFiles%\LogiControl\Setup.
    #[arg(long, value_name = "DIR", allow_hyphen_values = true)]
    pub(super) state_dir: Option<PathBuf>,
    #[command(flatten)]
    report: ReportArgs,
    /// Also list every registry change.
    #[arg(long)]
    verbose: bool,
}

/// Options of `status`.
#[derive(clap::Args, Debug)]
pub(super) struct StatusArgs {
    #[command(flatten)]
    pub(super) dlls: DllArgs,
    /// Where the installation record is kept. Default: %ProgramFiles%\LogiControl\Setup.
    #[arg(long, value_name = "DIR", allow_hyphen_values = true)]
    pub(super) state_dir: Option<PathBuf>,
    #[command(flatten)]
    report: ReportArgs,
}

/// Options of `plan`.
#[derive(clap::Args, Debug)]
pub(super) struct PlanArgs {
    #[command(flatten)]
    pub(super) dlls: DllArgs,
    #[command(flatten)]
    report: ReportArgs,
}

/// What is printed after a command ran.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) enum Output {
    /// The human-readable report.
    Text,
    /// The human-readable report and every registry change.
    Verbose,
    /// Nothing.
    Quiet,
    /// The result document.
    Json,
}

impl Command {
    /// The reporting options, and `--verbose` where the command has it.
    fn report(&self) -> (&ReportArgs, bool) {
        match self {
            Self::Install(args) | Self::Repair(args) => (&args.report, args.verbose),
            Self::Uninstall(args) => (&args.report, args.verbose),
            Self::Status(args) => (&args.report, false),
            Self::Plan(args) => (&args.report, false),
        }
    }

    /// The `--result-file` to write, if one was given.
    pub(super) fn result_file(&self) -> Option<&Path> {
        self.report().0.result_file.as_deref()
    }

    /// What to print: `--json` wins over `--quiet`, which wins over `--verbose`.
    pub(super) fn output(&self) -> Output {
        match self.report() {
            (report, _) if report.json => Output::Json,
            (report, _) if report.quiet => Output::Quiet,
            (_, true) => Output::Verbose,
            (_, false) => Output::Text,
        }
    }
}

/// A command line that asks for something.
#[derive(Debug)]
pub(super) enum Parsed {
    /// Print [`help_text`] (`help`, `--help`, `-h`, `/?`, or no arguments).
    Help,
    /// Print [`version_line`] (`--version`, `version`).
    Version,
    /// Run a command.
    Run(Command),
}

/// The clap command, with help only at the top level.
fn command() -> clap::Command {
    Cli::command().mut_subcommands(|sub| sub.disable_help_flag(true))
}

/// The program name and version, as `--version` prints it.
pub(super) fn version_line() -> String {
    format!("logicontrol-setup {}", env!("CARGO_PKG_VERSION"))
}

/// The help text: the commands, then each command's options, then notes.
pub(super) fn help_text() -> String {
    let mut command = command();
    command.build();
    let mut text = command.render_help().to_string();
    for sub in command.get_subcommands_mut() {
        if !sub.is_hide_set() && sub.get_name() != "help" {
            text.push('\n');
            text.push_str(&sub.render_help().to_string());
        }
    }
    text.push('\n');
    text.push_str(NOTES);
    text
}

/// Parses the arguments (without the program name). `Err` is the reason the
/// command line is not valid, worded for the result document.
pub(super) fn parse(args: &[OsString]) -> Result<Parsed, String> {
    let first = args.first().map(|arg| arg.to_string_lossy());
    let first = first.as_deref().unwrap_or("");
    let argv = std::iter::once(OsStr::new("logicontrol-setup")).chain(args.iter().enumerate().map(
        |(index, arg)| {
            // `/?` is the Windows spelling of `--help`.
            if index == 0 && arg == "/?" {
                OsStr::new("--help")
            } else {
                arg.as_os_str()
            }
        },
    ));
    let mut command = command();
    let matches = match command.try_get_matches_from_mut(argv) {
        Ok(matches) => matches,
        Err(error) => {
            return match error.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
                    Ok(Parsed::Help)
                }
                ErrorKind::DisplayVersion => Ok(Parsed::Version),
                _ => Err(usage_message(&command, first, &error)),
            };
        }
    };
    let cli =
        Cli::from_arg_matches(&matches).map_err(|error| usage_message(&command, first, &error))?;
    Ok(match cli.command {
        None | Some(TopLevel::Help) => Parsed::Help,
        Some(TopLevel::Version) => Parsed::Version,
        Some(TopLevel::Run(command)) => Parsed::Run(command),
    })
}

/// Words a clap error the way this tool always has: `unknown command "x"`,
/// `"--x" is not an option of plan`, `--x needs a value`, `--x is given
/// twice`, `--x does not take a value`.
fn usage_message(command: &clap::Command, first: &str, error: &clap::Error) -> String {
    let known = command.find_subcommand(first).is_some();
    if !known {
        return format!("unknown command {first:?}");
    }
    let invalid = match error.get(ContextKind::InvalidArg) {
        Some(ContextValue::String(arg)) => arg.as_str(),
        _ => "",
    };
    // Clap names a defined option with its value placeholder
    // (`--x64-dll <PATH>`); the message names the option alone.
    let flag = invalid.split_whitespace().next().unwrap_or(invalid);
    match error.kind() {
        ErrorKind::UnknownArgument => {
            let unknown = match invalid.split_once('=') {
                Some((name, _)) if name.starts_with("--") => name,
                _ => invalid,
            };
            format!("{unknown:?} is not an option of {first}")
        }
        ErrorKind::ArgumentConflict => format!("{flag} is given twice"),
        ErrorKind::InvalidValue | ErrorKind::NoEquals => format!("{flag} needs a value"),
        ErrorKind::TooManyValues | ErrorKind::WrongNumberOfValues => {
            format!("{flag} does not take a value")
        }
        _ => {
            let rendered = error.render().to_string();
            let line = rendered.lines().next().unwrap_or_default();
            line.strip_prefix("error: ").unwrap_or(line).to_owned()
        }
    }
}

/// Finds `--result-file` even when the rest of the command line is invalid,
/// so a launcher that cannot read stdout still gets an answer. The
/// `--result-file=<path>` spelling is recognised only when the argument is
/// valid Unicode.
pub(super) fn sniff_result_file(args: &[OsString]) -> Option<PathBuf> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--result-file" {
            return iter.next().map(PathBuf::from);
        }
        if let Some(value) = arg.to_str().and_then(|a| a.strip_prefix("--result-file=")) {
            return Some(PathBuf::from(value));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn error(args: &[&str]) -> String {
        match parse(&os(args)) {
            Err(message) => message,
            Ok(parsed) => panic!("{args:?} parsed as {parsed:?}"),
        }
    }

    fn run(args: &[&str]) -> Command {
        match parse(&os(args)) {
            Ok(Parsed::Run(command)) => command,
            other => panic!("{args:?}: {other:?}"),
        }
    }

    #[test]
    fn clap_definition_is_consistent() {
        command().debug_assert();
    }

    #[test]
    fn usage_errors_keep_their_wording() {
        assert_eq!(error(&["frobnicate"]), "unknown command \"frobnicate\"");
        assert_eq!(error(&["--json"]), "unknown command \"--json\"");
        assert_eq!(error(&["-V"]), "unknown command \"-V\"");
        assert_eq!(
            error(&["plan", "--bogus"]),
            "\"--bogus\" is not an option of plan"
        );
        assert_eq!(
            error(&["register", "--bogus=1"]),
            "\"--bogus\" is not an option of register"
        );
        assert_eq!(
            error(&["unregister", "--x64-dll", "a.dll"]),
            "\"--x64-dll\" is not an option of unregister"
        );
        assert_eq!(
            error(&["plan", "extra"]),
            "\"extra\" is not an option of plan"
        );
        assert_eq!(error(&["plan", "-h"]), "\"-h\" is not an option of plan");
        assert_eq!(
            error(&["help", "plan"]),
            "\"plan\" is not an option of help"
        );
        assert_eq!(
            error(&["version", "--json"]),
            "\"--json\" is not an option of version"
        );
        assert_eq!(error(&["plan", "--x64-dll"]), "--x64-dll needs a value");
        assert_eq!(error(&["plan", "--x64-dll="]), "--x64-dll needs a value");
        assert_eq!(
            error(&["plan", "--x64-dll", "a", "--x64-dll", "b"]),
            "--x64-dll is given twice"
        );
        assert_eq!(
            error(&["repair", "--json", "--json"]),
            "--json is given twice"
        );
        assert_eq!(error(&["plan", "--json=1"]), "--json does not take a value");
    }

    #[test]
    fn help_and_version_spellings() {
        for args in [&[][..], &["help"], &["--help"], &["-h"], &["/?"]] {
            assert!(matches!(parse(&os(args)), Ok(Parsed::Help)), "{args:?}");
        }
        for args in [&["version"][..], &["--version"]] {
            assert!(matches!(parse(&os(args)), Ok(Parsed::Version)), "{args:?}");
        }
        let help = help_text();
        assert!(help.contains("Usage:"), "{help}");
        assert!(help.contains("--replace-existing-provider"), "{help}");
        assert!(help.contains("Exit codes:"), "{help}");
    }

    #[test]
    fn options_parse_as_before() {
        // A value may start with a dash, as it always could.
        let Command::Plan(plan) = run(&["plan", "--x64-dll", "--json"]) else {
            panic!("not plan");
        };
        assert_eq!(plan.dlls.x64.as_deref(), Some(Path::new("--json")));
        assert!(!plan.report.json);

        let Command::Install(install) = run(&[
            "register",
            "--x86-dll=b.dll",
            "--replace-existing-provider",
            "--state-dir",
            "s",
        ]) else {
            panic!("not install");
        };
        assert_eq!(install.dlls.x86.as_deref(), Some(Path::new("b.dll")));
        assert!(install.replace_existing_provider);
        assert_eq!(install.state_dir.as_deref(), Some(Path::new("s")));
        assert!(matches!(run(&["repair"]), Command::Repair(_)));
        assert!(matches!(run(&["unregister"]), Command::Uninstall(_)));

        assert_eq!(run(&["uninstall"]).output(), Output::Text);
        assert_eq!(run(&["uninstall", "--verbose"]).output(), Output::Verbose);
        assert_eq!(
            run(&["install", "--verbose", "--quiet"]).output(),
            Output::Quiet
        );
        assert_eq!(run(&["status", "--quiet", "--json"]).output(), Output::Json);
        assert_eq!(
            run(&["plan", "--result-file", "r.json"]).result_file(),
            Some(Path::new("r.json"))
        );
    }

    #[test]
    fn result_file_is_found_in_invalid_command_lines() {
        assert_eq!(
            sniff_result_file(&os(&["install", "--bogus", "--result-file", "a.json"])),
            Some(PathBuf::from("a.json"))
        );
        assert_eq!(
            sniff_result_file(&os(&["frobnicate", "--result-file=b.json"])),
            Some(PathBuf::from("b.json"))
        );
        assert_eq!(sniff_result_file(&os(&["install", "--result-file"])), None);
    }
}
