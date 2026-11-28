// SPDX-License-Identifier: GPL-3.0-or-later

//! The LogiControl control panel. A broker client; it never opens HID devices.
//!
//! This build only has the mock shell:
//!
//! ```text
//! logicontrol-ui --mock [--scenario NAME] [--page NAME] [--theme system|light|dark]
//! ```

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use logicontrol_ui::mock::{self, Scenario};
use logicontrol_ui::{AppState, MainWindow, Page, SettingsState, Theme, ThemeMode};
use slint::ComponentHandle;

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
        "usage: logicontrol-ui --mock [--scenario NAME] [--page NAME] [--theme system|light|dark]\n\
         scenarios: {}\n\
         pages: overview, wheel, profiles, input-test, diagnostics, settings\n\
         Only the mock shell exists in this build; it never contacts the broker.",
        scenarios.join(", ")
    )
}

fn run(options: &Options) -> Result<(), slint::PlatformError> {
    let ui = MainWindow::new()?;
    logicontrol_ui::install_helpers(&ui);
    let _mock = mock::install(&ui, options.scenario);
    ui.global::<AppState>().set_current_page(options.page);
    ui.global::<SettingsState>().set_theme_mode(options.theme);
    ui.global::<Theme>()
        .set_color_scheme(logicontrol_ui::color_scheme(options.theme));
    let (w, h) = logicontrol_ui::DEFAULT_SIZE;
    ui.window().set_size(slint::LogicalSize::new(w, h));
    ui.run()
}

fn main() {
    let options = match parse_args(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{error}\n{}", usage());
            std::process::exit(2);
        }
    };
    if !options.mock {
        eprintln!("{}", usage());
        std::process::exit(2);
    }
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
