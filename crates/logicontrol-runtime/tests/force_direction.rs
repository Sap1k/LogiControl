// SPDX-License-Identifier: GPL-3.0-or-later

//! Regression tests for the force direction, end to end from the coordinator
//! through the runtime thread and the HID output pump to the slot-0 report
//! byte (fake time, fake HID).
//!
//! Convention: a positive force turns the wheel to the right (clockwise,
//! towards higher steering-axis values) and a negative force turns it to the
//! left; established from a hardware observation on 2026-11-29, when "Hold to
//! move left" turned the wheel right and games felt right only with their
//! "reverse force feedback" option on. On the wire a positive force is a byte
//! below 0x80, a negative force a byte above it, and zero is 0x80. The
//! corrected direction is automated-test-only until re-observed on a wheel.

mod common;

use common::*;
use logicontrol_common::{Micros, SessionId};
use logicontrol_engine::{Coordinator, MAXIMUM_RAW_STEERING_POSITION};
use logicontrol_protocol::{
    EffectCommon, EffectDefinition, EffectParameters, EffectUpdateMask, ForceTestDirection,
    RuntimeSettings, WheelModel,
};
use logicontrol_runtime::OutputSink;
use std::sync::Arc;

/// `0x80 - round(3000 / 10000 * 127)`: +3 000, turning right.
const RIGHT_3000: u8 = 0x5A;
/// `0x80 + round(3000 / 10000 * 127)`: -3 000, turning left.
const LEFT_3000: u8 = 0xA6;

/// The data byte of the last slot-0 start/update report written to the wheel.
fn last_slot_zero_byte(wheel: &FakeWheel) -> Option<u8> {
    wheel
        .writes()
        .iter()
        .rev()
        .find(|w| w[0] == 0x11 || w[0] == 0x1C)
        .map(|w| w[2])
}

#[test]
fn force_test_left_is_above_centre_and_right_below() {
    for (direction, expected) in [
        (ForceTestDirection::Left, LEFT_3000),
        (ForceTestDirection::Right, RIGHT_3000),
    ] {
        let wheel = fake_wheel(WheelModel::DrivingForceGT);
        let pump = wheel.pump();
        let (runtime, timer) = start_manual(Coordinator::default());
        let sink: Arc<dyn OutputSink> = pump.clone();
        runtime.attach_output(sink, wheel.protocol, LONG).unwrap();
        runtime
            .invoke(
                move |c, now| {
                    c.set_device_ready(now, true);
                    c.set_force_test(now, SessionId::new(7).unwrap(), direction)
                },
                LONG,
            )
            .unwrap()
            .unwrap();
        // One tick past the ramp (150 ms) and inside the lease (350 ms): the
        // full test magnitude of 3 000.
        assert!(timer.fire(Micros::from_millis(200), LONG).is_some());
        pump.flush(LONG).unwrap();
        assert_eq!(
            last_slot_zero_byte(&wheel),
            Some(expected),
            "{direction:?}: {:x?}",
            wheel.writes()
        );
        runtime.shutdown();
    }
}

#[test]
fn a_games_constant_force_with_positive_direction_is_below_centre() {
    for (direction, expected) in [(10_000, RIGHT_3000), (-10_000, LEFT_3000)] {
        let wheel = fake_wheel(WheelModel::DrivingForceGT);
        let pump = wheel.pump();
        let (runtime, timer) = start_manual(Coordinator::default());
        let sink: Arc<dyn OutputSink> = pump.clone();
        runtime.attach_output(sink, wheel.protocol, LONG).unwrap();
        runtime
            .invoke(
                move |c, now| {
                    let session = c.open_session(now, Some("C:\\game.exe")).unwrap();
                    let mut timing = common(EffectCommon::INFINITE_DURATION);
                    timing.direction = direction;
                    let definition = EffectDefinition {
                        common: timing,
                        parameters: EffectParameters::Constant { magnitude: 3_000 },
                    };
                    let handle = c
                        .upsert_effect(now, session, 0, EffectUpdateMask::ALL, &definition, false)
                        .unwrap();
                    c.start_effect(now, session, handle, 1, false, true)
                },
                LONG,
            )
            .unwrap()
            .unwrap();
        assert!(timer.fire(Micros::ZERO, LONG).is_some());
        pump.flush(LONG).unwrap();
        assert_eq!(
            last_slot_zero_byte(&wheel),
            Some(expected),
            "direction {direction}"
        );
        runtime.shutdown();
    }
}

#[test]
fn the_soft_stop_pushes_back_towards_centre_and_releases_to_0x80() {
    // Raw 0 is the left end (the steering axis increases to the right): the
    // stop pushes right, a byte below 0x80. The right end is the opposite.
    for (raw, expected) in [(0, RIGHT_3000), (MAXIMUM_RAW_STEERING_POSITION, LEFT_3000)] {
        let wheel = fake_wheel(WheelModel::DrivingForceGT);
        let pump = wheel.pump();
        let mut coordinator = Coordinator::default();
        coordinator
            .set_runtime_settings(
                Micros::ZERO,
                RuntimeSettings {
                    range_degrees: 540,
                    boundary_force: 3_000,
                    ..RuntimeSettings::DEFAULT
                },
            )
            .unwrap();
        coordinator.set_range_lock_enabled(Micros::ZERO, true);
        let (runtime, timer) = start_manual(coordinator);
        let sink: Arc<dyn OutputSink> = pump.clone();
        runtime.attach_output(sink, wheel.protocol, LONG).unwrap();
        assert_eq!(timer.wait_until_blocked(LONG), Some(None), "idle");

        let input = runtime.steering_input();
        input.publish(raw);
        assert!(timer.wait_until_blocked(LONG).expect("blocked").is_some());
        pump.flush(LONG).unwrap();
        assert_eq!(last_slot_zero_byte(&wheel), Some(expected), "raw {raw}");

        input.publish(8_192);
        assert!(timer.fire(Micros::ZERO, LONG).is_some());
        pump.flush(LONG).unwrap();
        assert_eq!(
            last_slot_zero_byte(&wheel),
            Some(0x80),
            "released, raw {raw}"
        );
        runtime.shutdown();
    }
}
