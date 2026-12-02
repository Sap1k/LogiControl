// SPDX-License-Identifier: GPL-3.0-or-later

//! Command line of `LogiControl.exe` (clap derive) and console output for a
//! GUI-subsystem executable.
//!
//! `--version` and `--help` are answered before anything else happens: no
//! window, no single-instance check, no preferences, no broker, no registry.
//! clap reports them, like a usage error, as a [`clap::Error`]; the caller
//! prints it with [`print`] and exits with its exit code (0 for help and
//! version, 2 for a usage error).

use std::ffi::OsString;

use clap::builder::PossibleValue;
use clap::{CommandFactory, FromArgMatches, Parser, ValueEnum};

use crate::prefs::ThemeMode;
use crate::scenario::Scenario;
use crate::state::Page;
use crate::strings;

/// Options of a run.
#[derive(Parser, Debug, PartialEq)]
#[command(
    name = strings::APP_NAME,
    bin_name = strings::APP_NAME,
    about = "LogiControl control panel: wheel, game profiles and force feedback."
)]
pub struct Options {
    /// Start hidden in the notification area.
    #[arg(long)]
    pub tray: bool,
    /// Start the broker against its synthetic wheel (testing).
    #[arg(long)]
    pub fake_hid: bool,
    /// Run against a simulated broker; nothing real is touched.
    #[arg(long)]
    pub mock: bool,
    /// Mock scenario (with --mock).
    #[arg(long, value_name = "NAME", value_enum, default_value_t = Scenario::Ready)]
    pub scenario: Scenario,
    /// Page to open.
    #[arg(long, value_name = "NAME", value_enum, default_value_t = Page::Overview)]
    pub page: Page,
    /// Colour scheme; overrides the stored choice.
    #[arg(long, value_name = "MODE", value_enum)]
    pub theme: Option<ThemeMode>,
}

impl ValueEnum for Scenario {
    fn value_variants<'a>() -> &'a [Self] {
        &Scenario::ALL
    }

    fn to_possible_value(&self) -> Option<PossibleValue> {
        Some(PossibleValue::new(self.name()))
    }
}

impl ValueEnum for Page {
    fn value_variants<'a>() -> &'a [Self] {
        &[
            Page::Overview,
            Page::Wheel,
            Page::Profiles,
            Page::InputTest,
            Page::Diagnostics,
            Page::Settings,
        ]
    }

    fn to_possible_value(&self) -> Option<PossibleValue> {
        Some(PossibleValue::new(match self {
            Page::Overview => "overview",
            Page::Wheel => "wheel",
            Page::Profiles => "profiles",
            Page::InputTest => "input-test",
            Page::Diagnostics => "diagnostics",
            Page::Settings => "settings",
        }))
    }
}

impl ValueEnum for ThemeMode {
    fn value_variants<'a>() -> &'a [Self] {
        &[ThemeMode::System, ThemeMode::Light, ThemeMode::Dark]
    }

    fn to_possible_value(&self) -> Option<PossibleValue> {
        Some(PossibleValue::new(match self {
            ThemeMode::System => "system",
            ThemeMode::Light => "light",
            ThemeMode::Dark => "dark",
        }))
    }
}

/// The build ID baked in at compile time (`LOGICONTROL_BUILD_ID`, 40 hex
/// digits), lower-case, or `None` for a development build.
pub fn build_id() -> Option<String> {
    logicontrol_protocol::ipc::hello::BUILD_ID.map(|id| id.to_string())
}

/// Parses the whole command line (`args` starts with the program name).
/// `--help`, `--version` and usage errors come back as the error.
pub fn parse_from<I, T>(args: I) -> Result<Options, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let mut command = Options::command().version(strings::version_with_build(
        env!("CARGO_PKG_VERSION"),
        build_id().as_deref(),
    ));
    let matches = command.try_get_matches_from_mut(args)?;
    Options::from_arg_matches(&matches).map_err(|error| error.format(&mut command))
}

