// SPDX-License-Identifier: GPL-3.0-or-later

//! Scenarios 5, 6 and 7: two games at once, per-executable profiles, and the
//! control panel's force test against a game.

mod common;

use common::*;
use logicontrol_client::{ClientError, ControlApi};
use logicontrol_common::Micros;
use logicontrol_hid::testing::{FakeEnumerator, FakeHid, devices};
use logicontrol_protocol::control::{ForceTestRequest, UpsertProfileRequest, WheelTuningSettings};
use logicontrol_protocol::ipc::{ErrorKind, ResultCode};
use logicontrol_protocol::{FirmwareSlotOperation, ForceTestDirection, WheelModel};
use windows::Win32::Devices::HumanInterfaceDevice::{DISFFC_RESET, DISFFC_STOPALL};

fn wheel_broker(model: WheelModel) -> (TestBroker, String) {
    let device = devices::native(model, "e2e-sessions");
    let path = device.path.clone();
    let hid = FakeHid {
        enumerator: FakeEnumerator::with_devices(vec![device]),
        ..FakeHid::new()
    };
    let broker = Builder::new(hid).start_for_dll();
    broker.wait_ready();
    (broker, path)
}

/// Every record since `mark` repeats the report `same` (the output stage
/// re-sends the current force after every broker request).
fn only_repeats(broker: &TestBroker, mark: usize, same: &[u8]) -> bool {
    broker.records()[mark..]
        .iter()
        .all(|r| r.outcome.is_ok() && r.report == same)
}

#[test]
fn two_games_first_start_owns_the_wheel() {
    let _serial = serial();
    let (broker, path) = wheel_broker(WheelModel::DrivingForceGT);
    let wheel = Wheel::new(WheelModel::DrivingForceGT);
    let dll = Dll::load();
    let first = dll.game();
    let second = dll.game();
    assert_eq!(first.bind(&path), S_OK);
    assert_eq!(second.bind(&path), S_OK);

    let mut a = Effect::constant(5_000);
    let handle_a = first.create(&mut a).expect("first download");
    assert_eq!(first.start(handle_a), S_OK);
    let playing = wheel.constant(FirmwareSlotOperation::Start, 5_000);
    assert!(broker.wait_writes(|w| wire_force_is(w, playing[3])));
    let repeat = wheel.constant(FirmwareSlotOperation::Update, 5_000);

    // The second game can download but not start; nothing it does reaches
    // the wheel.
    let mut b = Effect::constant(-2_000);
    let handle_b = second.create(&mut b).expect("second download");
    assert_eq!(broker.host().cached_status().session_count, 2);
    let mark = broker.records().len();
    assert_eq!(second.start(handle_b), DIERR_OTHERAPPHASPRIO);
    assert_eq!(second.status(handle_b), Ok(0));
    // Its StopAll and Reset touch only its own effects.
    assert_eq!(second.command(DISFFC_STOPALL), S_OK);
    assert_eq!(second.command(DISFFC_RESET), S_OK);
    assert_eq!(second.status(handle_b), Err(DIERR_NOTDOWNLOADED));
    assert_eq!(first.status(handle_a), Ok(DIEGES_PLAYING));
    assert!(
        only_repeats(&broker, mark, &repeat),
        "the second game changed the output: {:02x?}",
        &broker.records()[mark..]
    );
    assert!(wire_force_is(&broker.writes(), playing[3]));

    // The first game stops: the second can start.
    let handle_b = second.create(&mut b).expect("second download again");
    assert_eq!(first.stop(handle_a), S_OK);
    let mark = broker.writes().len();
    assert_eq!(second.start(handle_b), S_OK);
    broker.expect_writes(mark, "second game plays", |w| {
        w.contains(&wheel.constant(FirmwareSlotOperation::Start, -2_000))
    });
    // Now the first is refused, and its StopAll/Reset do not disturb the second.
    assert_eq!(first.start(handle_a), DIERR_OTHERAPPHASPRIO);
    let mark = broker.records().len();
    assert_eq!(first.command(DISFFC_STOPALL), S_OK);
    assert_eq!(first.command(DISFFC_RESET), S_OK);
    assert_eq!(second.status(handle_b), Ok(DIEGES_PLAYING));
    assert!(only_repeats(
        &broker,
        mark,
        &wheel.constant(FirmwareSlotOperation::Update, -2_000)
    ));
    // The first releasing entirely does not disturb the second either.
    assert_eq!(first.release(), 0);
    assert!(eventually(
        || broker.host().cached_status().session_count == 1
    ));
    assert_eq!(second.status(handle_b), Ok(DIEGES_PLAYING));
    assert!(wire_force_is(
        &broker.writes(),
        wheel.constant(FirmwareSlotOperation::Start, -2_000)[3]
    ));
    // The owner releasing stops the wheel.
    let mark = broker.writes().len();
    assert_eq!(second.release(), 0);
    broker.expect_writes(mark, "owner released", |w| stop_all_after(w, 0).is_some());
    dll.unload();
    broker.finish();
}

