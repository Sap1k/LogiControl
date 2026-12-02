// SPDX-License-Identifier: GPL-3.0-or-later

//! The real UI state machine against the real broker service, hosted
//! in-process (`logicontrol_service::host::start`) with the synthetic fake
//! wheel from `logicontrol_hid::testing`, a temp data directory and a unique
//! IPC instance, over real named pipes through `PipeControlClient`. No
//! hardware, no production pipe names, nothing outside the temp directory.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use logicontrol_client::{ControlApi, PipeControlClient};
use logicontrol_common::{Clock, ManualClock, Micros};
use logicontrol_hid::testing::FakeHid;
use logicontrol_runtime::ManualTimer;
use logicontrol_service::{
    HostConfig, HostHandle, HostHid, HostOptions, RuntimeTiming, StaticSystemInfo, host,
};
use logicontrol_store::NullVersionInfo;
use logicontrol_ui::connection;
use logicontrol_ui::prefs::Preferences;
use logicontrol_ui::reduce::{Effect, PickKind, PickOutcome, Startup, UiEvent, reduce};
use logicontrol_ui::state::{AppState, Connection, Page, TuningTarget};
use logicontrol_ui::worker::{execute, execute_safety};
use time::UtcOffset;

const WAIT: Duration = Duration::from_secs(20);

struct Broker {
    host: Option<HostHandle>,
    instance: String,
    _dir: tempfile::TempDir,
    _hid: FakeHid,
}

impl Drop for Broker {
    fn drop(&mut self) {
        if let Some(host) = self.host.take() {
            host.shutdown();
        }
    }
}

fn options() -> HostOptions {
    let mut options = HostOptions::default();
    options.device.rescan_debounce = Duration::ZERO;
    options.device.native_mode_settle_delay = Duration::ZERO;
    options.device.native_mode_poll_interval = Duration::ZERO;
    options.device.select_timeout = Duration::from_secs(10);
    options.device.output_ready_timeout = Duration::from_secs(5);
    options.raise_priority = false;
    options.runtime_invoke_timeout = Duration::from_secs(5);
    options.emergency_stop_timeout = Duration::from_secs(5);
    options.cleanup_timeout = Duration::from_secs(10);
    options.drain_timeout = Duration::from_secs(5);
    options.runtime_shutdown_flush_timeout = Duration::from_secs(5);
    options.pump_write_timeout = Duration::from_secs(2);
    options
}

fn start_broker() -> Broker {
    let hid = FakeHid::synthetic_wheel();
    let dir = tempfile::tempdir().unwrap();
    let instance = logicontrol_ipc::testing::unique_instance();
    let clock = ManualClock::new(Micros::from_secs(1_000));
    let (timer, _control) = ManualTimer::new(clock.clone());
    let shared: Arc<dyn Clock> = Arc::new(clock);
    let mut config = HostConfig::new(
        HostHid {
            enumerator: Arc::new(hid.enumerator.clone()),
            transports: Arc::new(hid.transports.clone()),
            calibration: Arc::new(hid.calibration.clone()),
            input: Arc::new(hid.input.clone()),
            notifications: Arc::new(hid.notifications.clone()),
        },
        dir.path(),
        Arc::clone(&shared),
    );
    config.fake_hid = true;
    config.instance = Some(instance.clone());
    config.version_info = Arc::new(NullVersionInfo);
    config.system_info = Arc::new(StaticSystemInfo {
        operating_system: "Test OS".into(),
        memory_integrity_enabled: Some(true),
    });
    config.runtime_timing = RuntimeTiming::Custom {
        clock: shared,
        timer: Box::new(timer),
    };
    config.options = options();
    let host = host::start(config).expect("the broker host starts");
    assert!(
        host.wait_for_devices(WAIT, |s| s.ready),
        "synthetic wheel ready"
    );
    Broker {
        host: Some(host),
        instance: instance.as_str().to_owned(),
        _dir: dir,
        _hid: hid,
    }
}

/// Drives the reducer: requests run synchronously on the real pipe clients
/// built by the UI's own factories; host effects are recorded.
struct Driver {
    state: AppState,
    main: Box<dyn ControlApi>,
    safety: Box<dyn ControlApi>,
    host: Vec<Effect>,
}

