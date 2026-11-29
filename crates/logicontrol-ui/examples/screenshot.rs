// SPDX-License-Identifier: GPL-3.0-or-later

//! Renders every page of the state-driven app (against the simulated broker
//! of each scenario) to PNG files with Slint's software
//! renderer, headless (no window is opened, no GPU is used).
//!
//! ```text
//! cargo run -p logicontrol-ui --example screenshot [-- FILTER]
//! ```
//!
//! Output: `target/ui-screenshots/<scenario>-<page>-<theme>[-full|-narrow].png`.
//! "full" shots use a tall window so the whole scrollable page is visible.
//! FILTER keeps only shots whose file name contains it.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use logicontrol_ui::prefs::ThemeMode as PrefTheme;
use logicontrol_ui::reduce::UiEvent;
use logicontrol_ui::scenario::{self, Execution, Scenario};
use logicontrol_ui::{MainWindow, Page, Theme, ThemeMode};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use slint::{ComponentHandle, Rgb8Pixel};

struct ShotPlatform {
    next_window: RefCell<Option<Rc<MinimalSoftwareWindow>>>,
    time: Rc<Cell<Duration>>,
}

impl Platform for ShotPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        let window = self
            .next_window
            .borrow_mut()
            .take()
            .unwrap_or_else(|| MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer));
        Ok(window)
    }

    fn duration_since_start(&self) -> Duration {
        self.time.get()
    }
}

#[derive(Clone, Copy)]
enum Size {
    Normal,
    Full,
    Narrow,
}

struct Shot {
    scenario: Scenario,
    page: Page,
    theme: ThemeMode,
    size: Size,
    high_contrast: bool,
    /// Opens the technical-details, runtime-counters and raw-values sections.
    expanded: bool,
}

fn page_name(page: Page) -> &'static str {
    match page {
        Page::Overview => "overview",
        Page::Wheel => "wheel",
        Page::Profiles => "profiles",
        Page::InputTest => "input-test",
        Page::Diagnostics => "diagnostics",
        Page::Settings => "settings",
    }
}

impl Shot {
    fn file_name(&self) -> String {
        let theme = match self.theme {
            ThemeMode::Light => "light",
            ThemeMode::Dark => "dark",
            ThemeMode::System => "system",
        };
        let size = match self.size {
            Size::Normal => "",
            Size::Full => "-full",
            Size::Narrow => "-narrow",
        };
        let hc = if self.high_contrast { "-hc" } else { "" };
        let open = if self.expanded { "-expanded" } else { "" };
        format!(
            "{}-{}-{theme}{size}{hc}{open}.png",
            self.scenario.name(),
            page_name(self.page)
        )
    }
}

