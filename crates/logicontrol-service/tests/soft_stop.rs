// SPDX-License-Identifier: GPL-3.0-or-later

//! The experimental soft stop: off by default (no range lock, no input
//! handle), and when on, a steering feed whose liveness follows the reader,
//! not the wheel's motion.

mod common;

use common::*;
use logicontrol_client::ControlApi;
use logicontrol_hid::testing::{FakeHid, FakeInputReader, input_report};
use logicontrol_hid::{HidDeviceInfo, HidError, HidInputReader, HidInputReport, HidInputStream};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

fn scripted() -> FakeHid {
    FakeHid {
        input: FakeInputReader::new(),
        ..FakeHid::synthetic_wheel()
    }
}

fn steering(raw: i32) -> HidInputReport {
    input_report(1, &[(0x01, 0x30, raw, 0, 1_023)], &[])
}

fn publishes(events: &[SteeringEvent]) -> Vec<i32> {
    events
        .iter()
        .filter_map(|e| match e {
            SteeringEvent::Publish(v) => Some(*v),
            SteeringEvent::Clear => None,
        })
        .collect()
}

fn soft_stop_harness(hid: FakeHid) -> (Harness, Arc<RecordingSteering>) {
    let observer = Arc::new(RecordingSteering::default());
    let harness = Builder::new(hid).soft_stop(Arc::clone(&observer)).start();
    harness.wait_ready();
    (harness, observer)
}

#[test]
fn disabled_soft_stop_opens_no_input_and_never_enables_the_lock() {
    let harness = Builder::new(scripted()).start();
    harness.wait_ready();
    harness.hid.input.push_report(steering(0));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(harness.hid.input.open_count(), 0);
    assert!(
        !harness
            .host()
            .query_coordinator(|c| c.is_range_lock_enabled())
            .unwrap()
    );
    assert!(!harness.control().broker_info().unwrap().soft_stop_enabled);
}

#[test]
fn enabled_soft_stop_feeds_normalised_samples() {
    let (harness, observer) = soft_stop_harness(scripted());
    assert!(
        harness
            .host()
            .query_coordinator(|c| c.is_range_lock_enabled())
            .unwrap()
    );
    assert!(harness.control().broker_info().unwrap().soft_stop_enabled);
    assert!(eventually(|| harness.hid.input.open_count() == 1));
    harness
        .hid
        .input
        .push_reports([steering(0), steering(1_023), steering(512)]);
    assert!(observer.wait_until(WAIT, |events| {
        let mut values = publishes(events);
        values.dedup();
        values.ends_with(&[8_200]) && values.contains(&16_383)
    }));
    let mut values = publishes(&observer.events());
    values.dedup();
    assert_eq!(&values[..3], &[0, 16_383, 8_200]);
}

#[test]
fn nothing_is_published_before_the_first_report() {
    let (harness, observer) = soft_stop_harness(scripted());
    assert!(eventually(|| harness.hid.input.open_count() == 1));
    std::thread::sleep(Duration::from_millis(200));
    assert!(publishes(&observer.events()).is_empty());
}

#[test]
fn a_healthy_but_silent_reader_keeps_republishing_the_last_position() {
    let (harness, observer) = soft_stop_harness(scripted());
    harness.hid.input.push_report(steering(1_023));
    assert!(observer.wait_until(WAIT, |e| publishes(e).contains(&16_383)));
    let before = publishes(&observer.events()).len();
    std::thread::sleep(Duration::from_millis(500));
    let events = observer.events();
    let values = publishes(&events);
    // 25 ms cadence: about 20 in 500 ms; allow for heavy CPU contention.
    assert!(
        values.len() >= before + 5,
        "only {} re-publishes",
        values.len() - before
    );
    assert!(values.iter().all(|v| *v == 16_383));
    assert!(!events.contains(&SteeringEvent::Clear));
}

#[test]
fn a_reader_error_clears_and_stops_publishing() {
    let (harness, observer) = soft_stop_harness(scripted());
    harness.hid.input.push_report(steering(0));
    harness.hid.input.push_error(HidError::NotConnected);
    assert!(observer.wait_until(WAIT, |e| e.contains(&SteeringEvent::Clear)));
    let count = observer.events().len();
    std::thread::sleep(Duration::from_millis(200));
    let events = observer.events();
    assert_eq!(events.len(), count, "published after the clear: {events:?}");
    assert_eq!(events.last(), Some(&SteeringEvent::Clear));
    assert!(eventually(|| has_diagnostic(
        harness.host(),
        "soft-stop",
        "stopped"
    )));
}

