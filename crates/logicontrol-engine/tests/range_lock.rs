// SPDX-License-Identifier: GPL-3.0-or-later

//! The coordinator's range lock (soft stop), on fake time: master switch,
//! hysteresis, staleness, and its interaction with every safety transition.
//! Sign and thresholds are automated-test-only: they can only be confirmed on
//! hardware.
//!
//! Sign: the end-stop always pushes the wheel back towards centre. The
//! steering axis increases to the right and a positive force turns the wheel
//! right (hardware observation, 2026-11-29, which showed the legacy constant
//! force sign was reversed), so the low raw end (wheel fully left) produces a
//! positive force and the high raw end a negative one. The legacy code and
//! the recorded engine traces have the opposite sign.

mod common;

use common::*;
use logicontrol_common::SessionId;
use logicontrol_engine::{
    Coordinator, MAXIMUM_RAW_STEERING_POSITION, Mixer, RANGE_LOCK_ENGAGE_HIGH,
    RANGE_LOCK_ENGAGE_LOW, RANGE_LOCK_RELEASE_HIGH, RANGE_LOCK_RELEASE_LOW, RangeLockState,
};
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::ipc::StartFlags;
use logicontrol_protocol::{ProviderDeviceCommand, RuntimeSettings};

const BOUNDARY: i32 = 3_000;
/// Force at the low raw end (wheel turned fully left): pushes right, back towards centre.
const LEFT_END_PUSH: i32 = BOUNDARY;
/// Force at the high raw end (wheel turned fully right): pushes left, back towards centre.
const RIGHT_END_PUSH: i32 = -BOUNDARY;

fn settings(boundary_force: i32) -> RuntimeSettings {
    RuntimeSettings {
        range_degrees: 540,
        boundary_force,
        ..RuntimeSettings::DEFAULT
    }
}

/// A coordinator with a 540-degree range, a 3000 boundary force and the switch on.
fn enabled() -> Coordinator {
    let mut coordinator = Coordinator::default();
    coordinator.set_device_ready(true);
    coordinator
        .set_runtime_settings(settings(BOUNDARY))
        .unwrap();
    coordinator.set_range_lock_enabled(true);
    coordinator
}

fn with_owner(coordinator: &mut Coordinator) -> SessionId {
    let session = coordinator.open_session(us(0), None).unwrap();
    let handle = download_constant(coordinator, session);
    coordinator
        .start_effect(us(0), session, handle, 1, StartFlags::RESTART)
        .unwrap();
    session
}

fn force(coordinator: &mut Coordinator, now: i64) -> i32 {
    coordinator.render(us(now)).software_force
}

#[test]
fn off_by_default_and_positions_are_ignored() {
    let mut coordinator = Coordinator::default();
    coordinator
        .set_runtime_settings(settings(BOUNDARY))
        .unwrap();
    assert!(!coordinator.is_range_lock_enabled());
    assert_eq!(coordinator.observe_steering_position(us(0), 0), Ok(()));
    Mixer::observe_steering_position(&mut coordinator, us(0), 0);
    assert_eq!(coordinator.range_lock_state(), RangeLockState::Released);
    assert_eq!(force(&mut coordinator, 0), 0);
    assert!(!coordinator.has_active_effects());

    let session = with_owner(&mut coordinator);
    coordinator.heartbeat(us(0), session).unwrap();
    coordinator
        .observe_steering_position(us(0), 16_383)
        .unwrap();
    assert_eq!(force(&mut coordinator, 0), 1_000, "the game mix only");
}

#[test]
fn enabling_and_disabling() {
    let mut coordinator = enabled();
    coordinator.observe_steering_position(us(0), 0).unwrap();
    assert_eq!(
        coordinator.range_lock_state(),
        RangeLockState::LowEndEngaged
    );
    assert_eq!(force(&mut coordinator, 0), LEFT_END_PUSH);

    coordinator.set_range_lock_enabled(false);
    assert!(!coordinator.is_range_lock_enabled());
    assert_eq!(
        coordinator.range_lock_state(),
        RangeLockState::Released,
        "released immediately"
    );
    assert!(!coordinator.has_active_effects());
    assert_eq!(force(&mut coordinator, 1), 0);
    coordinator.observe_steering_position(us(1), 0).unwrap();
    assert_eq!(force(&mut coordinator, 1), 0);

    coordinator.set_range_lock_enabled(true);
    assert_eq!(
        coordinator.range_lock_state(),
        RangeLockState::Released,
        "needs a new observation"
    );
    coordinator.observe_steering_position(us(2), 0).unwrap();
    assert_eq!(force(&mut coordinator, 2), LEFT_END_PUSH);
}

