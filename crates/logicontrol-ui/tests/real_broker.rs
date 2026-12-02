// SPDX-License-Identifier: GPL-3.0-or-later

//! The real UI state machine against the real broker service, hosted
//! in-process (`logicontrol_service::host::start`) with the synthetic fake
//! wheel from `logicontrol_hid::testing`, a temp data directory and a unique
//! IPC instance, over real named pipes through `PipeControlClient`. No
//! hardware, no production pipe names, nothing outside the temp directory.

use std::sync::Arc;
use std::time::Duration;

use logicontrol_client::{ControlApi, PipeControlClient};
use logicontrol_common::{Clock, ManualClock, Micros};
use logicontrol_hid::testing::FakeHid;
use logicontrol_ipc::InstanceName;
use logicontrol_runtime::ManualTimer;
use logicontrol_service::{
    HostConfig, HostHandle, HostHid, HostOptions, RuntimeTiming, StaticSystemInfo, host,
};
use logicontrol_store::NullVersionInfo;
use logicontrol_ui::connection;
use logicontrol_ui::harness::Harness;
use logicontrol_ui::reduce::{PickKind, PickOutcome, UiEvent};
use logicontrol_ui::state::{Connection, Page, TuningTarget};

const WAIT: Duration = Duration::from_secs(20);

struct Broker {
    host: Option<HostHandle>,
    instance: InstanceName,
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
        instance,
        _dir: dir,
        _hid: hid,
    }
}

/// The reducer, started, with its requests run synchronously on the real
/// pipe clients built by the UI's own factories; host effects are recorded.
fn started(broker: &Broker) -> Harness<PipeControlClient> {
    let instance = Some(&broker.instance);
    let mut h = Harness::with_clients(
        connection::main_client(instance).unwrap(),
        connection::safety_client(instance).unwrap(),
    );
    h.start();
    h
}

fn accept(h: &mut Harness<PipeControlClient>) {
    let token = h.confirm_token().expect("confirmation");
    h.send(UiEvent::ConfirmAccepted(token));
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
        .last_pick(PickKind::Executable)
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
    let mut check = PipeControlClient::connect(Some(&broker.instance)).unwrap();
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
    d.send(UiEvent::RefreshRequested);
    assert!(
        d.state
            .overview
            .as_ref()
            .is_some_and(|o| o.emergency_stop_latched),
        "latched"
    );
    d.send(UiEvent::ResetEmergencyStopRequested);
    assert!(d.state.confirm.is_some(), "reset needs a confirmation");
    accept(&mut d);
    d.send(UiEvent::RefreshRequested);
    assert!(
        d.state
            .overview
            .as_ref()
            .is_some_and(|o| !o.emergency_stop_latched),
        "reset"
    );
}