fn profile(
    wheel: logicontrol_common::ConfigurationId,
    range: i32,
    master: i32,
) -> UpsertProfileRequest {
    UpsertProfileRequest {
        wheel_configuration_id: wheel,
        id: None,
        name: "E2E game".into(),
        executable_path: own_executable(),
        product_name: String::new(),
        publisher: String::new(),
        settings: WheelTuningSettings {
            range_degrees: range,
            master_percent: master,
            ..WheelTuningSettings::DEFAULT
        },
    }
}

#[test]
fn profile_for_the_game_executable_applies_range_and_strength() {
    let _serial = serial();
    let (broker, path) = wheel_broker(WheelModel::DrivingForceGT);
    let wheel = Wheel::new(WheelModel::DrivingForceGT);
    let mut control = broker.control();
    let saved = control
        .upsert_profile(&profile(broker.wheel(), 540, 50))
        .expect("profile");
    assert_eq!(saved.executable_path, own_executable());

    let dll = Dll::load();
    let game = dll.game();
    assert_eq!(game.bind(&path), S_OK);
    let mut effect = Effect::constant(8_000);
    let handle = game.create(&mut effect).expect("download");
    let mark = broker.writes().len();
    assert_eq!(game.start(handle), S_OK);
    // Range first, then the force scaled by the profile's 50 %.
    let range = wheel.range(540);
    assert_eq!(
        range.iter().map(|r| hex(r)).collect::<Vec<_>>(),
        golden("driving_force_g_t_range_540")
    );
    let mut mirror = Mirror::with_settings(
        broker.now(),
        WheelTuningSettings {
            range_degrees: 540,
            master_percent: 50,
            ..WheelTuningSettings::DEFAULT
        }
        .to_runtime_settings()
        .expect("settings"),
    );
    mirror.upsert(broker.now(), handle, &effect.definition());
    mirror.start(broker.now(), handle, 1, false);
    let force = mirror.force(broker.now());
    assert_eq!(force, 4_000);
    let start = wheel.constant(FirmwareSlotOperation::Start, force);
    broker.expect_writes(mark, "profile applied before force", |w| {
        let range_at = w
            .windows(range.len())
            .position(|win| win == range.as_slice());
        let force_at = w.iter().position(|r| *r == start);
        matches!((range_at, force_at), (Some(r), Some(f)) if r < f)
    });
    let view = broker.overview(&mut control);
    assert_eq!(view.active_profile_name.as_deref(), Some("E2E game"));
    assert_eq!(
        view.active_executable_path.as_deref(),
        Some(own_executable().as_str())
    );
    assert!(view.active_application_name.is_some());
    assert_eq!(view.active_settings.range_degrees, 540);
    assert_eq!(view.active_settings.master_percent, 50);

    // Release: the wheel default range comes back.
    let mark = broker.writes().len();
    assert_eq!(game.release(), 0);
    broker.expect_writes(mark, "default restored", |w| {
        contains_run(w, &wheel.range(900))
    });
    assert!(eventually(|| broker
        .overview(&mut control)
        .active_profile_name
        .is_none()));
    drop(control);
    dll.unload();
    broker.finish();
}

