// SPDX-License-Identifier: GPL-3.0-or-later

//! The real host: performs every effect that is not a broker request or a
//! timer (broker process, dialogs, clipboard, links, sign-in start,
//! preferences, window, tray, provider setup). Slow work runs on worker
//! threads and comes back as `UiEvent`s through a [`Sink`].
//!
//! Each concern sits in its own module behind a small seam so tests use
//! fakes and temp directories; only [`RealHost`] wires the Windows
//! implementations together.

pub mod broker;
pub mod files;
pub mod placement;
pub mod prefs_store;
pub mod setup;
pub mod shell;
pub mod signin;
pub mod window;

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use logicontrol_ipc::InstanceName;
use slint::ComponentHandle;

use crate::MainWindow;
use crate::app::HostHandler;
use crate::prefs::Preferences;
use crate::provider::{ProviderInfo, SetupOutcome};
use crate::reduce::{Effect, HostEvent, PickOutcome, UiEvent};
use crate::state::LaunchFailure;
use crate::strings;
use crate::worker::Sink;

use broker::{BrokerChild, BrokerSystem, LaunchOutcome, StopOutcome};
use prefs_store::PrefsStore;
use setup::{SetupRunner, StatusReader};
use signin::{RunValueStore, SignIn};

/// Everything the real host needs, resolved once at startup.
pub struct HostConfig {
    /// Folder of the running executable (broker, setup and DLL lookup).
    pub exe_dir: PathBuf,
    /// The user's temp folder (setup result files).
    pub temp_dir: PathBuf,
    /// IPC instance (`LOGICONTROL_IPC_INSTANCE`), `None` = production.
    pub instance: Option<InstanceName>,
    /// Pass `--fake-hid` to a launched broker.
    pub fake_hid: bool,
    /// `LOGICONTROL_BROKER_PATH`, read once.
    pub broker_override: Option<OsString>,
    pub prefs: PrefsStore,
}

/// The broker process we started, shared with the watcher threads.
type ChildSlot = Arc<Mutex<Option<Arc<dyn BrokerChild>>>>;

pub struct RealHost {
    config: Arc<HostConfig>,
    ui: slint::Weak<MainWindow>,
    sink: Sink,
    system: Arc<dyn BrokerSystem>,
    child: ChildSlot,
    signin: Arc<Mutex<SignIn<Box<dyn RunValueStore>>>>,
    runner: Arc<dyn SetupRunner>,
    status: Arc<dyn StatusReader>,
    prefs_tx: mpsc::Sender<Preferences>,
    last_prefs: Preferences,
    /// Slint created the notification-area icon (trusted as reported).
    tray: bool,
}

impl<S: RunValueStore + ?Sized> RunValueStore for Box<S> {
    fn get(&self, name: &str) -> std::io::Result<Option<String>> {
        (**self).get(name)
    }
    fn set(&self, name: &str, value: &str) -> std::io::Result<()> {
        (**self).set(name, value)
    }
    fn delete(&self, name: &str) -> std::io::Result<()> {
        (**self).delete(name)
    }
}

impl RealHost {
    /// The production host. `prefs` are the preferences loaded at start.
    pub fn new(
        config: HostConfig,
        ui: slint::Weak<MainWindow>,
        sink: Sink,
        prefs: Preferences,
        exe_path: &std::path::Path,
    ) -> std::io::Result<Self> {
        let value_name = match &config.instance {
            Some(instance) => format!("{}.{instance}", signin::VALUE_NAME),
            None => signin::VALUE_NAME.to_owned(),
        };
        let signin = SignIn {
            store: Box::new(signin::HkcuRun) as Box<dyn RunValueStore>,
            value_name,
            command: signin::startup_command(exe_path),
        };
        let system: Arc<dyn BrokerSystem> = Arc::new(broker::RealSystem {
            instance: config.instance.clone(),
        });
        let store = config.prefs.clone();
        let (prefs_tx, prefs_rx) = mpsc::channel::<Preferences>();
        std::thread::Builder::new()
            .name("logicontrol-ui-prefs".into())
            .spawn(move || {
                while let Ok(mut prefs) = prefs_rx.recv() {
                    // Only the newest queued write matters.
                    while let Ok(newer) = prefs_rx.try_recv() {
                        prefs = newer;
                    }
                    let _ = store.save(&prefs);
                }
            })?;
        let status: Arc<dyn StatusReader> = Arc::new(setup::SystemStatusReader {
            app_dir: config.exe_dir.clone(),
        });
        Ok(Self {
            config: Arc::new(config),
            ui,
            sink,
            system,
            child: Arc::new(Mutex::new(None)),
            signin: Arc::new(Mutex::new(signin)),
            runner: Arc::new(setup::ElevatedRunner),
            status,
            prefs_tx,
            last_prefs: prefs,
            tray: true,
        })
    }

