// SPDX-License-Identifier: GPL-3.0-or-later

//! Named demo situations for `--mock`, screenshots and headless tests. Each
//! scenario scripts a [`FakeBroker`] (and, where needed, feeds the events a
//! user or the host would raise); the full state machine does the rest.

use std::rc::Rc;
use std::time::Duration;

use logicontrol_common::DeviceId;
use logicontrol_protocol::model::{WheelIdentityStatus, WheelModel};
use time::{OffsetDateTime, UtcOffset};

use crate::app::{App, Backend, MockHost, StubHost};
use crate::document;
use crate::fake::{FakeBroker, FakeWheel, demo};
use crate::prefs::{Preferences, ThemeMode};
use crate::provider::{
    ArchitectureLine, ChangeAction, ChangeGroup, KeyLocation, ProviderInfo, ProviderState,
    SetupAction, SetupChange, SetupConflict, SetupExit, SetupOutcome, SetupReport, WheelLine,
};
use crate::reduce::{HostEvent, PickOutcome, Startup, UiEvent};
use crate::state::{LaunchFailure, Page};
use crate::{MainWindow, strings};

/// Which situation to show. Every page renders in every scenario.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    /// Driving Force GT ready and active, a game connected.
    Ready,
    /// Driving Force Pro active (manual selection): discrete range control.
    DrivingForcePro,
    BrokerStopped,
    /// LogiControl tried to start the broker and it exited.
    LaunchFailed,
    /// Broker running, no wheel connected or saved.
    NoWheel,
    /// Waiting for the broker's first answer.
    Loading,
    EmergencyStop,
    /// A connection matches two saved wheels; inline validation errors shown.
    Conflict,
    /// Ready, with the profile import preview dialog open.
    ImportPreview,
    /// Emergency Stop latched, with the reset confirmation open.
    ConfirmDialog,
    /// Just unzipped: the force-feedback provider is not installed.
    FirstRun,
    /// First run with the install confirmation open.
    InstallConfirm,
    /// The user declined the Windows permission prompt during install.
    SetupDeclined,
    /// The provider is registered from a folder that moved: Repair.
    ProviderRepair,
    /// Another provider is registered for the wheels: Replace.
    ProviderForeign,
    /// The provider status could not be read: Retry, with the details open.
    ProviderUnknown,
    /// First run with the install confirmation open and "What will change"
    /// expanded.
    InstallConfirmDetails,
    /// Another provider registered, the Replace confirmation open and expanded.
    ReplaceConfirm,
    /// An install finished; the details view is open with the written group
    /// expanded.
    SetupResult,
    /// An install failed part-way; the details view is open with the
    /// technical log expanded.
    SetupFailed,
}

/// How a launched scenario executes requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Execution {
    /// On worker threads (the interactive `--mock` app).
    Threaded,
    /// Synchronously on the UI thread (headless tests, screenshots).
    Inline,
}

/// Wall clock used by scenarios, so screenshots are reproducible.
pub const DEMO_NOW: OffsetDateTime = time::macros::datetime!(2026-11-28 14:45:00 UTC);

