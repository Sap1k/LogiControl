// SPDX-License-Identifier: GPL-3.0-or-later

//! Port of `tests/LogiControl.Broker.Tests/EffectEngineTests.cs` (20 facts + 1 theory).
//! Legacy firmware slots 1..=3 are zero-based slots 0..=2 here, and the legacy
//! condition mask bit `1 << slot` is `1 << (slot - 1)`.

mod common;

use common::*;
use logicontrol_engine::{Coordinator, EffectEngine};
use logicontrol_protocol::FirmwareSlotOperation;
use logicontrol_protocol::ipc::StartFlags;
use logicontrol_protocol::ipc::{ResultCode, limits};
use logicontrol_protocol::validate::MAXIMUM_EFFECTS_PER_SESSION;
use logicontrol_protocol::{
    EffectCommon, EffectEnvelope, EffectParameters, EffectPlaybackState, RuntimeSettings, Waveform,
};

fn force(engine: &mut EffectEngine, now: i64) -> i32 {
    engine.render(us(now)).software_force
}

fn in_range(value: i32, low: i32, high: i32) {
    assert!(
        (low..=high).contains(&value),
        "{value} not in {low}..={high}"
    );
}

#[test]
fn broker_and_protocol_ipc_boundaries_match() {
    // v2 equivalent of the legacy frame-size/version check: the engine's bounds
    // come from the IPC contract.
    assert_eq!(EffectEngine::EFFECT_CAPACITY, MAXIMUM_EFFECTS_PER_SESSION);
    assert_eq!(
        Coordinator::MAXIMUM_SESSIONS,
        limits::MAX_PROVIDER_SESSIONS as usize
    );
    assert_eq!(
        Coordinator::OWNER_LEASE.as_micros(),
        i64::from(limits::OWNER_LEASE_MS) * 1_000
    );
    assert_eq!(
        Coordinator::HEARTBEAT_INTERVAL.as_micros(),
        i64::from(limits::HEARTBEAT_MS) * 1_000
    );
}

#[test]
fn condition_slots_allocate_lowest_free_and_reject_fourth() {
    let mut engine = EffectEngine::new();
    let handles: Vec<u32> = (0..4).map(|_| download(&mut engine, spring())).collect();
    assert_eq!(
        engine.start(us(0), handles[0], 1, StartFlags::RESTART),
        Ok(())
    );
    assert_eq!(
        engine.start(us(0), handles[1], 1, StartFlags::RESTART),
        Ok(())
    );
    assert_eq!(
        engine.start(us(0), handles[2], 1, StartFlags::RESTART),
        Ok(())
    );
    assert_eq!(
        engine.start(us(0), handles[3], 1, StartFlags::RESTART),
        Err(ResultCode::DeviceFull)
    );

    for slot in 0..3u8 {
        let change = engine.pop_condition_change().expect("change");
        assert_eq!(change.slot, slot);
        assert_eq!(change.change.operation(), FirmwareSlotOperation::Start);
    }
}

#[test]
fn condition_slot_survives_pause_and_is_reused_after_stop() {
    let mut engine = EffectEngine::new();
    let first = download(&mut engine, spring());
    let second = download(&mut engine, spring());
    engine.start(us(0), first, 1, StartFlags::RESTART).unwrap();
    let start = engine.pop_condition_change().unwrap();

    engine.pause(us(0));
    let paused = engine.pop_condition_change().unwrap();
    assert_eq!(paused.change.operation(), FirmwareSlotOperation::Stop);
    assert_eq!(paused.slot, start.slot);
    engine.continue_playback(us(0));
    let resume = engine.pop_condition_change().unwrap();
    assert_eq!(resume.change.operation(), FirmwareSlotOperation::Start);
    assert_eq!(resume.slot, start.slot);

    engine.stop(first).unwrap();
    let stop = engine.pop_condition_change().unwrap();
    assert_eq!(stop.change.operation(), FirmwareSlotOperation::Stop);
    engine.start(us(0), second, 1, StartFlags::RESTART).unwrap();
    let reused = engine.pop_condition_change().unwrap();
    assert_eq!(reused.slot, start.slot);
}

#[test]
fn sine_uses_direct_input_quarter_phases() {
    let mut engine = EffectEngine::new();
    let handle = download(
        &mut engine,
        periodic(common(4_000), Waveform::Sine, 10_000, 0, 0, 4_000),
    );
    engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();

    in_range(force(&mut engine, 0), -3, 3);
    in_range(force(&mut engine, 1_000), 9_995, 10_000);
    in_range(force(&mut engine, 2_000), -3, 3);
    in_range(force(&mut engine, 3_000), -10_000, -9_995);
}