    /// Records whether the tray icon exists. Without one, closing the window
    /// minimises it instead of hiding it.
    pub fn set_tray_available(&mut self, available: bool) {
        self.tray = available;
    }

    /// Reads the launch-at-sign-in state off the UI thread and reports it.
    pub fn read_sign_in(&self) {
        let signin = Arc::clone(&self.signin);
        let sink = self.sink.clone();
        let reporter = sink.clone();
        let failed = background(
            "signin",
            move || {
                let result = signin
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_enabled();
                reporter(UiEvent::LaunchAtSignInResult {
                    enabled: result.as_ref().is_ok_and(|on| *on),
                    error: None,
                });
            },
            // Reported like a failed read.
            |_| UiEvent::LaunchAtSignInResult {
                enabled: false,
                error: None,
            },
        );
        if let Some(event) = failed {
            sink(event);
        }
    }

    fn owner(&self) -> files::Owner {
        files::Owner(self.ui.upgrade().and_then(|ui| window::hwnd(&ui)))
    }

    fn launch(&self, soft_stop: bool) -> Option<UiEvent> {
        let system = Arc::clone(&self.system);
        let child_slot = Arc::clone(&self.child);
        let sink = self.sink.clone();
        let config = &self.config;
        let candidates = broker::broker_candidates(config.broker_override.clone(), &config.exe_dir);
        let args = broker::broker_args(config.fake_hid, soft_stop, config.instance.as_ref());
        let first = candidates
            .first()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        let work =
            move || match broker::launch(&*system, &candidates, &args, broker::LAUNCH_TIMEOUT) {
                LaunchOutcome::Attached => {
                    sink(UiEvent::Host(HostEvent::BrokerStarted {
                        started_by_us: false,
                    }));
                }
                LaunchOutcome::Started(child) => {
                    *child_slot.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some(Arc::clone(&child));
                    sink(UiEvent::Host(HostEvent::BrokerStarted {
                        started_by_us: true,
                    }));
                    watch(child, child_slot, sink);
                }
                LaunchOutcome::Failed(failure) => {
                    sink(UiEvent::Host(HostEvent::BrokerLaunchFailed(failure)));
                }
            };
        background("broker-launch", work, |error| {
            UiEvent::Host(HostEvent::BrokerLaunchFailed(LaunchFailure {
                executable_path: first,
                exit_code: None,
                error: strings::broker_spawn_failed(&error),
            }))
        })
    }

    fn stop(&self) -> Option<UiEvent> {
        let system = Arc::clone(&self.system);
        let child = self
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let sink = self.sink.clone();
        let work = move || match broker::stop(&*system, child.as_ref(), broker::STOP_TIMEOUT) {
            // Our own broker's exit is reported by its watcher.
            StopOutcome::Exited(code) if child.is_none() => {
                sink(UiEvent::Host(HostEvent::BrokerExited { exit_code: code }));
            }
            StopOutcome::Exited(_) => {}
            StopOutcome::Forced => sink(UiEvent::Host(HostEvent::BrokerStopForced)),
            StopOutcome::Failed(detail) => {
                sink(UiEvent::Host(HostEvent::BrokerStopFailed(detail)));
            }
        };
        background("broker-stop", work, |error| {
            UiEvent::Host(HostEvent::BrokerStopFailed(error))
        })
    }

    fn exit(&self, stop_broker: bool) {
        if let Some(ui) = self.ui.upgrade() {
            let _ = ui.hide();
        }
        let system = Arc::clone(&self.system);
        let child = self
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let store = self.config.prefs.clone();
        let prefs = self.last_prefs.clone();
        let finish = move || {
            let _ = store.save(&prefs);
            if stop_broker {
                // Bounded: Shutdown, wait, and kill only a broker we started.
                let _ = broker::stop(&*system, child.as_ref(), broker::STOP_TIMEOUT);
            }
            let _ = slint::invoke_from_event_loop(|| {
                let _ = slint::quit_event_loop();
            });
        };
        // Without a thread the same bounded work runs here (the window is
        // hidden already), so Exit always ends the process.
        if spawn("exit", finish.clone()).is_err() {
            finish();
        }
    }

    fn show_window(&self, out: &mut Vec<UiEvent>) {
        if let Some(ui) = self.ui.upgrade() {
            window::activate(&ui);
            out.push(UiEvent::WindowVisibilityChanged(true));
        }
    }

    fn hide_window(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if self.tray {
            let _ = ui.hide();
        } else {
            // Slint reported that it could not create the tray icon: keep
            // the window reachable from the taskbar.
            window::minimize(&ui);
        }
    }
}