impl Scenario {
    pub const ALL: [Scenario; 20] = [
        Scenario::Ready,
        Scenario::DrivingForcePro,
        Scenario::BrokerStopped,
        Scenario::LaunchFailed,
        Scenario::NoWheel,
        Scenario::Loading,
        Scenario::EmergencyStop,
        Scenario::Conflict,
        Scenario::ImportPreview,
        Scenario::ConfirmDialog,
        Scenario::FirstRun,
        Scenario::InstallConfirm,
        Scenario::SetupDeclined,
        Scenario::ProviderRepair,
        Scenario::ProviderForeign,
        Scenario::ProviderUnknown,
        Scenario::InstallConfirmDetails,
        Scenario::ReplaceConfirm,
        Scenario::SetupResult,
        Scenario::SetupFailed,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Scenario::Ready => "ready",
            Scenario::DrivingForcePro => "dfp",
            Scenario::BrokerStopped => "broker-stopped",
            Scenario::LaunchFailed => "launch-failed",
            Scenario::NoWheel => "no-wheel",
            Scenario::Loading => "loading",
            Scenario::EmergencyStop => "emergency-stop",
            Scenario::Conflict => "conflict",
            Scenario::ImportPreview => "import-preview",
            Scenario::ConfirmDialog => "confirm",
            Scenario::FirstRun => "first-run",
            Scenario::InstallConfirm => "install-confirm",
            Scenario::SetupDeclined => "setup-declined",
            Scenario::ProviderRepair => "provider-repair",
            Scenario::ProviderForeign => "provider-foreign",
            Scenario::ProviderUnknown => "provider-unknown",
            Scenario::InstallConfirmDetails => "install-confirm-details",
            Scenario::ReplaceConfirm => "replace-confirm",
            Scenario::SetupResult => "setup-result",
            Scenario::SetupFailed => "setup-failed",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.name() == name)
    }

    /// What the simulated provider status reader reports.
    pub fn provider(self) -> ProviderInfo {
        match self {
            Scenario::FirstRun
            | Scenario::InstallConfirm
            | Scenario::InstallConfirmDetails
            | Scenario::SetupDeclined
            | Scenario::SetupResult
            | Scenario::SetupFailed => demo_provider(ProviderState::NotInstalled),
            Scenario::ProviderRepair => demo_provider(ProviderState::NeedsRepair),
            Scenario::ProviderForeign | Scenario::ReplaceConfirm => {
                demo_provider(ProviderState::ForeignProvider)
            }
            Scenario::ProviderUnknown => demo_provider(ProviderState::Unknown),
            _ => demo_provider(ProviderState::Installed),
        }
    }

    /// How a simulated setup run ends.
    pub fn setup_outcome(self) -> SetupOutcome {
        match self {
            Scenario::SetupDeclined => SetupOutcome::Declined,
            Scenario::SetupFailed => SetupOutcome::Finished(demo_failed_report()),
            _ => SetupOutcome::Finished(demo_install_report()),
        }
    }

    /// The simulated broker for this scenario.
    pub fn broker(self) -> FakeBroker {
        match self {
            Scenario::DrivingForcePro => {
                let fake = FakeBroker::with_wheels(vec![
                    FakeWheel {
                        info: demo::dfp(true),
                        default: demo::default_tuning(WheelModel::DrivingForcePro),
                        profiles: demo::profiles(demo::DFP_CONFIG, 200)
                            .into_iter()
                            .take(2)
                            .collect(),
                    },
                    FakeWheel {
                        info: demo::dfgt(false),
                        default: demo::default_tuning(WheelModel::DrivingForceGT),
                        profiles: demo::profiles(demo::DFGT_CONFIG, 900),
                    },
                    FakeWheel {
                        info: demo::g27(),
                        default: demo::default_tuning(WheelModel::G27),
                        profiles: Vec::new(),
                    },
                ]);
                fake.select_manual(DeviceId::new(5));
                fake
            }
            Scenario::NoWheel => FakeBroker::new(),
            Scenario::Conflict => {
                let mut ghost = demo::dfgt(false);
                ghost.configuration_id = demo::DFGT_GHOST_CONFIG;
                ghost.display_name = "Driving Force GT (2)".into();
                let fake = FakeBroker::with_wheels(vec![
                    FakeWheel {
                        info: demo::dfgt(true),
                        default: demo::default_tuning(WheelModel::DrivingForceGT),
                        profiles: demo::profiles(demo::DFGT_CONFIG, 900),
                    },
                    FakeWheel {
                        info: ghost,
                        default: demo::default_tuning(WheelModel::DrivingForceGT),
                        profiles: Vec::new(),
                    },
                    FakeWheel {
                        info: demo::g27(),
                        default: demo::default_tuning(WheelModel::G27),
                        profiles: Vec::new(),
                    },
                ]);
                fake.set_identity(demo::DFGT_CONFIG, WheelIdentityStatus::Conflicting);
                fake
            }
            _ => {
                let fake = FakeBroker::demo();
                match self {
                    Scenario::Ready | Scenario::ImportPreview => {
                        fake.add_provider_session("Assetto Corsa", demo::AC_EXE)
                    }
                    Scenario::BrokerStopped | Scenario::LaunchFailed => fake.set_running(false),
                    Scenario::EmergencyStop | Scenario::ConfirmDialog => {
                        fake.latch_emergency_stop()
                    }
                    _ => {}
                }
                fake
            }
        }
    }
}

/// Startup parameters for demo runs.
pub fn demo_startup(theme: ThemeMode) -> Startup {
    Startup {
        now: DEMO_NOW,
        utc_offset: UtcOffset::UTC,
        user_name: "Example".into(),
        preferences: Preferences {
            theme_mode: theme,
            ..Preferences::default()
        },
        window_visible: true,
        launch_at_sign_in: false,
        auto_launch: false,
        note: None,
    }
}

