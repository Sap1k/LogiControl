// SPDX-License-Identifier: GPL-3.0-or-later

//! Scenario 8: the experimental soft stop end to end. Scripted steering
//! reports (the wheel's Generic Desktop X, logical 0..=1023) go through the
//! broker's steering feed into the coordinator's range lock; the boundary
//! force is asserted on the wire. Its sign and feel are unverified on
//! hardware; these tests pin the documented convention: the stop pushes
//! back towards centre, replacing the game's force. The steering axis
//! increases to the right and a positive force turns the wheel right
//! (hardware observation, 2026-11-29), so the low raw end (wheel fully left)
//! produces a positive force, a wire byte below 0x80, and the high raw end a
//! negative force, a byte above 0x80. The legacy code had the opposite sign.

mod common;

use common::*;
use logicontrol_client::ControlApi;
use logicontrol_common::Micros;
use logicontrol_engine::RangeLockState;
use logicontrol_hid::HidError;
use logicontrol_hid::HidInputReport;
use logicontrol_hid::testing::{FakeEnumerator, FakeHid, FakeInputReader, devices, input_report};
use logicontrol_protocol::control::{SetWheelDefaultRequest, WheelTuningSettings};
use logicontrol_protocol::{FirmwareSlotOperation, WheelModel};
use std::sync::Arc;
use std::time::Duration;

const BOUNDARY: i32 = 3_000;
/// Force at the low raw end (wheel fully left): pushes right, towards centre.
const LOW_END_PUSH: i32 = BOUNDARY;
/// Force at the high raw end (wheel fully right): pushes left, towards centre.
const HIGH_END_PUSH: i32 = -BOUNDARY;

fn steering(raw: i32) -> HidInputReport {
    input_report(1, &[(0x01, 0x30, raw, 0, 1_023)], &[])
}

fn scripted_dfgt() -> (FakeHid, String) {
    let device = devices::native(WheelModel::DrivingForceGT, "e2e-soft-stop");
    let path = device.path.clone();
    (
        FakeHid {
            enumerator: FakeEnumerator::with_devices(vec![device]),
            input: FakeInputReader::new(),
            ..FakeHid::new()
        },
        path,
    )
}

/// Sets the wheel default to 540 degrees with soft stop at 30 % (the lock only
/// engages below 900 degrees) and waits for the range report.
fn narrow_range(broker: &TestBroker) {
    let wheel = Wheel::new(WheelModel::DrivingForceGT);
    let mut control = broker.control();
    let mark = broker.writes().len();
    control
        .set_wheel_default(&SetWheelDefaultRequest {
            wheel_configuration_id: broker.wheel(),
            settings: WheelTuningSettings {
                range_degrees: 540,
                soft_stop_enabled: true,
                soft_stop_percent: 30,
                ..WheelTuningSettings::DEFAULT
            },
        })
        .expect("wheel default");
    broker.expect_writes(mark, "540 degrees", |w| contains_run(w, &wheel.range(540)));
}

/// Waits until the wheel applies `force` (slot 0).
fn expect_force(broker: &TestBroker, force: i32, what: &str) {
    let wheel = Wheel::new(WheelModel::DrivingForceGT);
    let byte = wheel.constant(FirmwareSlotOperation::Update, force)[3];
    assert!(
        broker.wait_writes(|w| wire_force_is(w, byte)),
        "{what}: expected force {force}; slot-0 reports: {:02x?}",
        slot0_forces(&broker.writes())
    );
}

/// Pushes a steering report and waits until the feed has published it.
fn steer(broker: &TestBroker, observer: &RecordingSteering, raw: i32, normalised: i32) {
    let before = observer.events().len();
    broker.hid.input.push_report(steering(raw));
    assert!(
        observer.wait_until(WAIT, |events| events[before.min(events.len())..]
            .contains(&SteeringEvent::Publish(normalised))),
        "sample {raw} never published: {:?}",
        observer.events()
    );
    // Let the runtime render after the sample (a released lock leaves no
    // tick due until broker time moves).
    broker.advance(Micros::from_millis(4));
}

