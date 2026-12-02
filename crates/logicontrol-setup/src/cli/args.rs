// SPDX-License-Identifier: GPL-3.0-or-later

//! The command-line definition (clap derive).

use clap::Parser;
use clap::Subcommand;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

const NOTES: &str = "\
install, repair and uninstall need an elevated (administrator) process; status and plan do not.
Without --x64-dll/--x86-dll the DLLs are looked for next to this program:
LogiControl.Ffb.x64.dll / LogiControl.Ffb.x86.dll, or the cargo build outputs.

Exit codes: 0 success, 1 failure, 2 usage error, 3 not elevated, 4 conflict,
5 DLL validation error, 6 write failed and rolled back, 7 rollback failed, 8 state error.";

/// The parsed command line.
#[derive(Parser, Debug)]
#[command(
    name = "logicontrol-setup",
    version,
    about = "Installs LogiControl's DirectInput force-feedback provider.",
    after_help = NOTES,
    arg_required_else_help = true
)]
pub(super) struct Cli {
    #[command(subcommand)]
    pub(super) command: Command,
}

/// Parses the arguments (without the program name).
pub(super) fn parse(args: &[OsString]) -> Result<Command, clap::Error> {
    let argv = std::iter::once(OsStr::new("logicontrol-setup"))
        .chain(args.iter().map(OsString::as_os_str));
    Cli::try_parse_from(argv).map(|cli| cli.command)
}

/// Every command.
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
    #[arg(long = "x64-dll", value_name = "PATH")]
    pub(super) x64: Option<PathBuf>,
    /// The x86 provider DLL, for 32-bit games. Default: next to this program.
    #[arg(long = "x86-dll", value_name = "PATH")]
    pub(super) x86: Option<PathBuf>,
}

/// How the outcome is reported.
#[derive(clap::Args, Debug)]
pub(super) struct ReportArgs {
    /// Also write the result document (JSON) to this file, which must not exist.
    #[arg(long, value_name = "PATH")]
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
    #[arg(long, value_name = "DIR")]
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
    #[arg(long, value_name = "DIR")]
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
    #[arg(long, value_name = "DIR")]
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
    use clap::CommandFactory;
    use clap::error::ErrorKind;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn run(args: &[&str]) -> Command {
        match parse(&os(args)) {
            Ok(command) => command,
            Err(error) => panic!("{args:?}: {error}"),
        }
    }

    fn error_kind(args: &[&str]) -> ErrorKind {
        match parse(&os(args)) {
            Ok(command) => panic!("{args:?} parsed as {command:?}"),
            Err(error) => error.kind(),
        }
    }

    #[test]
    fn clap_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn commands_and_options_parse() {
        let Command::Plan(plan) = run(&["plan", "--x64-dll", "a.dll", "--json"]) else {
            panic!("not plan");
        };
        assert_eq!(plan.dlls.x64.as_deref(), Some(Path::new("a.dll")));
        assert!(plan.dlls.x86.is_none());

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

        let Command::Status(status) = run(&["status", "--state-dir", "d", "--x64-dll", "x"]) else {
            panic!("not status");
        };
        assert_eq!(status.state_dir.as_deref(), Some(Path::new("d")));
        assert_eq!(status.dlls.x64.as_deref(), Some(Path::new("x")));

        assert!(matches!(run(&["install"]), Command::Install(_)));
        assert!(matches!(run(&["repair"]), Command::Repair(_)));
        assert!(matches!(run(&["uninstall"]), Command::Uninstall(_)));
        assert!(matches!(run(&["unregister"]), Command::Uninstall(_)));
        assert_eq!(
            run(&["plan", "--result-file", "r.json"]).result_file(),
            Some(Path::new("r.json"))
        );
    }

    #[test]
    fn output_precedence() {
        assert_eq!(run(&["uninstall"]).output(), Output::Text);
        assert_eq!(run(&["uninstall", "--verbose"]).output(), Output::Verbose);
        assert_eq!(
            run(&["install", "--verbose", "--quiet"]).output(),
            Output::Quiet
        );
        assert_eq!(run(&["status", "--quiet", "--json"]).output(), Output::Json);
        assert_eq!(
            run(&["install", "--verbose", "--json"]).output(),
            Output::Json
        );
    }

    #[test]
    fn invalid_command_lines_are_errors() {
        for args in [
            &["frobnicate"][..],
            &["plan", "--bogus"],
            &["uninstall", "--x64-dll", "a.dll"],
            &["status", "--replace-existing-provider"],
            &["plan", "--verbose"],
            &["plan", "--x64-dll"],
            &["plan", "--x64-dll", "a", "--x64-dll", "b"],
            &["plan", "--json", "--json"],
            &["plan", "--json=1"],
            &["plan", "extra"],
        ] {
            let kind = error_kind(args);
            assert!(
                !matches!(kind, ErrorKind::DisplayHelp | ErrorKind::DisplayVersion),
                "{args:?}: {kind:?}"
            );
        }
        assert_eq!(error_kind(&["--help"]), ErrorKind::DisplayHelp);
        assert_eq!(error_kind(&["plan", "-h"]), ErrorKind::DisplayHelp);
        assert_eq!(error_kind(&["-V"]), ErrorKind::DisplayVersion);
        assert_eq!(
            error_kind(&[]),
            ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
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