/// Starts the state machine on `ui` for `scenario`, opens `page` and plays
/// the scenario's script. Returns the app and its simulated broker.
pub fn launch(
    ui: &MainWindow,
    scenario: Scenario,
    page: Page,
    theme: ThemeMode,
    execution: Execution,
) -> std::io::Result<(App, FakeBroker)> {
    let fake = scenario.broker();
    let backend = match (scenario, execution) {
        (Scenario::Loading, _) => Backend::Silent,
        (_, Execution::Inline) => Backend::Inline {
            main: Box::new(fake.connect()),
            safety: Box::new(fake.connect()),
        },
        (_, Execution::Threaded) => Backend::Threaded {
            main: fake.factory(),
            safety: fake.factory(),
        },
    };
    let executable = if scenario == Scenario::Conflict {
        // Another profile's executable: shows the duplicate-executable error.
        PickOutcome::Executable {
            path: r"D:\Games\rFactor 2\Bin64\rFactor2.exe".into(),
            product_name: Some("rFactor 2".into()),
            publisher: Some("Studio 397".into()),
        }
    } else {
        PickOutcome::Executable {
            path: r"C:\Games\Demo Rally\demorally.exe".into(),
            product_name: Some("Demo Rally".into()),
            publisher: Some("Example Studio".into()),
        }
    };
    let host = MockHost {
        broker: fake.clone(),
        stub: StubHost,
        provider: scenario.provider(),
        setup: scenario.setup_outcome(),
        executable,
        import: PickOutcome::ImportFile {
            file_name: "logicontrol-profiles-driving-force-gt.json".into(),
            bytes: document::export_bytes(&demo::import_document(WheelModel::DrivingForceGT)),
        },
    };
    let start = std::time::Instant::now();
    let clock = Rc::new(move || DEMO_NOW + Duration::from_secs(start.elapsed().as_secs()));
    let app = App::new(ui, backend, Box::new(host), clock)?;
    app.start(demo_startup(theme));
    if scenario == Scenario::LaunchFailed {
        app.dispatch(UiEvent::Host(HostEvent::BrokerLaunchFailed(
            LaunchFailure {
                executable_path: r"C:\Program Files\LogiControl\logicontrol-broker.exe".into(),
                exit_code: Some(0xC000_0135),
                error: strings::DEMO_LAUNCH_ERROR.into(),
            },
        )));
    }
    app.dispatch(UiEvent::Navigate(page));
    script(&app, scenario, page);
    Ok((app, fake))
}

fn script(app: &App, scenario: Scenario, page: Page) {
    match scenario {
        Scenario::Conflict if page == Page::Profiles => {
            app.dispatch(UiEvent::NameEdited(
                "Assetto Corsa — wet weather setup for long endurance races at night with a name that is far too long for the limit of one hundred and twenty-eight characters".into(),
            ));
            // The demo picker answers with another profile's executable.
            app.dispatch(UiEvent::BrowseExecutable);
        }
        Scenario::ImportPreview => {
            if page != Page::Profiles {
                app.dispatch(UiEvent::Navigate(Page::Profiles));
            }
            // The demo picker answers with `demo::import_document`.
            app.dispatch(UiEvent::ImportProfiles);
            if page != Page::Profiles {
                app.dispatch(UiEvent::Navigate(page));
            }
        }
        Scenario::ConfirmDialog => app.dispatch(UiEvent::ResetEmergencyStopRequested),
        Scenario::InstallConfirm => app.dispatch(UiEvent::ProviderAction(SetupAction::Install)),
        Scenario::InstallConfirmDetails => {
            app.dispatch(UiEvent::ProviderAction(SetupAction::Install));
            app.dispatch(UiEvent::ConfirmDetailsExpanded(true));
        }
        Scenario::ReplaceConfirm => {
            app.dispatch(UiEvent::ProviderAction(SetupAction::Replace));
            app.dispatch(UiEvent::ConfirmDetailsExpanded(true));
        }
        Scenario::SetupDeclined | Scenario::SetupResult | Scenario::SetupFailed => {
            app.dispatch(UiEvent::ProviderAction(SetupAction::Install));
            let token = app.state().confirm.as_ref().map(|c| c.token.clone());
            if let Some(token) = token {
                app.dispatch(UiEvent::ConfirmAccepted(token));
            }
            match scenario {
                Scenario::SetupResult => {
                    app.dispatch(UiEvent::ProviderDetailsOpen(true));
                    app.dispatch(UiEvent::ProviderGroupToggled(
                        ChangeGroup::Written.key().into(),
                    ));
                }
                Scenario::SetupFailed => {
                    app.dispatch(UiEvent::ProviderDetailsOpen(true));
                    app.dispatch(UiEvent::ProviderLogExpanded(true));
                }
                _ => {}
            }
        }
        Scenario::ProviderUnknown => app.dispatch(UiEvent::ProviderDetailsOpen(true)),
        _ => {}
    }
}