#[test]
fn soft_stop_without_a_game_pushes_back_at_both_ends_and_releases() {
    let _serial = serial();
    let (hid, _path) = scripted_dfgt();
    let observer = Arc::new(RecordingSteering::default());
    let broker = Builder::new(hid)
        .soft_stop(Arc::clone(&observer))
        .start_for_dll();
    broker.wait_ready();
    narrow_range(&broker);
    assert!(eventually(|| broker.hid.input.open_count() == 1));
    let wheel = Wheel::new(WheelModel::DrivingForceGT);

    let mark = broker.writes().len();
    steer(&broker, &observer, 0, 0);
    expect_force(&broker, LOW_END_PUSH, "low end");
    assert_eq!(
        slot0_forces(&broker.writes()[mark..])[0],
        wheel.constant(FirmwareSlotOperation::Start, LOW_END_PUSH)
    );
    // Pushing right is a wire byte below 0x80: 0x80 - round(3000 * 127 / 10000).
    assert_eq!(slot0_forces(&broker.writes()[mark..])[0][3], 0x5A);
    steer(&broker, &observer, 512, 8_200);
    expect_force(&broker, 0, "released at the centre");
    steer(&broker, &observer, 1_023, 16_383);
    // The idle runtime is woken by an end-stop sample at most once per
    // 100 ms of runtime time (STEERING_WAKE_INTERVAL); the feed re-publishes
    // the held position, so the lock engages once that interval has passed.
    broker.advance(Micros::from_millis(100));
    expect_force(&broker, HIGH_END_PUSH, "high end");

    // A reader error clears the position: the boundary force releases.
    broker.hid.input.push_error(HidError::NotConnected);
    assert!(observer.wait_until(WAIT, |e| e.last() == Some(&SteeringEvent::Clear)));
    broker.advance(Micros::from_millis(4));
    expect_force(&broker, 0, "reader error");
    assert!(eventually(|| broker
        .host()
        .query_coordinator(|c| c.range_lock_state())
        .expect("query")
        == RangeLockState::Released));
    broker.finish();
}

#[test]
fn soft_stop_replaces_a_playing_game_force_and_detach_clears_it() {
    let _serial = serial();
    let (hid, path) = scripted_dfgt();
    let observer = Arc::new(RecordingSteering::default());
    let broker = Builder::new(hid)
        .soft_stop(Arc::clone(&observer))
        .start_for_dll();
    broker.wait_ready();
    narrow_range(&broker);
    assert!(eventually(|| broker.hid.input.open_count() == 1));

    let dll = Dll::load();
    let game = dll.game();
    assert_eq!(game.bind(&path), S_OK);
    let mut effect = Effect::constant(5_000);
    let handle = game.create(&mut effect).expect("download");
    assert_eq!(game.start(handle), S_OK);
    expect_force(&broker, 5_000, "game force");

    // At the high end the boundary force replaces the game's mix.
    steer(&broker, &observer, 1_023, 16_383);
    assert!(game.state().is_ok());
    expect_force(&broker, HIGH_END_PUSH, "boundary over the game");
    steer(&broker, &observer, 512, 8_200);
    assert!(game.state().is_ok());
    expect_force(&broker, 5_000, "game force back");
    steer(&broker, &observer, 0, 0);
    assert!(game.state().is_ok());
    expect_force(&broker, LOW_END_PUSH, "low end over the game");

    // Unplug: the feed clears, the wheel stops, nothing stays latched.
    let mark = broker.writes().len();
    assert!(broker.hid.enumerator.remove_device(&path));
    let _ = broker.hid.notifications.trigger();
    assert!(observer.wait_until(WAIT, |e| e.last() == Some(&SteeringEvent::Clear)));
    broker.wait_not_ready();
    broker.expect_writes(mark, "detach", |w| stop_all_after(w, 0).is_some());
    assert_eq!(wire_force(&broker.writes()), None);
    assert_eq!(
        broker
            .host()
            .query_coordinator(|c| c.range_lock_state())
            .expect("query"),
        RangeLockState::Released
    );
    assert_eq!(game.release(), 0);
    dll.unload();
    broker.finish();
}

#[test]
fn soft_stop_disabled_by_default_opens_no_input_and_writes_nothing() {
    let _serial = serial();
    let (hid, _path) = scripted_dfgt();
    let broker = Builder::new(hid).start_for_dll();
    broker.wait_ready();
    narrow_range(&broker);
    let mark = broker.records().len();
    broker
        .hid
        .input
        .push_reports([steering(0), steering(1_023), steering(0)]);
    for _ in 0..5 {
        broker.advance(Micros::from_millis(10));
    }
    // An observation window: no reader exists to consume the reports.
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        broker.hid.input.open_count(),
        0,
        "an input handle was opened"
    );
    assert!(
        !broker
            .host()
            .query_coordinator(|c| c.is_range_lock_enabled())
            .expect("query")
    );
    assert_eq!(
        broker.records().len(),
        mark,
        "output without soft stop: {:02x?}",
        &broker.records()[mark..]
    );
    let mut control = broker.control();
    assert!(
        !control
            .broker_info()
            .expect("broker info")
            .soft_stop_enabled
    );
    drop(control);
    broker.finish();
}
