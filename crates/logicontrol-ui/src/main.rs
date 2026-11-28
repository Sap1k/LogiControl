// SPDX-License-Identifier: GPL-3.0-or-later

//! The LogiControl control panel. A broker client; it never opens HID devices.
//!
//! ```text
//! logicontrol-ui [--mock [--scenario NAME]] [--page NAME] [--theme system|light|dark]
//! ```
//!
//! `--mock` runs the full state machine against a simulated broker. Without
//! it the window shows the "broker stopped" state: connecting to a real
//! broker arrives in the next work package.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::rc::Rc;

use logicontrol_ui::app::{App, Backend, StubHost};
use logicontrol_ui::fake::NoBroker;
use logicontrol_ui::prefs::{Preferences, ThemeMode};
use logicontrol_ui::reduce::{Startup, UiEvent};
use logicontrol_ui::scenario::{self, Execution, Scenario};
use logicontrol_ui::state::Page;
use logicontrol_ui::{MainWindow, strings};
use slint::ComponentHandle;
use time::{OffsetDateTime, UtcOffset};

#[derive(Debug, PartialEq)]
struct Options {
    mock: bool,
    scenario: Scenario,
    page: Page,
    theme: ThemeMode,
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

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        mock: false,
        scenario: Scenario::Ready,
        page: Page::Overview,
        theme: ThemeMode::System,
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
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
                options.theme = parse_theme(&v).ok_or_else(|| format!("unknown theme '{v}'"))?;
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    Ok(options)
}

fn usage() -> String {
    let scenarios: Vec<&str> = Scenario::ALL.iter().map(|s| s.name()).collect();
    format!(
        "usage: logicontrol-ui [--mock [--scenario NAME]] [--page NAME] [--theme system|light|dark]\n\
         scenarios: {}\n\
         pages: overview, wheel, profiles, input-test, diagnostics, settings\n\
         --mock runs against a simulated broker; without it no broker can be reached in this build.",
        scenarios.join(", ")
    )
}

fn run(options: &Options) -> Result<(), Box<dyn std::error::Error>> {
    let ui = MainWindow::new()?;
    let (w, h) = logicontrol_ui::DEFAULT_SIZE;
    ui.window().set_size(slint::LogicalSize::new(w, h));
    let _app: App = if options.mock {
        scenario::launch(
            &ui,
            options.scenario,
            options.page,
            options.theme,
            Execution::Threaded,
        )?
        .0
    } else {
        let app = App::new(
            &ui,
            Backend::Threaded {
                main: Box::new(|| Box::new(NoBroker)),
                safety: Box::new(|| Box::new(NoBroker)),
            },
            Box::new(StubHost),
            Rc::new(OffsetDateTime::now_utc),
        )?;
        app.start(Startup {
            now: OffsetDateTime::now_utc(),
            utc_offset: UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC),
            user_name: std::env::var("USERNAME").unwrap_or_default(),
            preferences: Preferences {
                theme_mode: options.theme,
                ..Preferences::default()
            },
            window_visible: true,
            launch_at_sign_in: false,
            auto_launch: false,
            note: Some(strings::BUILD_NOTE_NO_BROKER.to_owned()),
        });
        app.dispatch(UiEvent::Navigate(options.page));
        app
    };
    ui.run()?;
    Ok(())
}

fn main() {
    let options = match parse_args(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{error}\n{}", usage());
            std::process::exit(2);
        }
    };
    if let Err(error) = run(&options) {
        eprintln!("logicontrol-ui: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_mock_options() {
        let options = parse_args(args(&[
            "--mock",
            "--scenario",
            "dfp",
            "--page",
            "wheel",
            "--theme",
            "dark",
        ]))
        .unwrap();
        assert!(options.mock);
        assert_eq!(options.scenario, Scenario::DrivingForcePro);
        assert_eq!(options.page, Page::Wheel);
        assert_eq!(options.theme, ThemeMode::Dark);
    }

    #[test]
    fn rejects_unknown_input() {
        assert!(parse_args(args(&["--bogus"])).is_err());
        assert!(parse_args(args(&["--page"])).is_err());
        assert!(parse_args(args(&["--page", "nope"])).is_err());
        assert!(!parse_args(Vec::new()).unwrap().mock);
    }
}