/// A provider report like the one `logicontrol-setup` writes for `state`.
pub fn demo_provider(state: ProviderState) -> ProviderInfo {
    let ready = state == ProviderState::Installed;
    let folder = r"C:\Users\Example\Downloads\LogiControl";
    let architectures = if state == ProviderState::Unknown {
        Vec::new()
    } else {
        vec![
            ArchitectureLine {
                bits: 64,
                ready,
                summary: format!("64-bit games: ready (using {folder}\\LogiControl.Ffb.x64.dll)."),
            },
            ArchitectureLine {
                bits: 32,
                ready,
                summary: format!("32-bit games: ready (using {folder}\\LogiControl.Ffb.x86.dll)."),
            },
        ]
    };
    let wheels = if state == ProviderState::Unknown {
        Vec::new()
    } else {
        [
            ("Driving Force Pro", "C298"),
            ("G25", "C299"),
            ("Driving Force GT", "C29A"),
            ("G27", "C29B"),
        ]
        .into_iter()
        .map(|(model, pid)| WheelLine {
            model: model.into(),
            product_id: pid.into(),
            ready,
        })
        .collect()
    };
    let (summary, details, foreign) = match state {
        ProviderState::NotInstalled => (
            "The LogiControl force-feedback provider is not installed.".to_owned(),
            Vec::new(),
            Vec::new(),
        ),
        ProviderState::Installed => (
            "The LogiControl force-feedback provider is installed for 64-bit and 32-bit games and all four wheel modes.".to_owned(),
            Vec::new(),
            Vec::new(),
        ),
        ProviderState::NeedsRepair => (
            "The LogiControl force-feedback provider is installed but needs repair.".to_owned(),
            vec![format!(
                r"The x64 provider is registered at C:\Tools\LogiControl\LogiControl.Ffb.x64.dll, but this copy of LogiControl has it at {folder}\LogiControl.Ffb.x64.dll (the app folder was probably moved or updated)."
            )],
            Vec::new(),
        ),
        ProviderState::ForeignProvider => (
            "Another force-feedback registration is in the way; installing LogiControl's provider will replace it after you confirm, and uninstalling puts it back.".to_owned(),
            Vec::new(),
            vec![
                "Force feedback for the Driving Force GT (all users) is currently handled by another provider (CLSID {A1B2C3D4-0000-4000-8000-123456789ABC}). Installing replaces it after you agree; it is backed up first and put back on uninstall.".to_owned(),
            ],
        ),
        ProviderState::Unknown => (
            "LogiControl cannot tell whether the force-feedback provider is installed, because the registry could not be read.".to_owned(),
            vec!["Access is denied. (os error 5)".to_owned()],
            Vec::new(),
        ),
    };
    ProviderInfo {
        state,
        summary,
        details,
        architectures,
        wheels,
        foreign,
    }
}

const DEMO_FOLDER: &str = r"C:\Users\Example\Downloads\LogiControl";
const DEMO_STATE: &str = r"C:\ProgramData\LogiControl\Setup";

fn demo_change(action: ChangeAction, key: KeyLocation, name: Option<&str>) -> SetupChange {
    SetupChange {
        action,
        key,
        name: name.map(str::to_owned),
        reason: None,
    }
}