#[test]
fn driving_force_pro_profiles_accept_only_200_and_900_degrees() {
    let _serial = serial();
    let (broker, path) = wheel_broker(WheelModel::DrivingForcePro);
    let wheel = Wheel::new(WheelModel::DrivingForcePro);
    let mut control = broker.control();
    match control.upsert_profile(&profile(broker.wheel(), 540, 100)) {
        Err(ClientError::Broker { code, kind, .. }) => {
            assert_eq!(code, ResultCode::InvalidArgument);
            assert_eq!(kind, ErrorKind::RangeUnsupported);
        }
        other => panic!("540 degrees accepted on a Driving Force Pro: {other:?}"),
    }
    let mut other = profile(broker.wheel(), 900, 100);
    other.name = "Other game".into();
    other.executable_path = r"C:\Games\other-e2e.exe".into();
    control.upsert_profile(&other).expect("900 degrees");
    control
        .upsert_profile(&profile(broker.wheel(), 200, 100))
        .expect("200 degrees");

    let dll = Dll::load();
    let game = dll.game();
    assert_eq!(game.bind(&path), S_OK);
    let mut effect = Effect::constant(5_000);
    let handle = game.create(&mut effect).expect("download");
    let mark = broker.writes().len();
    assert_eq!(game.start(handle), S_OK);
    let range = wheel.range(200);
    assert_eq!(
        range.iter().map(|r| hex(r)).collect::<Vec<_>>(),
        golden("driving_force_pro_range_200")
    );
    broker.expect_writes(mark, "DFP 200 degrees", |w| {
        contains_run(w, &range) && w.contains(&wheel.constant(FirmwareSlotOperation::Start, 5_000))
    });
    let mark = broker.writes().len();
    assert_eq!(game.release(), 0);
    broker.expect_writes(mark, "DFP default", |w| contains_run(w, &wheel.range(900)));
    drop(control);
    dll.unload();
    broker.finish();
}

fn force_test(broker: &TestBroker, direction: ForceTestDirection) -> ForceTestRequest {
    let snapshot = broker.host().device_snapshot();
    let wheel = snapshot.selected().expect("selected wheel");
    ForceTestRequest {
        wheel_configuration_id: wheel.configuration_id,
        direction,
        model: wheel.definition.model,
        vendor_id: wheel.vendor_id,
        product_id: wheel.presented_product_id,
        revision: wheel.version_number,
    }
}

#[test]
fn force_test_is_refused_while_a_game_is_connected() {
    let _serial = serial();
    let (broker, path) = wheel_broker(WheelModel::DrivingForceGT);
    let mut control = broker.control();
    let dll = Dll::load();
    let game = dll.game();
    assert_eq!(game.bind(&path), S_OK);
    // Any call connects the game (lazily).
    assert_eq!(game.set_gain(10_000), S_OK);
    let mark = broker.records().len();
    match control.set_force_test(&force_test(&broker, ForceTestDirection::Right)) {
        Err(ClientError::Broker { code, kind, .. }) => {
            assert_eq!(code, ResultCode::Conflict);
            assert_eq!(kind, ErrorKind::ProviderActive);
        }
        other => panic!("force test allowed with a game connected: {other:?}"),
    }
    assert_eq!(broker.records().len(), mark, "a refused force test wrote");
    assert_eq!(game.release(), 0);
    drop(control);
    dll.unload();
    broker.finish();
}

#[test]
fn running_force_test_ends_when_a_game_connects() {
    let _serial = serial();
    let (broker, path) = wheel_broker(WheelModel::DrivingForceGT);
    let mut control = broker.control();
    let mark = broker.writes().len();
    let request = force_test(&broker, ForceTestDirection::Right);
    assert_eq!(
        control.set_force_test(&request).expect("start").lease_ms,
        350
    );
    broker.advance(Micros::from_millis(100));
    control.set_force_test(&request).expect("renew");
    broker.expect_writes(mark, "force test force", |w| w.iter().any(|r| r[1] == 0x11));
    // "Right" turns the wheel right: every non-zero slot-0 byte is below 0x80
    // (the legacy encoder sent it above, turning the wheel left; hardware
    // observation 2026-11-29).
    let forces = slot0_forces(&broker.writes()[mark..]);
    assert!(
        forces.iter().any(|r| r[3] != 0x80) && forces.iter().all(|r| r[3] <= 0x80),
        "{forces:02x?}"
    );

    let dll = Dll::load();
    let game = dll.game();
    assert_eq!(game.bind(&path), S_OK);
    let mark = broker.writes().len();
    assert_eq!(game.set_gain(10_000), S_OK);
    broker.expect_writes(mark, "force test ended by the game", |w| {
        stop_all_after(w, 0).is_some()
    });
    assert!(eventually(|| !broker
        .host()
        .cached_status()
        .force_test_active));
    // The renewal is now refused, and the game can play.
    assert!(control.set_force_test(&request).is_err());
    let mut effect = Effect::constant(3_000);
    let handle = game.create(&mut effect).expect("download");
    let mark = broker.writes().len();
    assert_eq!(game.start(handle), S_OK);
    let wheel = Wheel::new(WheelModel::DrivingForceGT);
    broker.expect_writes(mark, "game plays", |w| {
        w.contains(&wheel.constant(FirmwareSlotOperation::Start, 3_000))
    });
    assert_eq!(game.release(), 0);
    drop(control);
    dll.unload();
    broker.finish();
}