fn shots() -> Vec<Shot> {
    let shot = |scenario, page, theme, size| Shot {
        scenario,
        page,
        theme,
        size,
        high_contrast: false,
        expanded: false,
    };
    let pages = [
        Page::Overview,
        Page::Wheel,
        Page::Profiles,
        Page::InputTest,
        Page::Diagnostics,
        Page::Settings,
    ];
    let mut list = Vec::new();
    for theme in [ThemeMode::Light, ThemeMode::Dark] {
        for page in pages {
            list.push(shot(Scenario::Ready, page, theme, Size::Normal));
            list.push(shot(Scenario::Ready, page, theme, Size::Full));
        }
    }
    use Scenario::*;
    list.extend([
        shot(DrivingForcePro, Page::Wheel, ThemeMode::Light, Size::Full),
        shot(DrivingForcePro, Page::Wheel, ThemeMode::Dark, Size::Full),
        shot(
            DrivingForcePro,
            Page::InputTest,
            ThemeMode::Light,
            Size::Normal,
        ),
        shot(
            BrokerStopped,
            Page::Overview,
            ThemeMode::Light,
            Size::Normal,
        ),
        shot(BrokerStopped, Page::Wheel, ThemeMode::Light, Size::Normal),
        shot(BrokerStopped, Page::Profiles, ThemeMode::Dark, Size::Normal),
        shot(LaunchFailed, Page::Overview, ThemeMode::Light, Size::Normal),
        shot(LaunchFailed, Page::Overview, ThemeMode::Dark, Size::Normal),
        shot(NoWheel, Page::Wheel, ThemeMode::Light, Size::Normal),
        shot(NoWheel, Page::Overview, ThemeMode::Dark, Size::Normal),
        shot(Loading, Page::Wheel, ThemeMode::Dark, Size::Normal),
        shot(
            EmergencyStop,
            Page::Overview,
            ThemeMode::Light,
            Size::Normal,
        ),
        shot(
            EmergencyStop,
            Page::InputTest,
            ThemeMode::Dark,
            Size::Normal,
        ),
        shot(Conflict, Page::Wheel, ThemeMode::Light, Size::Full),
        shot(Conflict, Page::Profiles, ThemeMode::Light, Size::Full),
        shot(
            ImportPreview,
            Page::Profiles,
            ThemeMode::Light,
            Size::Normal,
        ),
        shot(ImportPreview, Page::Profiles, ThemeMode::Dark, Size::Normal),
        shot(ConfirmDialog, Page::Overview, ThemeMode::Dark, Size::Normal),
        shot(
            ConfirmDialog,
            Page::Overview,
            ThemeMode::Light,
            Size::Narrow,
        ),
        shot(Ready, Page::Profiles, ThemeMode::Light, Size::Narrow),
        shot(Ready, Page::Wheel, ThemeMode::Dark, Size::Narrow),
        shot(Ready, Page::InputTest, ThemeMode::Light, Size::Narrow),
        // Force-feedback provider flow.
        shot(FirstRun, Page::Overview, ThemeMode::Light, Size::Normal),
        shot(FirstRun, Page::Overview, ThemeMode::Dark, Size::Normal),
        shot(FirstRun, Page::Overview, ThemeMode::Light, Size::Narrow),
        shot(FirstRun, Page::Settings, ThemeMode::Light, Size::Full),
        shot(
            InstallConfirm,
            Page::Overview,
            ThemeMode::Light,
            Size::Normal,
        ),
        shot(
            InstallConfirm,
            Page::Overview,
            ThemeMode::Dark,
            Size::Normal,
        ),
        shot(SetupDeclined, Page::Overview, ThemeMode::Light, Size::Full),
        shot(ProviderRepair, Page::Overview, ThemeMode::Light, Size::Full),
        shot(ProviderRepair, Page::Overview, ThemeMode::Dark, Size::Full),
        shot(
            ProviderForeign,
            Page::Overview,
            ThemeMode::Light,
            Size::Full,
        ),
        shot(ProviderForeign, Page::Overview, ThemeMode::Dark, Size::Full),
        shot(
            ProviderUnknown,
            Page::Overview,
            ThemeMode::Light,
            Size::Full,
        ),
        shot(ProviderUnknown, Page::Settings, ThemeMode::Dark, Size::Full),
        // Setup confirmations and results.
        shot(
            InstallConfirm,
            Page::Overview,
            ThemeMode::Light,
            Size::Narrow,
        ),
        shot(
            InstallConfirmDetails,
            Page::Overview,
            ThemeMode::Light,
            Size::Normal,
        ),
        shot(
            InstallConfirmDetails,
            Page::Overview,
            ThemeMode::Dark,
            Size::Narrow,
        ),
        shot(
            ReplaceConfirm,
            Page::Overview,
            ThemeMode::Light,
            Size::Narrow,
        ),
        shot(
            ReplaceConfirm,
            Page::Overview,
            ThemeMode::Dark,
            Size::Normal,
        ),
        shot(SetupResult, Page::Overview, ThemeMode::Light, Size::Normal),
        shot(SetupResult, Page::Overview, ThemeMode::Dark, Size::Normal),
        shot(SetupResult, Page::Overview, ThemeMode::Light, Size::Narrow),
        shot(SetupResult, Page::Settings, ThemeMode::Dark, Size::Narrow),
        shot(SetupFailed, Page::Overview, ThemeMode::Light, Size::Normal),
        shot(SetupFailed, Page::Overview, ThemeMode::Dark, Size::Narrow),
        // The minimum window size on every page.
        shot(Ready, Page::Overview, ThemeMode::Light, Size::Narrow),
        shot(Ready, Page::Diagnostics, ThemeMode::Dark, Size::Narrow),
        shot(Ready, Page::Settings, ThemeMode::Light, Size::Narrow),
    ]);
    for (page, theme, size) in [
        (Page::Wheel, ThemeMode::Light, Size::Full),
        (Page::Wheel, ThemeMode::Dark, Size::Full),
        (Page::Wheel, ThemeMode::Light, Size::Narrow),
        (Page::Diagnostics, ThemeMode::Light, Size::Full),
        (Page::Diagnostics, ThemeMode::Dark, Size::Full),
        (Page::InputTest, ThemeMode::Light, Size::Full),
        (Page::InputTest, ThemeMode::Dark, Size::Full),
        (Page::InputTest, ThemeMode::Light, Size::Narrow),
    ] {
        list.push(Shot {
            expanded: true,
            ..shot(Ready, page, theme, size)
        });
    }
    list.push(Shot {
        scenario: Ready,
        page: Page::Wheel,
        theme: ThemeMode::Dark,
        size: Size::Normal,
        high_contrast: true,
        expanded: false,
    });
    list.push(Shot {
        scenario: Ready,
        page: Page::Overview,
        theme: ThemeMode::Light,
        size: Size::Normal,
        high_contrast: true,
        expanded: false,
    });
    list
}

