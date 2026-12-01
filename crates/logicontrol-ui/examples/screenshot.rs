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

use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use logicontrol_ui::app::App;
use logicontrol_ui::prefs::ThemeMode as PrefTheme;
use logicontrol_ui::reduce::UiEvent;
use logicontrol_ui::scenario::{self, Execution, Scenario};
use logicontrol_ui::{MainWindow, Page, ProfilesState, Theme, ThemeMode};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model, Rgb8Pixel};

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
    /// A large desktop window (1920 x 1080).
    Wide,
}

struct Shot {
    scenario: Scenario,
    page: Page,
    theme: ThemeMode,
    size: Size,
    high_contrast: bool,
    /// Opens the technical-details, runtime-counters and raw-values sections.
    expanded: bool,
    /// Something done in the window before the shot.
    interaction: Interaction,
}

/// Opens a popup or changes the chrome before a shot, through the same
/// pointer events and callbacks a user would cause.
#[derive(Clone, Copy, PartialEq)]
enum Interaction {
    None,
    /// The profile editor's "More actions" menu, open.
    MenuOpen,
    /// The Profiles page's wheel selector, open.
    DropdownOpen,
    /// The navigation rail collapsed to icons.
    NavCollapsed,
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
            Size::Wide => "-wide",
        };
        let hc = if self.high_contrast { "-hc" } else { "" };
        let open = if self.expanded { "-expanded" } else { "" };
        let action = match self.interaction {
            Interaction::None => "",
            Interaction::MenuOpen => "-menu",
            Interaction::DropdownOpen => "-dropdown",
            Interaction::NavCollapsed => "-collapsed",
        };
        format!(
            "{}-{}-{theme}{size}{hc}{open}{action}.png",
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
        interaction: Interaction::None,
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
    for page in pages {
        list.push(shot(Scenario::Ready, page, ThemeMode::Dark, Size::Wide));
        list.push(shot(Scenario::Ready, page, ThemeMode::Light, Size::Narrow));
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
    // Popups and chrome states.
    for theme in [ThemeMode::Light, ThemeMode::Dark] {
        for interaction in [
            Interaction::MenuOpen,
            Interaction::DropdownOpen,
            Interaction::NavCollapsed,
        ] {
            let (page, size) = match interaction {
                Interaction::NavCollapsed => (Page::Wheel, Size::Normal),
                // The editor's menu button is below the first screen.
                Interaction::MenuOpen => (Page::Profiles, Size::Full),
                _ => (Page::Profiles, Size::Normal),
            };
            list.push(Shot {
                interaction,
                ..shot(Ready, page, theme, size)
            });
        }
    }
    list.push(Shot {
        interaction: Interaction::MenuOpen,
        high_contrast: true,
        ..shot(Ready, Page::Profiles, ThemeMode::Dark, Size::Full)
    });
    list.push(Shot {
        interaction: Interaction::DropdownOpen,
        high_contrast: true,
        ..shot(Ready, Page::Profiles, ThemeMode::Dark, Size::Normal)
    });
    list.push(Shot {
        scenario: Ready,
        page: Page::Wheel,
        theme: ThemeMode::Dark,
        size: Size::Normal,
        high_contrast: true,
        expanded: false,
        interaction: Interaction::None,
    });
    list.push(Shot {
        scenario: Ready,
        page: Page::Overview,
        theme: ThemeMode::Light,
        size: Size::Normal,
        high_contrast: true,
        expanded: false,
        interaction: Interaction::None,
    });
    list
}

fn settle(time: &Cell<Duration>) {
    for _ in 0..4 {
        time.set(time.get() + Duration::from_secs(5));
        slint::platform::update_timers_and_animations();
    }
}

/// The wheel icon next to font glyphs at every size it is drawn at, for one
/// colour scheme (`icons-<theme>.png`).
// No `#[edition]`: build.rs compiles ui/ without one, and the sheet must
// compile the same files with the same language behaviour.
#[allow(deprecated)]
mod icon_sheet {
    slint::slint! {
        import { Icon } from "ui/components/primitives.slint";
        import { Theme, Icons } from "ui/theme.slint";
        export { Theme }

        export component IconSheet inherits Window {
            width: 400px;
            height: 120px;
            background: Theme.window-background;
            VerticalLayout {
                padding: 16px;
                spacing: 16px;
                for glyph in [Icons.wheel, Icons.home] : HorizontalLayout {
                    spacing: 24px;
                    alignment: start;
                    for size in [16px, 20px, 32px, 40px] : Icon {
                        glyph: glyph;
                        size: size;
                        width: 40px;
                        height: 40px;
                        color: Theme.text-primary;
                    }
                }
            }
        }
    }
}

fn render_icon_sheet(
    theme: ThemeMode,
    high_contrast: bool,
    platform_window: &RefCell<Option<Rc<MinimalSoftwareWindow>>>,
    time: &Cell<Duration>,
    out: &Path,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let (width, height) = (400, 120);
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    *platform_window.borrow_mut() = Some(window.clone());
    let sheet = icon_sheet::IconSheet::new()?;
    let scheme = match theme {
        ThemeMode::Dark => slint::language::ColorScheme::Dark,
        _ => slint::language::ColorScheme::Light,
    };
    sheet.global::<icon_sheet::Theme>().set_color_scheme(scheme);
    sheet
        .global::<icon_sheet::Theme>()
        .set_high_contrast(high_contrast);
    window.set_size(slint::PhysicalSize::new(width, height));
    sheet.show()?;
    settle(time);
    window.request_redraw();
    let mut buffer = vec![Rgb8Pixel::default(); (width * height) as usize];
    window.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, width as usize);
    });
    sheet.hide()?;
    let name = match (theme, high_contrast) {
        (ThemeMode::Dark, true) => "icons-dark-hc.png",
        (ThemeMode::Dark, false) => "icons-dark.png",
        (_, true) => "icons-light-hc.png",
        _ => "icons-light.png",
    };
    let path = out.join(name);
    write_png(&path, width, height, &buffer)?;
    Ok(path)
}