#[test]
fn every_periodic_waveform_uses_direct_input_quarter_phases() {
    // [Theory] with five InlineData rows.
    let rows = [
        (Waveform::Square, [10_000, 10_000, -10_000, -10_000]),
        (Waveform::Sine, [0, 10_000, 0, -10_000]),
        (Waveform::Triangle, [10_000, 0, -10_000, 0]),
        (Waveform::SawtoothUp, [-10_000, -5_000, 0, 5_000]),
        (Waveform::SawtoothDown, [10_000, 5_000, 0, -5_000]),
    ];
    for (waveform, expected) in rows {
        let mut engine = EffectEngine::new();
        let handle = download(
            &mut engine,
            periodic(common(4_000), waveform, 10_000, 0, 0, 4_000),
        );
        engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();
        for (quarter, expected) in expected.iter().enumerate() {
            let value = force(&mut engine, quarter as i64 * 1_000);
            in_range(value, expected - 3, expected + 3);
        }
    }
}

#[test]
fn infinite_periodic_effect_preserves_phase_across_fixed_point_rollover() {
    const ROLLOVER: i64 = 1 << 32;
    const PERIOD: u32 = 7_001;

    fn render_sine_at(elapsed: i64) -> i32 {
        let mut engine = EffectEngine::new();
        let handle = download(
            &mut engine,
            periodic(common(INFINITE), Waveform::Sine, 10_000, 0, 0, PERIOD),
        );
        engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();
        engine.render(us(elapsed)).software_force
    }

    for offset in [-1i64, 0, 1] {
        let elapsed = ROLLOVER + offset;
        assert_eq!(
            render_sine_at(elapsed % i64::from(PERIOD)),
            render_sine_at(elapsed)
        );
    }
}

#[test]
fn pause_freezes_effect_time() {
    let mut engine = EffectEngine::new();
    let handle = download(&mut engine, ramp(common(10_000), 0, 10_000));
    engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();
    assert_eq!(force(&mut engine, 2_000), 2_000);

    engine.pause(us(2_000));
    assert_eq!(force(&mut engine, 7_000), 0);
    engine.continue_playback(us(7_000));
    assert_eq!(force(&mut engine, 7_000), 2_000);
}

#[test]
fn stop_all_retains_downloads_and_reset_invalidates_handles() {
    let mut engine = EffectEngine::new();
    let handle = download(&mut engine, constant(common(10_000), 1_000));
    engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();
    engine.stop_all();
    assert_eq!(engine.state(handle), Some(EffectPlaybackState::Stopped));
    engine.reset();
    assert_eq!(engine.state(handle), None);
}

#[test]
fn custom_effect_uses_sample_and_hold() {
    let mut engine = EffectEngine::new();
    let handle = download(
        &mut engine,
        custom(common_with_period(4_000, 1_000), &[100, 200, 300, 400]),
    );
    engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();
    assert_eq!(force(&mut engine, 1_999), 200);
}

#[test]
fn delayed_condition_reserves_slot_but_does_not_activate_firmware_early() {
    let mut engine = EffectEngine::new();
    let mut delayed = spring();
    delayed.common = EffectCommon {
        start_delay_us: 5_000,
        ..common(10_000)
    };
    let handle = download(&mut engine, delayed);
    engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();
    assert!(engine.pop_condition_change().is_none());
    assert_eq!(engine.render(us(0)).condition_slot_mask, 0b1);
    engine.render(us(4_999));
    assert!(engine.pop_condition_change().is_none());
    engine.render(us(5_000));
    let started = engine.pop_condition_change().expect("start");
    assert_eq!(started.change.operation(), FirmwareSlotOperation::Start);
    assert_eq!(started.slot, 0);
}

#[test]
fn actuator_mute_stops_conditions_without_advancing_or_releasing_their_slots() {
    let mut engine = EffectEngine::new();
    let handle = download(&mut engine, spring());
    engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();
    let started = engine.pop_condition_change().unwrap();
    engine.set_actuators_enabled(false);
    let stopped = engine.pop_condition_change().unwrap();
    assert_eq!(stopped.change.operation(), FirmwareSlotOperation::Stop);
    assert_eq!(stopped.slot, started.slot);
    assert!(engine.has_active_effects());

    engine.set_actuators_enabled(true);
    let resumed = engine.pop_condition_change().unwrap();
    assert_eq!(resumed.change.operation(), FirmwareSlotOperation::Start);
    assert_eq!(resumed.slot, started.slot);
}

