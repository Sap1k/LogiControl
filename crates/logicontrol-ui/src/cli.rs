// SPDX-License-Identifier: GPL-3.0-or-later

//! Command line of `LogiControl.exe` and console output for a GUI-subsystem
//! executable.
//!
//! `--version` and `--help` are answered before anything else happens: no
//! window, no single-instance check, no preferences, no broker, no registry.

use crate::prefs::ThemeMode;
use crate::scenario::Scenario;
use crate::state::Page;
use crate::strings;

/// What the process was asked to do.
#[derive(Debug, PartialEq)]
pub enum Command {
    Version,
    Help,
    Run(Options),
}

/// Options of a normal run.
#[derive(Debug, PartialEq)]
pub struct Options {
    /// Start hidden in the notification area.
    pub tray: bool,
    /// Launch the broker with `--fake-hid`.
    pub fake_hid: bool,
    /// Run against the simulated broker (nothing real is touched).
    pub mock: bool,
    pub scenario: Scenario,
    pub page: Page,
    /// Overrides the stored theme when given.
    pub theme: Option<ThemeMode>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            tray: false,
            fake_hid: false,
            mock: false,
            scenario: Scenario::Ready,
            page: Page::Overview,
            theme: None,
        }
    }
}

fn parse_page(name: &str) -> Option<Page> {
    Some(match name {
        "overview" => Page::Overview,
        "wheel" => Page::Wheel,
        "profiles" => Page::Profiles,
        "input-test" => Page::InputTest,
        "diagnostics" => Page::Diagnostics,
        "settings" => Page::Settings,
        _ => return None,
    })
}

fn parse_theme(name: &str) -> Option<ThemeMode> {
    Some(match name {
        "system" => ThemeMode::System,
        "light" => ThemeMode::Light,
        "dark" => ThemeMode::Dark,
        _ => return None,
    })
}

/// Parses the arguments after the program name. `--version` and `--help`
/// win over everything else, wherever they appear.
pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
    let args: Vec<String> = args.into_iter().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        return Ok(Command::Version);
    }
    if args.iter().any(|a| a == "--help" || a == "-h" || a == "/?") {
        return Ok(Command::Help);
    }
    let mut options = Options::default();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let mut value = |name: &str| iter.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--tray" => options.tray = true,
            "--fake-hid" => options.fake_hid = true,
            "--mock" => options.mock = true,
            "--scenario" => {
                let v = value("--scenario")?;
                options.scenario =
                    Scenario::parse(&v).ok_or_else(|| format!("unknown scenario '{v}'"))?;
            }
            "--page" => {
                let v = value("--page")?;
                options.page = parse_page(&v).ok_or_else(|| format!("unknown page '{v}'"))?;
            }
            "--theme" => {
                let v = value("--theme")?;
                options.theme =
                    Some(parse_theme(&v).ok_or_else(|| format!("unknown theme '{v}'"))?);
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    Ok(Command::Run(options))
}

/// The build ID baked in at compile time (`LOGICONTROL_BUILD_ID`, 40 hex
/// digits), lower-case, or `None` for a development build.
pub fn build_id() -> Option<String> {
    option_env!("LOGICONTROL_BUILD_ID")
        .and_then(logicontrol_client::parse_build_id)
        .filter(|id| id.iter().any(|b| *b != 0))
        .map(|id| id.iter().map(|b| format!("{b:02x}")).collect())
}

/// `--version` text.
pub fn version_text() -> String {
    strings::version_line(env!("CARGO_PKG_VERSION"), build_id().as_deref())
}

/// `--help` text, with the mock scenario names.
pub fn help_text() -> String {
    let scenarios: Vec<&str> = Scenario::ALL.iter().map(|s| s.name()).collect();
    format!("{}\n\nScenarios: {}", strings::USAGE, scenarios.join(", "))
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

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn version_and_help_win_over_everything() {
        assert_eq!(parse(args(&["--version"])), Ok(Command::Version));
        assert_eq!(parse(args(&["--tray", "--version"])), Ok(Command::Version));
        assert_eq!(parse(args(&["--bogus", "--version"])), Ok(Command::Version));
        assert_eq!(parse(args(&["--help"])), Ok(Command::Help));
        assert_eq!(parse(args(&["--page", "nope", "-h"])), Ok(Command::Help));
    }

    #[test]
    fn version_line_has_the_workspace_version_and_build_id() {
        let text = version_text();
        assert!(text.starts_with(&format!("LogiControl {} (", env!("CARGO_PKG_VERSION"))));
        assert!(text.ends_with(')'));
        assert_eq!(text.lines().count(), 1);
        assert_eq!(
            strings::version_line("1.2.3", None),
            "LogiControl 1.2.3 (dev)"
        );
        assert_eq!(
            strings::version_line("1.2.3", Some("abc")),
            "LogiControl 1.2.3 (abc)"
        );
        assert!(help_text().contains("--version"));
    }

    #[test]
    fn parses_run_options() {
        let Ok(Command::Run(options)) = parse(args(&[
            "--mock",
            "--scenario",
            "dfp",
            "--page",
            "wheel",
            "--theme",
            "dark",
            "--tray",
            "--fake-hid",
        ])) else {
            panic!("expected a run")
        };
        assert!(options.mock && options.tray && options.fake_hid);
        assert_eq!(options.scenario, Scenario::DrivingForcePro);
        assert_eq!(options.page, Page::Wheel);
        assert_eq!(options.theme, Some(ThemeMode::Dark));
        assert_eq!(parse(Vec::new()), Ok(Command::Run(Options::default())));
    }

    #[test]
    fn rejects_unknown_input() {
        assert!(parse(args(&["--bogus"])).is_err());
        assert!(parse(args(&["--page"])).is_err());
        assert!(parse(args(&["--page", "nope"])).is_err());
        assert!(parse(args(&["--scenario", "nope"])).is_err());
    }
}