#[test]
fn detach_and_shutdown_clear_the_sink() {
    let (harness, observer) = soft_stop_harness(scripted());
    harness.hid.input.push_report(steering(300));
    assert!(observer.wait_until(WAIT, |e| !publishes(e).is_empty()));
    harness.hid.enumerator.remove_device(DFGT_PATH);
    harness.hid.notifications.trigger();
    assert!(observer.wait_until(WAIT, |e| e.last() == Some(&SteeringEvent::Clear)));
    let count = observer.events().len();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(observer.events().len(), count);

    let (mut harness, observer) = soft_stop_harness(scripted());
    harness.hid.input.push_report(steering(300));
    assert!(observer.wait_until(WAIT, |e| !publishes(e).is_empty()));
    let host = harness.shutdown();
    assert_eq!(observer.events().last(), Some(&SteeringEvent::Clear));
    assert_eq!(host.thread_stats().live(), 0);
}

#[test]
fn an_output_fault_clears_the_sink() {
    let (harness, observer) = soft_stop_harness(scripted());
    harness.hid.input.push_report(steering(300));
    assert!(observer.wait_until(WAIT, |e| !publishes(e).is_empty()));
    let mut provider = harness.provider();
    assert_eq!(
        provider.bind(DFGT_PATH),
        logicontrol_protocol::ipc::ResultCode::Ok
    );
    let handle = provider.upsert_constant(3_000).unwrap();
    harness
        .hid
        .transports
        .control(DFGT_PATH)
        .fail_next_write(HidError::NotConnected);
    let _ = provider.start(handle);
    assert!(observer.wait_until(WAIT, |e| e.contains(&SteeringEvent::Clear)));
}

/// A reader whose reads block until released, ignoring their timeout.
#[derive(Clone, Default)]
struct HungReader {
    released: Arc<(Mutex<bool>, Condvar)>,
}

impl HungReader {
    fn release(&self) {
        *self.released.0.lock().unwrap() = true;
        self.released.1.notify_all();
    }
}

struct HungStream(HungReader);

impl HidInputStream for HungStream {
    fn next_report(&mut self, _timeout: Duration) -> Result<Option<HidInputReport>, HidError> {
        let (lock, changed) = &*self.0.released;
        let released = lock.lock().unwrap();
        let _released = changed.wait_while(released, |r| !*r).unwrap();
        Err(HidError::Cancelled)
    }
}

impl HidInputReader for HungReader {
    fn open(&self, _device: &HidDeviceInfo) -> Result<Box<dyn HidInputStream>, HidError> {
        Ok(Box::new(HungStream(self.clone())))
    }
}

#[test]
fn a_hung_reader_publishes_nothing_so_the_lock_goes_stale() {
    let hid = FakeHid::synthetic_wheel();
    let reader = HungReader::default();
    let observer = Arc::new(RecordingSteering::default());
    let mut builder = Builder::new(hid).soft_stop(Arc::clone(&observer));
    // Swap in the hung reader through the harness's HID bundle.
    let clock = logicontrol_common::ManualClock::new(logicontrol_common::Micros::from_secs(1));
    let (timer, _control) = logicontrol_runtime::ManualTimer::new(clock.clone());
    let dir = tempfile::tempdir().unwrap();
    let instance = logicontrol_ipc::testing::unique_instance();
    let fake = std::mem::take(&mut builder.hid);
    let shared_clock: Arc<dyn logicontrol_common::Clock> = Arc::new(clock);
    let mut config = logicontrol_service::HostConfig::new(
        logicontrol_service::HostHid {
            enumerator: Arc::new(fake.enumerator.clone()),
            transports: Arc::new(fake.transports.clone()),
            calibration: Arc::new(fake.calibration.clone()),
            input: Arc::new(reader.clone()),
            notifications: Arc::new(fake.notifications.clone()),
        },
        dir.path(),
        Arc::clone(&shared_clock),
    );
    config.instance = Some(instance);
    config.system_info = Arc::new(logicontrol_service::StaticSystemInfo::default());
    config.version_info = Arc::new(logicontrol_store::NullVersionInfo);
    config.soft_stop = logicontrol_service::SoftStop::On {
        observer: Some(observer.clone()),
    };
    config.runtime_timing = logicontrol_service::RuntimeTiming::Custom {
        clock: shared_clock,
        timer: Box::new(timer),
    };
    config.options = test_options();
    let host = logicontrol_service::host::start(config).unwrap();
    assert!(host.wait_for_devices(WAIT, |s| s.ready));
    std::thread::sleep(Duration::from_millis(300));
    assert!(publishes(&observer.events()).is_empty());
    // Release before shutdown so the reader thread can be joined.
    reader.release();
    host.shutdown();
    assert_eq!(host.thread_stats().live(), 0);
    assert!(publishes(&observer.events()).is_empty());
}