#[test]
fn hysteresis_at_the_low_end_pushes_back_towards_centre() {
    let mut coordinator = enabled();
    let steps = [
        (RANGE_LOCK_ENGAGE_LOW + 1, 0),
        (RANGE_LOCK_ENGAGE_LOW, LEFT_END_PUSH),
        (RANGE_LOCK_RELEASE_LOW - 1, LEFT_END_PUSH),
        (RANGE_LOCK_RELEASE_LOW, 0),
        (RANGE_LOCK_RELEASE_LOW - 1, 0),
        (0, LEFT_END_PUSH),
    ];
    for (raw, expected) in steps {
        coordinator.observe_steering_position(us(0), raw).unwrap();
        assert_eq!(force(&mut coordinator, 0), expected, "raw {raw}");
    }
}

#[test]
fn hysteresis_at_the_high_end_pushes_back_towards_centre() {
    let mut coordinator = enabled();
    let steps = [
        (RANGE_LOCK_ENGAGE_HIGH - 1, 0),
        (RANGE_LOCK_ENGAGE_HIGH, RIGHT_END_PUSH),
        (RANGE_LOCK_RELEASE_HIGH + 1, RIGHT_END_PUSH),
        (RANGE_LOCK_RELEASE_HIGH, 0),
        (RANGE_LOCK_RELEASE_HIGH + 1, 0),
        (MAXIMUM_RAW_STEERING_POSITION, RIGHT_END_PUSH),
    ];
    for (raw, expected) in steps {
        coordinator.observe_steering_position(us(0), raw).unwrap();
        assert_eq!(force(&mut coordinator, 0), expected, "raw {raw}");
    }
}

#[test]
fn full_range_or_zero_boundary_force_produces_nothing() {
    let mut coordinator = enabled();
    coordinator.observe_steering_position(us(0), 0).unwrap();
    coordinator.set_runtime_settings(settings(0)).unwrap();
    assert_eq!(force(&mut coordinator, 0), 0);
    assert!(!coordinator.has_active_effects());

    coordinator
        .set_runtime_settings(RuntimeSettings::DEFAULT)
        .unwrap();
    assert_eq!(coordinator.range_lock_state(), RangeLockState::Released);
    coordinator.observe_steering_position(us(0), 0).unwrap();
    assert_eq!(
        coordinator.range_lock_state(),
        RangeLockState::Released,
        "900 degrees never engages"
    );
}

#[test]
fn stale_observations_release_the_lock() {
    let stale = Coordinator::RANGE_LOCK_STALE_AFTER.as_micros();
    let mut coordinator = enabled();
    coordinator.observe_steering_position(us(1_000), 0).unwrap();
    assert_eq!(force(&mut coordinator, 1_000 + stale), LEFT_END_PUSH);
    assert!(coordinator.has_active_effects());
    assert_eq!(force(&mut coordinator, 1_000 + stale + 1), 0);
    assert_eq!(coordinator.range_lock_state(), RangeLockState::Released);
    assert!(!coordinator.has_active_effects());

    // Fresh samples keep it engaged indefinitely.
    let mut now = 2_000_000;
    for _ in 0..50 {
        coordinator.observe_steering_position(us(now), 100).unwrap();
        now += stale;
        assert_eq!(force(&mut coordinator, now), LEFT_END_PUSH);
    }
}

#[test]
fn clear_releases_immediately() {
    let mut coordinator = enabled();
    coordinator
        .observe_steering_position(us(0), 16_383)
        .unwrap();
    coordinator.clear_steering_position();
    assert_eq!(coordinator.range_lock_state(), RangeLockState::Released);
    assert!(!coordinator.has_active_effects());
    assert_eq!(force(&mut coordinator, 1), 0);
}

#[test]
fn out_of_range_positions_are_rejected_without_panicking() {
    let mut coordinator = enabled();
    coordinator.observe_steering_position(us(0), 0).unwrap();
    for raw in [i32::MIN, -1, MAXIMUM_RAW_STEERING_POSITION + 1, i32::MAX] {
        assert_eq!(
            coordinator.observe_steering_position(us(0), raw),
            Err(ResultCode::InvalidArgument)
        );
        Mixer::observe_steering_position(&mut coordinator, us(0), raw);
        assert_eq!(
            coordinator.range_lock_state(),
            RangeLockState::LowEndEngaged,
            "unchanged by {raw}"
        );
    }
}

#[test]
fn emergency_stop_releases_and_inhibits() {
    let mut coordinator = enabled();
    coordinator.observe_steering_position(us(0), 0).unwrap();
    coordinator.emergency_stop();
    assert_eq!(coordinator.range_lock_state(), RangeLockState::Released);
    coordinator.observe_steering_position(us(0), 0).unwrap();
    assert_eq!(force(&mut coordinator, 0), 0);
    assert!(!coordinator.has_active_effects());
}

