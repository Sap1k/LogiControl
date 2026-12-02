// SPDX-License-Identifier: GPL-3.0-or-later

//! The demo host of `--mock`, screenshots and the headless window tests.

use crate::app::HostHandler;
use crate::fake::FakeBroker;
use crate::provider::{ProviderInfo, ProviderState, SetupAction, SetupExit, SetupOutcome};
use crate::reduce::{Effect, HostEvent, PickKind, PickOutcome, UiEvent};
use crate::strings;

/// Demo host for `--mock`: starting and stopping the broker act on the fake,
/// file pickers answer with demo files, and nothing real is touched (no
/// file, registry, clipboard, browser or preferences file).
pub struct MockHost {
    /// The simulated broker that the broker effects start and stop.
    pub broker: FakeBroker,
    /// What the executable picker "chooses".
    pub executable: PickOutcome,
    /// What the import picker "chooses".
    pub import: PickOutcome,
    /// What the provider status reader "finds".
    pub provider: ProviderInfo,
    /// How a setup run "ends" (no tool is started).
    pub setup: SetupOutcome,
}

impl HostHandler for MockHost {
    fn handle(&mut self, effect: Effect, out: &mut Vec<UiEvent>) {
        match effect {
            Effect::PickFile { token, kind } => out.push(UiEvent::FilePicked {
                token,
                outcome: match kind {
                    PickKind::Executable => self.executable.clone(),
                    PickKind::ImportFile => self.import.clone(),
                },
            }),
            Effect::SaveFile { token, .. } => out.push(UiEvent::FileSaved {
                token,
                outcome: Err(strings::DEMO_SAVE_NOT_AVAILABLE.to_owned()),
            }),
            Effect::SetLaunchAtSignIn(_) => out.push(UiEvent::LaunchAtSignInResult {
                enabled: false,
                error: Some(strings::DEMO_SIGN_IN_NOT_AVAILABLE.to_owned()),
            }),
            Effect::ReadProviderStatus => {
                out.push(UiEvent::ProviderStatusRead(self.provider.clone()));
            }
            Effect::RunSetup(action) => {
                if let SetupOutcome::Finished(report) = &self.setup
                    && report.exit == SetupExit::Success
                {
                    self.provider.state = match action {
                        SetupAction::Uninstall => ProviderState::NotInstalled,
                        _ => ProviderState::Installed,
                    };
                    let ready = action != SetupAction::Uninstall;
                    for a in &mut self.provider.architectures {
                        a.ready = ready;
                    }
                    for w in &mut self.provider.wheels {
                        w.ready = ready;
                    }
                    self.provider.details.clear();
                    self.provider.foreign.clear();
                }
                out.push(UiEvent::SetupFinished(self.setup.clone()));
            }
            Effect::Exit { stop_broker } => {
                if stop_broker {
                    self.broker.set_running(false);
                }
                let _ = slint::quit_event_loop();
            }
            Effect::LaunchBroker { .. } => {
                self.broker.set_running(true);
                out.push(UiEvent::Host(HostEvent::BrokerStarted {
                    started_by_us: true,
                }));
            }
            Effect::StopBroker => {
                self.broker.set_running(false);
                out.push(UiEvent::Host(HostEvent::BrokerExited {
                    exit_code: Some(0),
                }));
            }
            // There is no tray icon to come back from: closing the window
            // ends the demo.
            Effect::HideWindow => {
                let _ = slint::quit_event_loop();
            }
            // Nothing real is touched, and the window is always shown.
            Effect::CopyToClipboard(_)
            | Effect::OpenUrl(_)
            | Effect::PersistPreferences(_)
            | Effect::ShowWindow => {}
            // Requests and timers are executed by the app, never here.
            Effect::Request { .. }
            | Effect::Safety { .. }
            | Effect::StartTimer(_)
            | Effect::StopTimer(_) => {}
        }
    }
}