/// Writes `text` and a newline to the standard output, or (a GUI-subsystem
/// process started from a console has none) to the parent's console. Does
/// nothing when there is neither; never fails.
pub fn print(text: &str, error: bool) {
    use std::io::Write;
    use windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
    };
    let which = if error {
        STD_ERROR_HANDLE
    } else {
        STD_OUTPUT_HANDLE
    };
    // SAFETY: plain handle query.
    let inherited = unsafe { GetStdHandle(which) }.is_ok_and(|h| !h.is_invalid() && !h.0.is_null());
    if inherited {
        let written = if error {
            writeln!(std::io::stderr(), "{text}")
        } else {
            writeln!(std::io::stdout(), "{text}")
        };
        if written.is_ok() {
            return;
        }
    }
    // SAFETY: attaching to the parent's console has no preconditions; it
    // fails harmlessly when there is none or one is already attached.
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.is_ok()
        && let Ok(mut console) = std::fs::OpenOptions::new().write(true).open("CONOUT$")
    {
        // Start on a fresh line after the shell's prompt.
        let _ = writeln!(console, "\n{text}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    fn parse(args: &[&str]) -> Result<Options, clap::Error> {
        parse_from(std::iter::once("LogiControl").chain(args.iter().copied()))
    }

    #[test]
    fn version_and_help_are_answered_by_clap() {
        let version = parse(&["--version"]).unwrap_err();
        assert_eq!(version.kind(), ErrorKind::DisplayVersion);
        assert_eq!(version.exit_code(), 0);
        let text = version.to_string();
        let line = text.trim_end();
        assert!(line.starts_with(&format!("LogiControl {} (", env!("CARGO_PKG_VERSION"))));
        assert!(line.ends_with(')'));
        assert_eq!(line.lines().count(), 1);
        assert_eq!(
            parse(&["-V"]).unwrap_err().kind(),
            ErrorKind::DisplayVersion
        );

        let help = parse(&["--tray", "--help"]).unwrap_err();
        assert_eq!(help.kind(), ErrorKind::DisplayHelp);
        assert_eq!(help.exit_code(), 0);
        let text = help.to_string();
        assert!(text.contains("--version") && text.contains("--mock"));
        assert!(text.contains("dfp") && text.contains("input-test"));
        assert_eq!(parse(&["-h"]).unwrap_err().kind(), ErrorKind::DisplayHelp);
    }

    #[test]
    fn version_names_the_build_or_dev() {
        assert_eq!(strings::version_with_build("1.2.3", None), "1.2.3 (dev)");
        assert_eq!(
            strings::version_with_build("1.2.3", Some("abc")),
            "1.2.3 (abc)"
        );
    }

    #[test]
    fn parses_run_options() {
        let options = parse(&[
            "--mock",
            "--scenario",
            "dfp",
            "--page",
            "wheel",
            "--theme",
            "dark",
            "--tray",
            "--fake-hid",
        ])
        .unwrap();
        assert_eq!(
            options,
            Options {
                tray: true,
                fake_hid: true,
                mock: true,
                scenario: Scenario::DrivingForcePro,
                page: Page::Wheel,
                theme: Some(ThemeMode::Dark),
            }
        );
        assert_eq!(
            parse(&[]).unwrap(),
            Options {
                tray: false,
                fake_hid: false,
                mock: false,
                scenario: Scenario::Ready,
                page: Page::Overview,
                theme: None,
            }
        );
        for scenario in Scenario::ALL {
            assert_eq!(
                parse(&["--scenario", scenario.name()]).unwrap().scenario,
                scenario
            );
        }
        for page in Page::value_variants() {
            let name = page.to_possible_value().unwrap();
            assert_eq!(parse(&["--page", name.get_name()]).unwrap().page, *page);
        }
    }

    #[test]
    fn unknown_input_is_a_usage_error() {
        for args in [
            &["--bogus"][..],
            &["--page"],
            &["--page", "nope"],
            &["--scenario", "nope"],
            &["--theme", "blue"],
            &["--bogus", "--version"],
        ] {
            let error = parse(args).unwrap_err();
            assert_eq!(error.exit_code(), 2, "{args:?}");
            assert!(error.use_stderr(), "{args:?}");
        }
    }
}
