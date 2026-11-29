// SPDX-License-Identifier: GPL-3.0-or-later

//! The LogiControl control panel. A broker client; it never opens HID devices.
//!
//! ```text
//! LogiControl [--tray] [--fake-hid] [--mock [--scenario NAME]] [--page NAME] [--theme system|light|dark]
//! LogiControl --version | --help
//! ```
//!
//! Without `--mock` it connects to the real broker over the control pipe
//! (starting one when none runs), with the tray icon, single instance,
//! preferences and the provider setup flow. `--mock` runs the full state
//! machine against a simulated broker and touches nothing real.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::rc::Rc;
use std::time::Duration;

use logicontrol_ui::app::{App, Backend};
use logicontrol_ui::cli::{self, Command, Options};
use logicontrol_ui::host::placement;
use logicontrol_ui::host::prefs_store::{self, PrefsStore};
use logicontrol_ui::host::shell::{self, Acquire, SingleInstance};
use logicontrol_ui::host::{HostConfig, RealHost, window};
use logicontrol_ui::prefs::ThemeMode;
use logicontrol_ui::reduce::{HostEvent, Startup, UiEvent};
use logicontrol_ui::scenario::{self, Execution};
use logicontrol_ui::{AppState, AppTray, MainWindow, Theme, connection};
use slint::ComponentHandle;
use time::{OffsetDateTime, UtcOffset};

fn run_mock(options: &Options) -> Result<(), Box<dyn std::error::Error>> {
    let ui = MainWindow::new()?;
    let (w, h) = logicontrol_ui::DEFAULT_SIZE;
    ui.window().set_size(slint::LogicalSize::new(w, h));
    let (_app, _fake) = scenario::launch(
        &ui,
        options.scenario,
        options.page,
        options.theme.unwrap_or(ThemeMode::System),
        Execution::Threaded,
    )?;
    ui.run()?;
    Ok(())
}

fn image(pixels: Option<logicontrol_ui::icons::IconPixels>) -> slint::Image {
    pixels.and_then(|p| p.to_image()).unwrap_or_default()
}

fn run(options: &Options) -> Result<(), Box<dyn std::error::Error>> {
    let instance = logicontrol_ipc::InstanceName::from_env()?.map(|i| i.as_str().to_owned());

    // Single instance: a second launch activates the first and exits.
    let sid = logicontrol_ipc::UserSid::current()?.to_string_sid()?;
    let (mutex_name, event_name) = shell::instance_names(&sid, instance.as_deref());
    let single = match SingleInstance::acquire(&mutex_name, &event_name)? {
        Acquire::First(single) => single,
        Acquire::Signalled => return Ok(()),
    };

    let exe_path = std::env::current_exe()?;
    let exe_dir = exe_path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    let store = PrefsStore::new(prefs_store::default_dir()?);
    let mut preferences = store.load();
    if let Some(theme) = options.theme {
        preferences.theme_mode = theme;
    }

    let ui = MainWindow::new()?;
    let (w, h) = logicontrol_ui::DEFAULT_SIZE;
    ui.window().set_size(slint::LogicalSize::new(w, h));
    if let Some(rect) =
        placement::restore(&preferences.window, &placement::work_areas(), (820, 560))
    {
        ui.window()
            .set_position(slint::PhysicalPosition::new(rect.x, rect.y));
        ui.window()
            .set_size(slint::PhysicalSize::new(rect.width, rect.height));
    }

    // Notification-area icon (Slint's SystemTrayIcon). Its presence is
    // trusted as Slint reports it; only an error Slint returns is handled.
    let tray = AppTray::new().and_then(|tray| {
        tray.set_icon_image(image(shell::app_icon(shell::small_icon_size())));
        tray.show()?;
        Ok(tray)
    });
    let start_hidden = options.tray && tray.is_ok();

    let mut host = RealHost::new(
        HostConfig {
            exe_dir,
            temp_dir: std::env::temp_dir(),
            instance: instance.clone(),
            fake_hid: options.fake_hid,
            broker_override: std::env::var_os(logicontrol_ui::host::broker::BROKER_PATH_ENV),
            prefs: store,
        },
        ui.as_weak(),
        logicontrol_ui::app::ui_sink(),
        preferences.clone(),
        &exe_path,
    )?;
    host.set_tray_available(tray.is_ok());
    host.read_sign_in();
    let (main, safety) = connection::pipe_factories(instance);
    let app = App::new(
        &ui,
        Backend::Threaded { main, safety },
        Box::new(host),
        Rc::new(OffsetDateTime::now_utc),
    )?;
    app.set_icon_source(Box::new(shell::IconWorker::spawn()?));
    window::install(&ui, &app, preferences.window);

    // Window icon, high contrast and "Show animations" (re-checked every few
    // seconds).
    let scale = ui.window().scale_factor();
    ui.global::<AppState>()
        .set_app_icon(image(shell::app_icon((32.0 * scale).round() as u32)));
    ui.global::<Theme>()
        .set_high_contrast(shell::high_contrast());
    ui.global::<Theme>()
        .set_reduce_motion(!shell::client_area_animation());
    let contrast_timer = slint::Timer::default();
    {
        let weak = ui.as_weak();
        contrast_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(3),
            move || {
                if let Some(ui) = weak.upgrade() {
                    let theme = ui.global::<Theme>();
                    let on = shell::high_contrast();
                    if theme.get_high_contrast() != on {
                        theme.set_high_contrast(on);
                    }
                    let reduce = !shell::client_area_animation();
                    if theme.get_reduce_motion() != reduce {
                        theme.set_reduce_motion(reduce);
                    }
                }
            },
        );
    }

    let open: Rc<dyn Fn()> = {
        let dispatch = app.dispatcher();
        Rc::new(move || dispatch(UiEvent::ShowRequested))
    };
    if let Ok(tray) = &tray {
        app.attach_tray(tray.clone_strong(), open);
    }

    // A second launch asks this one to show its window.
    let sink = logicontrol_ui::app::ui_sink();
    single.watch(move || sink(UiEvent::ShowRequested))?;

    app.start(Startup {
        now: OffsetDateTime::now_utc(),
        utc_offset: UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC),
        user_name: std::env::var("USERNAME").unwrap_or_default(),
        preferences: preferences.clone(),
        window_visible: !start_hidden,
        launch_at_sign_in: false,
        auto_launch: true,
        note: None,
    });
    app.dispatch(UiEvent::Navigate(options.page));
    if let Err(error) = &tray {
        app.dispatch(UiEvent::Host(HostEvent::TrayUnavailable(error.to_string())));
    }
    if !start_hidden {
        ui.show()?;
        if preferences.window.maximized {
            ui.window().set_maximized(true);
        }
    }

    slint::run_event_loop_until_quit()?;
    drop(tray);
    drop(single);
    Ok(())
}

fn main() {
    let command = match cli::parse(std::env::args().skip(1)) {
        Ok(command) => command,
        Err(error) => {
            cli::print(&format!("{error}\n\n{}", cli::help_text()), true);
            std::process::exit(2);
        }
    };
    let result = match command {
        Command::Version => {
            cli::print(&cli::version_text(), false);
            return;
        }
        Command::Help => {
            cli::print(&cli::help_text(), false);
            return;
        }
        Command::Run(options) if options.mock => run_mock(&options),
        Command::Run(options) => run(&options),
    };
    if let Err(error) = result {
        cli::print(&format!("LogiControl: {error}"), true);
        std::process::exit(1);
    }
}