fn settle(time: &Cell<Duration>) {
    for _ in 0..4 {
        time.set(time.get() + Duration::from_secs(5));
        slint::platform::update_timers_and_animations();
    }
}

fn render(
    shot: &Shot,
    platform_window: &RefCell<Option<Rc<MinimalSoftwareWindow>>>,
    time: &Cell<Duration>,
    out: &Path,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    *platform_window.borrow_mut() = Some(window.clone());
    let ui = MainWindow::new()?;
    let theme = match shot.theme {
        ThemeMode::Light => PrefTheme::Light,
        ThemeMode::Dark => PrefTheme::Dark,
        ThemeMode::System => PrefTheme::System,
    };
    let _app = scenario::launch(
        &ui,
        shot.scenario,
        logicontrol_ui::present::page_from(shot.page),
        theme,
        Execution::Inline,
    )?;
    ui.global::<Theme>().set_high_contrast(shot.high_contrast);
    if shot.expanded {
        let (app, _) = &_app;
        app.dispatch(UiEvent::WheelDetailsExpanded(true));
        app.dispatch(UiEvent::CountersExpanded(true));
        app.dispatch(UiEvent::RawExpanded(true));
    }
    let (width, height) = match shot.size {
        Size::Normal => (1120, 780),
        Size::Full => (1120, 2400),
        Size::Narrow => (820, 560),
    };
    window.set_size(slint::PhysicalSize::new(width, height));
    ui.show()?;
    settle(time);
    window.request_redraw();
    let mut buffer = vec![Rgb8Pixel::default(); (width * height) as usize];
    window.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, width as usize);
    });
    ui.hide()?;

    let path = out.join(shot.file_name());
    let file = std::fs::File::create(&path)?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    let bytes: Vec<u8> = buffer.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    writer.write_image_data(&bytes)?;
    writer.finish()?;
    Ok(path)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let filter = std::env::args().nth(1).unwrap_or_default();
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-screenshots");
    std::fs::create_dir_all(&out)?;

    let time = Rc::new(Cell::new(Duration::ZERO));
    let platform = ShotPlatform {
        next_window: RefCell::new(None),
        time: time.clone(),
    };
    // Slint owns the platform; keep a second handle to hand it the window
    // for the next component.
    let shared = Rc::new(platform);
    struct Forward(Rc<ShotPlatform>);
    impl Platform for Forward {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            self.0.create_window_adapter()
        }
        fn duration_since_start(&self) -> Duration {
            self.0.duration_since_start()
        }
    }
    slint::platform::set_platform(Box::new(Forward(shared.clone())))
        .map_err(|e| format!("cannot set the software platform: {e}"))?;

    let mut count = 0;
    for shot in shots().iter().filter(|s| s.file_name().contains(&filter)) {
        let path = render(shot, &shared.next_window, &time, &out)?;
        println!("{}", path.display());
        count += 1;
    }
    println!("{count} screenshots written to {}", out.display());
    Ok(())
}