#[test]
fn condition_gain_updates_are_applied_in_documented_order() {
    let mut engine = EffectEngine::new();
    let mut definition = spring();
    definition.common.gain = 8_000;
    if let EffectParameters::Condition(condition) = &mut definition.parameters {
        condition.positive_coefficient = 10_000;
    }
    engine
        .set_runtime_settings(RuntimeSettings {
            spring_gain: 10_000,
            master_gain: 5_000,
            ..RuntimeSettings::DEFAULT
        })
        .unwrap();
    engine.set_game_gain(5_000).unwrap();
    let handle = download(&mut engine, definition);
    engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();
    let change = engine.pop_condition_change().unwrap();
    let parameters = change.change.parameters().unwrap();
    assert_eq!(parameters.positive_coefficient, 2_000);
    assert_eq!(parameters.positive_saturation, 2_000);

    engine
        .set_runtime_settings(RuntimeSettings {
            spring_gain: 5_000,
            master_gain: 5_000,
            ..RuntimeSettings::DEFAULT
        })
        .unwrap();
    let refreshed = engine.pop_condition_change().unwrap();
    assert_eq!(refreshed.change.operation(), FirmwareSlotOperation::Update);
    let parameters = refreshed.change.parameters().unwrap();
    assert_eq!(parameters.positive_coefficient, 2_000);
    assert_eq!(parameters.positive_saturation, 1_000);
}

#[test]
fn soft_range_overrides_slot_zero_at_boundary_and_restores_current_mix_on_release() {
    let mut engine = EffectEngine::new();
    engine
        .set_runtime_settings(RuntimeSettings {
            range_degrees: 540,
            boundary_force: 3_000,
            ..RuntimeSettings::DEFAULT
        })
        .unwrap();
    let handle = download(&mut engine, constant(common(INFINITE), 1_250));
    engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();
    assert_eq!(force(&mut engine, 0), 1_250);

    // Deviation from the legacy test: the end-stop pushes back towards centre
    // under the corrected sign convention (positive turns right; hardware
    // observation 2026-11-29), so the high (right) end is negative and the
    // low (left) end positive. Legacy asserted the opposite signs.
    assert_eq!(engine.observe_steering_position(16_127), Ok(()));
    assert_eq!(force(&mut engine, 0), -3_000);
    engine
        .upsert(handle, constant(common(INFINITE), 2_500))
        .unwrap();
    assert_eq!(force(&mut engine, 0), -3_000);
    engine.observe_steering_position(15_359).unwrap();
    assert_eq!(force(&mut engine, 0), 2_500);

    engine.observe_steering_position(256).unwrap();
    assert_eq!(force(&mut engine, 0), 3_000);
    engine.observe_steering_position(1_024).unwrap();
    assert_eq!(force(&mut engine, 0), 2_500);
}

#[test]
fn dynamic_periodic_update_preserves_phase_unless_explicitly_restarted() {
    let mut engine = EffectEngine::new();
    let sine = periodic(common(10_000), Waveform::Sine, 10_000, 0, 0, 4_000);
    let handle = download(&mut engine, sine);
    engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();
    in_range(force(&mut engine, 1_000), 9_995, 10_000);

    let half = periodic(common(10_000), Waveform::Sine, 5_000, 0, 0, 4_000);
    engine.upsert(handle, half).unwrap();
    in_range(force(&mut engine, 1_000), 4_995, 5_000);
    engine
        .start(us(1_000), handle, 1, StartFlags::RESTART)
        .unwrap();
    in_range(force(&mut engine, 1_000), -3, 3);
}

#[test]
fn envelope_rearticulates_for_every_iteration() {
    let mut engine = EffectEngine::new();
    let effect_common = EffectCommon {
        envelope: Some(EffectEnvelope {
            attack_level: 0,
            attack_time_us: 500,
            fade_level: 10_000,
            fade_time_us: 0,
        }),
        ..common(1_000)
    };
    let handle = download(&mut engine, constant(effect_common, 10_000));
    engine.start(us(0), handle, 2, StartFlags::RESTART).unwrap();
    assert_eq!(force(&mut engine, 250), 5_000);
    assert_eq!(force(&mut engine, 1_250), 5_000);
    assert_eq!(force(&mut engine, 2_000), 0);
    assert_eq!(engine.state(handle), Some(EffectPlaybackState::Completed));
}