impl Driver {
    fn new(instance: &str) -> Self {
        Self {
            state: AppState::default(),
            main: connection::main_client(Some(instance)),
            safety: connection::safety_client(Some(instance)),
            host: Vec::new(),
        }
    }

    fn send(&mut self, event: UiEvent) {
        let mut queue = VecDeque::from([event]);
        while let Some(event) = queue.pop_front() {
            for effect in reduce(&mut self.state, event) {
                match effect {
                    Effect::Request { id, request } => queue.push_back(UiEvent::Completed {
                        id,
                        result: execute(self.main.as_mut(), &request),
                    }),
                    Effect::Safety { id, request } => queue.push_back(UiEvent::Completed {
                        id,
                        result: execute_safety(self.safety.as_mut(), &request),
                    }),
                    Effect::StartTimer { .. } | Effect::StopTimer(_) => {}
                    other => self.host.push(other),
                }
            }
        }
    }

    fn refresh(&mut self) {
        self.send(UiEvent::RefreshRequested);
    }

    fn accept(&mut self) {
        let token = self
            .state
            .confirm
            .as_ref()
            .expect("confirmation")
            .token
            .clone();
        self.send(UiEvent::ConfirmAccepted(token));
    }
}

fn started(broker: &Broker) -> Driver {
    let mut d = Driver::new(&broker.instance);
    d.send(UiEvent::Started(Startup {
        now: time::OffsetDateTime::UNIX_EPOCH,
        utc_offset: UtcOffset::UTC,
        user_name: "Tester".into(),
        preferences: Preferences::default(),
        window_visible: true,
        launch_at_sign_in: false,
        auto_launch: false,
        note: None,
    }));
    d
}

#[test]
fn overview_shows_the_synthetic_wheel_ready_and_a_profile_saves() {
    let broker = start_broker();
    let mut d = started(&broker);
    assert_eq!(d.state.connection, Connection::Connected);
    let wheel = d.state.selected_wheel().expect("a selected wheel").clone();
    assert!(wheel.is_ready, "{wheel:?}");
    assert!(d.state.broker_info.as_ref().is_some_and(|i| i.fake_hid));

    // Create and save a profile through the editor.
    d.send(UiEvent::Navigate(Page::Profiles));
    assert!(d.state.profile_set().is_some(), "profile set loaded");
    d.send(UiEvent::NewProfile);
    d.send(UiEvent::BrowseExecutable);
    let token = d
        .host
        .iter()
        .rev()
        .find_map(|e| match e {
            Effect::PickFile {
                token,
                kind: PickKind::Executable,
            } => Some(*token),
            _ => None,
        })
        .expect("executable picker requested");
    d.send(UiEvent::FilePicked {
        token,
        outcome: PickOutcome::Executable {
            path: r"C:\Games\Integration\integration.exe".into(),
            product_name: Some("Integration Rally".into()),
            publisher: Some("Example".into()),
        },
    });
    d.send(UiEvent::Save(TuningTarget::Profile));
    let editor = d.state.profile_editor.as_ref().expect("editor");
    assert!(editor.id.is_some(), "saved: {:?}", editor.save);

    // The broker stored it.
    let mut check = PipeControlClient::connect(Some(
        &logicontrol_ipc::InstanceName::new(&broker.instance).unwrap(),
    ))
    .unwrap();
    let set = check.profiles(wheel.configuration_id).unwrap();
    assert!(
        set.profiles.iter().any(
            |p| p.name == "Integration Rally" && p.executable_path.ends_with("integration.exe")
        )
    );
}

#[test]
fn emergency_stop_and_confirmed_reset() {
    let broker = start_broker();
    let mut d = started(&broker);
    d.send(UiEvent::EmergencyStop);
    d.refresh();
    assert!(
        d.state
            .overview
            .as_ref()
            .is_some_and(|o| o.emergency_stop_latched),
        "latched"
    );
    d.send(UiEvent::ResetEmergencyStopRequested);
    assert!(d.state.confirm.is_some(), "reset needs a confirmation");
    d.accept();
    d.refresh();
    assert!(
        d.state
            .overview
            .as_ref()
            .is_some_and(|o| !o.emergency_stop_latched),
        "reset"
    );
}