#[test]
fn runtime_stop_all_and_device_removal_release() {
    let enders: [fn(&mut Coordinator); 2] = [|c| Mixer::stop_all(c), |c| c.device_removed()];
    for end in enders {
        let mut coordinator = enabled();
        coordinator.observe_steering_position(us(0), 0).unwrap();
        end(&mut coordinator);
        assert_eq!(coordinator.range_lock_state(), RangeLockState::Released);
        assert_eq!(force(&mut coordinator, 0), 0);
        assert!(!coordinator.has_active_effects());
    }
}

#[test]
fn owner_present_paused_and_actuators_off() {
    let mut coordinator = enabled();
    let session = with_owner(&mut coordinator);
    assert_eq!(force(&mut coordinator, 0), 1_000);
    coordinator
        .observe_steering_position(us(0), 16_383)
        .unwrap();
    assert_eq!(
        force(&mut coordinator, 0),
        RIGHT_END_PUSH,
        "replaces the game mix"
    );

    coordinator
        .device_command(us(0), session, ProviderDeviceCommand::Pause)
        .unwrap();
    assert_eq!(
        force(&mut coordinator, 0),
        RIGHT_END_PUSH,
        "kept while paused"
    );
    coordinator
        .device_command(us(0), session, ProviderDeviceCommand::ActuatorsOff)
        .unwrap();
    assert_eq!(force(&mut coordinator, 0), 0, "never with actuators off");
    coordinator
        .device_command(us(0), session, ProviderDeviceCommand::ActuatorsOn)
        .unwrap();
    coordinator
        .device_command(us(0), session, ProviderDeviceCommand::Continue)
        .unwrap();
    assert_eq!(force(&mut coordinator, 0), RIGHT_END_PUSH);
    coordinator.observe_steering_position(us(0), 8_192).unwrap();
    assert_eq!(force(&mut coordinator, 0), 1_000, "the game mix again");
}

#[test]
fn no_owner_produces_the_boundary_force() {
    let mut coordinator = enabled();
    coordinator.observe_steering_position(us(0), 0).unwrap();
    assert_eq!(coordinator.owner_session(), None);
    assert_eq!(force(&mut coordinator, 0), LEFT_END_PUSH);
    assert!(coordinator.has_active_effects());
}

#[test]
fn boundary_force_never_exceeds_full_scale() {
    let mut coordinator = enabled();
    coordinator.set_runtime_settings(settings(10_000)).unwrap();
    for (raw, expected) in [(0, 10_000), (16_383, -10_000)] {
        coordinator.observe_steering_position(us(0), raw).unwrap();
        let value = force(&mut coordinator, 0);
        assert_eq!(value, expected, "raw {raw}: full scale, towards centre");
        coordinator.observe_steering_position(us(0), 8_192).unwrap();
    }
    assert_eq!(
        coordinator.set_runtime_settings(settings(10_001)),
        Err(ResultCode::InvalidArgument)
    );
}

#[test]
fn engine_mixer_observe_delegates() {
    let mut engine = logicontrol_engine::EffectEngine::new();
    engine.set_runtime_settings(settings(2_000)).unwrap();
    Mixer::observe_steering_position(&mut engine, us(0), 0);
    // The standalone engine's own range lock uses the same sign: the left
    // end pushes right (positive).
    assert_eq!(engine.render(us(0)).software_force, 2_000);
    assert!(Mixer::has_active_effects(&engine));
    Mixer::observe_steering_position(&mut engine, us(0), i32::MAX);
    assert_eq!(engine.render(us(0)).software_force, 2_000);
    Mixer::observe_steering_position(&mut engine, us(0), 8_192);
    Mixer::observe_steering_position(&mut engine, us(0), MAXIMUM_RAW_STEERING_POSITION);
    assert_eq!(engine.render(us(0)).software_force, -2_000);
}

#[test]
fn mixer_clear_releases_either_end() {
    for raw in [0, MAXIMUM_RAW_STEERING_POSITION] {
        let mut engine = logicontrol_engine::EffectEngine::new();
        engine.set_runtime_settings(settings(2_000)).unwrap();
        Mixer::observe_steering_position(&mut engine, us(0), raw);
        assert_ne!(engine.render(us(0)).software_force, 0, "engaged at {raw}");
        Mixer::clear_steering_position(&mut engine);
        assert_eq!(
            engine.render(us(0)).software_force,
            0,
            "released from {raw}"
        );
        assert!(!Mixer::has_active_effects(&engine));

        let mut coordinator = enabled();
        coordinator.observe_steering_position(us(0), raw).unwrap();
        assert_ne!(coordinator.range_lock_state(), RangeLockState::Released);
        Mixer::clear_steering_position(&mut coordinator);
        assert_eq!(coordinator.range_lock_state(), RangeLockState::Released);
        assert_eq!(force(&mut coordinator, 0), 0);
    }
}