#[test]
fn solo_stops_other_effects_before_condition_slot_allocation() {
    let mut engine = EffectEngine::new();
    let first = download(&mut engine, spring());
    let solo = download(&mut engine, spring());
    engine.start(us(0), first, 1, StartFlags::RESTART).unwrap();
    let first_start = engine.pop_condition_change().unwrap();
    engine
        .start(us(0), solo, 1, StartFlags::SOLO | StartFlags::RESTART)
        .unwrap();

    let first_stop = engine.pop_condition_change().unwrap();
    assert_eq!(first_stop.change.operation(), FirmwareSlotOperation::Stop);
    assert_eq!(first_stop.slot, first_start.slot);
    let solo_start = engine.pop_condition_change().unwrap();
    assert_eq!(solo_start.change.operation(), FirmwareSlotOperation::Start);
    assert_eq!(solo_start.slot, first_start.slot);
    assert_eq!(engine.state(first), Some(EffectPlaybackState::Stopped));
}

#[test]
fn ramp_delay_midpoint_finite_end_and_iterations_follow_monotonic_time() {
    let mut engine = EffectEngine::new();
    let ramp_common = EffectCommon {
        start_delay_us: 2_000,
        ..common(4_000)
    };
    let handle = download(&mut engine, ramp(ramp_common, -10_000, 10_000));
    engine.start(us(0), handle, 2, StartFlags::RESTART).unwrap();

    assert_eq!(force(&mut engine, 1_999), 0);
    assert_eq!(force(&mut engine, 2_000), -10_000);
    assert_eq!(force(&mut engine, 4_000), 0);
    assert_eq!(force(&mut engine, 6_000), -10_000);
    assert_eq!(force(&mut engine, 10_000), 0);
    assert_eq!(engine.state(handle), Some(EffectPlaybackState::Completed));
}

#[test]
fn software_gain_order_includes_offset_direction_class_game_and_master_then_clamps_once() {
    let mut engine = EffectEngine::new();
    engine
        .set_runtime_settings(RuntimeSettings {
            periodic_gain: 5_000,
            master_gain: 5_000,
            ..RuntimeSettings::DEFAULT
        })
        .unwrap();
    engine.set_game_gain(5_000).unwrap();
    let periodic_common = EffectCommon {
        gain: 5_000,
        direction: -10_000,
        ..common(INFINITE)
    };
    let handle = download(
        &mut engine,
        periodic(periodic_common, Waveform::Square, 8_000, 2_000, 0, 4_000),
    );
    engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();

    let snapshot = engine.render(us(0));
    assert_eq!(snapshot.software_force, -625);
    assert_eq!(snapshot.unclamped_peak, 625);
    assert_eq!(snapshot.clipped_ticks, 0);
}

#[test]
fn actuators_off_suppresses_output_while_effect_time_continues() {
    let mut engine = EffectEngine::new();
    let handle = download(&mut engine, ramp(common(10_000), 0, 10_000));
    engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();
    engine.set_actuators_enabled(false);
    assert_eq!(force(&mut engine, 2_000), 0);
    engine.set_actuators_enabled(true);
    assert_eq!(force(&mut engine, 7_000), 7_000);
}

#[test]
fn software_mix_tracks_unclamped_peak_and_clip_ratio_inputs() {
    let mut engine = EffectEngine::new();
    let first = download(&mut engine, constant(common(INFINITE), 10_000));
    let second = download(&mut engine, constant(common(INFINITE), 10_000));
    engine.start(us(0), first, 1, StartFlags::RESTART).unwrap();
    engine.start(us(0), second, 1, StartFlags::RESTART).unwrap();

    let snapshot = engine.render(us(0));
    assert_eq!(snapshot.software_force, 10_000);
    assert_eq!(snapshot.unclamped_peak, 20_000);
    assert_eq!(snapshot.clipped_ticks, 1);
    assert_eq!(snapshot.rendered_ticks, 1);
}

#[test]
fn natural_condition_completion_releases_its_slot_for_lowest_free_reuse() {
    let mut engine = EffectEngine::new();
    let mut finite = spring();
    finite.common = common(1_000);
    let finite = download(&mut engine, finite);
    let next = download(&mut engine, spring());
    engine.start(us(0), finite, 1, StartFlags::RESTART).unwrap();
    let started = engine.pop_condition_change().unwrap();
    engine.render(us(1_000));
    let stopped = engine.pop_condition_change().unwrap();
    assert_eq!(stopped.change.operation(), FirmwareSlotOperation::Stop);
    assert_eq!(stopped.slot, started.slot);

    assert_eq!(
        engine.start(us(1_000), next, 1, StartFlags::RESTART),
        Ok(())
    );
    let reused = engine.pop_condition_change().unwrap();
    assert_eq!(reused.slot, started.slot);
}