/// The changes a real install writes: the COM server in both registry
/// views, then the force-feedback entries of every wheel mode in HKLM and
/// HKCU.
fn demo_install_changes() -> Vec<SetupChange> {
    use logicontrol_protocol::provider_registry::{PROVIDER_CLSID_STRING, SUPPORTED_PRODUCT_IDS};
    use logicontrol_setup::value::{Hive, View};
    let mut changes = Vec::new();
    for view in [View::Bits64, View::Bits32] {
        let server = KeyLocation::new(
            Hive::LocalMachine,
            view,
            format!(r"SOFTWARE\Classes\CLSID\{PROVIDER_CLSID_STRING}\InprocServer32"),
        );
        changes.push(demo_change(ChangeAction::CreatedKey, server.clone(), None));
        changes.push(demo_change(
            ChangeAction::WroteValue,
            server.clone(),
            Some(""),
        ));
        changes.push(demo_change(
            ChangeAction::WroteValue,
            server,
            Some("ThreadingModel"),
        ));
    }
    for hive in [Hive::LocalMachine, Hive::CurrentUser] {
        for pid in SUPPORTED_PRODUCT_IDS {
            let key = KeyLocation::new(
                hive,
                View::Bits64,
                format!(
                    r"SYSTEM\CurrentControlSet\Control\MediaProperties\PrivateProperties\Joystick\OEM\VID_046D&PID_{pid:04X}\OEMForceFeedback"
                ),
            );
            changes.push(demo_change(
                ChangeAction::WroteValue,
                key.clone(),
                Some("CLSID"),
            ));
            changes.push(demo_change(
                ChangeAction::WroteValue,
                key,
                Some("Attributes"),
            ));
        }
    }
    changes
}

/// A successful install as `logicontrol-setup --result-file` reports it.
pub fn demo_install_report() -> SetupReport {
    let mut report = SetupReport::new(
        SetupExit::Success,
        format!(
            r"The LogiControl force-feedback provider is installed for 64-bit games ({DEMO_FOLDER}\LogiControl.Ffb.x64.dll) and 32-bit games ({DEMO_FOLDER}\LogiControl.Ffb.x86.dll)."
        ),
        vec![
            "It is registered for the Driving Force GT, G27, G25, Driving Force Pro wheel modes, for all users and for this user account.".into(),
            "20 registry values were written and 2 new registry keys were created.".into(),
            format!(
                r"The earlier state of every entry is saved in {DEMO_STATE}\backup-20261128T144500Z.json; uninstall uses it to put things back as they were."
            ),
        ],
    );
    report.changes = demo_install_changes();
    report.backup = Some(format!(r"{DEMO_STATE}\backup-20261128T144500Z.json"));
    report.manifest = Some(format!(r"{DEMO_STATE}\manifest.json"));
    report.x64_dll = Some(format!(r"{DEMO_FOLDER}\LogiControl.Ffb.x64.dll"));
    report.x86_dll = Some(format!(r"{DEMO_FOLDER}\LogiControl.Ffb.x86.dll"));
    report
}

/// An install that failed part-way and could not undo everything.
pub fn demo_failed_report() -> SetupReport {
    let mut report = SetupReport::new(
        SetupExit::RollbackFailed,
        "Installation failed part-way and its changes could not all be undone; the registry may be partly changed.",
        vec![
            r"The step that failed: writing HKCU\SYSTEM\CurrentControlSet\Control\MediaProperties\PrivateProperties\Joystick\OEM\VID_046D&PID_C29A\OEMForceFeedback CLSID: Access is denied. (os error 5).".into(),
            r"Could not undo: deleting HKLM\SOFTWARE\Classes\CLSID\{32FC17A4-0050-419A-BB41-59B228B5CFF4}\InprocServer32 (32-bit view): Access is denied. (os error 5).".into(),
            format!(
                r"The earlier state is saved in {DEMO_STATE}\backup-20261128T144500Z.json and the attempted changes are listed in {DEMO_STATE}\manifest.json. Running uninstall removes what was written and puts the saved state back."
            ),
        ],
    );
    report.errors = vec![
        "RegSetValueExW failed with 0x80070005 (Access is denied.)".into(),
        "RegDeleteKeyExW failed with 0x80070005 (Access is denied.)".into(),
    ];
    report.conflicts = vec![SetupConflict {
        stale: true,
        explanation: r"An old LogiControl entry points at C:\Tools\LogiControl\LogiControl.Ffb.x64.dll, which no longer exists.".into(),
    }];
    report.backup = Some(format!(r"{DEMO_STATE}\backup-20261128T144500Z.json"));
    report.manifest = Some(format!(r"{DEMO_STATE}\manifest.json"));
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scenario_names_round_trip() {
        for scenario in Scenario::ALL {
            assert_eq!(Scenario::parse(scenario.name()), Some(scenario));
        }
        assert_eq!(Scenario::parse("nope"), None);
    }
}