fn write_png(
    path: &Path,
    width: u32,
    height: u32,
    buffer: &[Rgb8Pixel],
) -> Result<(), Box<dyn std::error::Error>> {
    let file = std::fs::File::create(path)?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    let bytes: Vec<u8> = buffer.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    writer.write_image_data(&bytes)?;
    writer.finish()?;
    Ok(())
}

/// Evaluates every element's geometry, which instantiates lazily created
/// `if`/`for` elements, so the element search can find them.
fn realize(ui: &MainWindow) {
    let mut count = 0;
    for _ in 0..8 {
        let all = ElementQuery::from_root(ui).match_descendants().find_all();
        for e in &all {
            let _ = e.absolute_position();
            let _ = e.size();
        }
        if all.len() == count {
            break;
        }
        count = all.len();
    }
}

fn click(ui: &MainWindow, e: &ElementHandle) {
    let p = e.absolute_position();
    let s = e.size();
    let at = LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0);
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position: at,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position: at,
        button: PointerEventButton::Left,
    });
}

fn interact(ui: &MainWindow, app: &App, interaction: Interaction, time: &Cell<Duration>) {
    match interaction {
        Interaction::None => return,
        Interaction::NavCollapsed => app.dispatch(UiEvent::NavCollapsedChanged(true)),
        Interaction::MenuOpen => {
            let profiles = ui.global::<ProfilesState>();
            if let Some(first) = profiles.get_profiles().row_data(0) {
                profiles.invoke_select_profile(first.key);
            }
            settle(time);
            realize(ui);
            if let Some(button) = ElementHandle::find_by_accessible_label(ui, "More actions")
                .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
            {
                click(ui, &button);
            }
        }
        Interaction::DropdownOpen => {
            realize(ui);
            if let Some(selector) = ElementQuery::from_root(ui)
                .match_descendants()
                .match_accessible_role(AccessibleRole::Combobox)
                .find_first()
            {
                click(ui, &selector);
            }
        }
    }
    settle(time);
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
        Size::Wide => (1920, 1080),
    };
    window.set_size(slint::PhysicalSize::new(width, height));
    ui.show()?;
    settle(time);
    interact(&ui, &_app.0, shot.interaction, time);
    window.request_redraw();
    let mut buffer = vec![Rgb8Pixel::default(); (width * height) as usize];
    window.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, width as usize);
    });
    ui.hide()?;

    let path = out.join(shot.file_name());
    write_png(&path, width, height, &buffer)?;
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
    for (theme, high_contrast) in [
        (ThemeMode::Light, false),
        (ThemeMode::Dark, false),
        (ThemeMode::Light, true),
        (ThemeMode::Dark, true),
    ] {
        let path = render_icon_sheet(theme, high_contrast, &shared.next_window, &time, &out)?;
        if path.to_string_lossy().contains(&filter) {
            println!("{}", path.display());
            count += 1;
        }
    }
    println!("{count} screenshots written to {}", out.display());
    Ok(())
}