/// Watches a broker we started and reports its exit. Without a watcher
/// thread the exit is still noticed: the next overview poll finds no broker.
fn watch(child: Arc<dyn BrokerChild>, slot: ChildSlot, sink: Sink) {
    let _ = spawn("broker-watch", move || {
        let code = loop {
            match child.wait_timeout(Duration::from_secs(3600)) {
                Ok(Some(code)) => break Some(code),
                Ok(None) => continue,
                Err(_) => break None,
            }
        };
        let mut current = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if current.as_ref().is_some_and(|c| Arc::ptr_eq(c, &child)) {
            *current = None;
        }
        drop(current);
        sink(UiEvent::Host(HostEvent::BrokerExited { exit_code: code }));
    });
}

/// Starts `work` on a new thread named `logicontrol-ui-<name>`.
fn spawn(name: &str, work: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name(format!("logicontrol-ui-{name}"))
        .spawn(work)
        .map(drop)
}

/// Starts `work`, which reports its outcome as an event, on a new thread. If
/// the thread cannot start, returns the event `failed` builds from the
/// error: what the work reports when it fails, so the reducer never waits
/// for a completion that cannot come.
fn background(
    name: &str,
    work: impl FnOnce() + Send + 'static,
    failed: impl FnOnce(String) -> UiEvent,
) -> Option<UiEvent> {
    spawn(name, work)
        .err()
        .map(|error| failed(error.to_string()))
}

impl HostHandler for RealHost {
    fn handle(&mut self, effect: Effect, out: &mut Vec<UiEvent>) {
        let failed = match effect {
            Effect::PickFile { token, kind } => {
                let owner = self.owner();
                let sink = self.sink.clone();
                let work = move || {
                    let outcome = files::pick(owner, kind);
                    sink(UiEvent::FilePicked { token, outcome });
                };
                background("pick", work, |error| UiEvent::FilePicked {
                    token,
                    outcome: PickOutcome::Failed(error),
                })
            }
            Effect::SaveFile {
                token,
                kind,
                suggested_name,
                bytes,
            } => {
                let owner = self.owner();
                let sink = self.sink.clone();
                let work = move || {
                    let outcome = match files::save(owner, kind, &suggested_name, &bytes) {
                        Ok(Some(path)) => Ok(path),
                        // Cancelled: an empty error is ignored by the reducer.
                        Ok(None) => Err(String::new()),
                        Err(error) => Err(error),
                    };
                    sink(UiEvent::FileSaved { token, outcome });
                };
                background("save", work, |error| UiEvent::FileSaved {
                    token,
                    outcome: Err(error),
                })
            }
            Effect::CopyToClipboard(text) => {
                let _ = shell::copy_text(&text);
                None
            }
            Effect::OpenUrl(url) => {
                let _ = shell::open_url(&url);
                None
            }
            Effect::LaunchBroker { soft_stop } => self.launch(soft_stop),
            Effect::StopBroker => self.stop(),
            Effect::SetLaunchAtSignIn(enabled) => {
                let signin = Arc::clone(&self.signin);
                let sink = self.sink.clone();
                let work = move || {
                    let result = signin
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .set_enabled(enabled);
                    sink(match result {
                        Ok(now) => UiEvent::LaunchAtSignInResult {
                            enabled: now,
                            error: None,
                        },
                        Err(error) => UiEvent::LaunchAtSignInResult {
                            enabled: !enabled,
                            error: Some(strings::sign_in_failed(&error.to_string())),
                        },
                    });
                };
                background("signin", work, |error| UiEvent::LaunchAtSignInResult {
                    enabled: !enabled,
                    error: Some(strings::sign_in_failed(&error)),
                })
            }
            Effect::PersistPreferences(prefs) => {
                self.last_prefs = prefs.clone();
                let _ = self.prefs_tx.send(prefs);
                None
            }
            Effect::ShowWindow => {
                self.show_window(out);
                None
            }
            Effect::HideWindow => {
                self.hide_window();
                None
            }
            Effect::Exit { stop_broker } => {
                self.exit(stop_broker);
                None
            }
            Effect::ReadProviderStatus => {
                let reader = Arc::clone(&self.status);
                let sink = self.sink.clone();
                let work = move || sink(UiEvent::ProviderStatusRead(reader.read()));
                background("provider-status", work, |error| {
                    UiEvent::ProviderStatusRead(ProviderInfo::unknown(
                        strings::PROVIDER_STATUS_UNREAD,
                        error,
                    ))
                })
            }
            Effect::RunSetup(action) => {
                let runner = Arc::clone(&self.runner);
                let config = Arc::clone(&self.config);
                let sink = self.sink.clone();
                let work = move || {
                    let outcome =
                        setup::run_setup(&*runner, &config.exe_dir, &config.temp_dir, action);
                    sink(UiEvent::SetupFinished(outcome));
                };
                background("setup", work, |error| {
                    UiEvent::SetupFinished(SetupOutcome::LaunchFailed(error))
                })
            }
            // Requests and timers are executed by the app, never here.
            Effect::Request { .. }
            | Effect::Safety { .. }
            | Effect::StartTimer(_)
            | Effect::StopTimer(_) => None,
        };
        out.extend(failed);
    }
}
