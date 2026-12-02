// SPDX-License-Identifier: GPL-3.0-or-later

//! One focused regression test per legacy defect fixed in the rewrite. The
//! numbers match the fix list in the crate's commit message and in
//! `tests/legacy_traces.rs`.

mod common;

use common::*;
use logicontrol_common::SessionId;
use logicontrol_engine::{
    Coordinator, CoordinatorEvent, EffectEngine, Mixer, RangeLockState, SettingsPolicy,
};
use logicontrol_protocol::FirmwareSlotOperation;
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::{
    ConditionKind, EffectCommon, EffectDefinition, EffectPlaybackState, EffectUpdateMask,
    ForceTestDirection, ProviderDeviceCommand, RuntimeSettings, Waveform,
};

fn kinds(mixer: &mut dyn Mixer) -> Vec<(FirmwareSlotOperation, u8, u32)> {
    drain_changes(mixer)
        .into_iter()
        .map(|change| (change.change.operation(), change.slot, change.handle))
        .collect()
}

fn events(coordinator: &mut Coordinator) -> Vec<CoordinatorEvent> {
    let mut out = Vec::new();
    coordinator.drain_events(&mut out);
    out
}

fn upsert(coordinator: &mut Coordinator, session: SessionId, definition: &EffectDefinition) -> u32 {
    coordinator
        .upsert_effect(us(0), session, 0, EffectUpdateMask::ALL, definition, false)
        .unwrap()
}

use FirmwareSlotOperation::{Start, Stop, Update};

// ------------------------------------------------------------------ fix 1

struct ProfilePolicy;

const PROFILE: RuntimeSettings = RuntimeSettings {
    range_degrees: 900,
    master_gain: 4_000,
    ..RuntimeSettings::DEFAULT
};

impl SettingsPolicy for ProfilePolicy {
    fn settings_for_owner(&mut self, _path: Option<&str>) -> Option<RuntimeSettings> {
        Some(PROFILE)
    }

    fn settings_when_unowned(&mut self) -> Option<RuntimeSettings> {
        None
    }
}

#[test]
fn fix_01_failed_claim_leaves_runtime_settings_exactly_as_they_were() {
    let mut coordinator = Coordinator::new(Box::new(ProfilePolicy));
    let before = RuntimeSettings {
        range_degrees: 540,
        boundary_force: 2_000,
        ..RuntimeSettings::DEFAULT
    };
    coordinator.set_runtime_settings(us(0), before).unwrap();
    coordinator.set_range_lock_enabled(us(0), true);
    coordinator.observe_steering_position(us(0), 0).unwrap();
    assert_eq!(
        coordinator.range_lock_state(),
        RangeLockState::LowEndEngaged
    );
    let session = coordinator.open_session(us(0), None).unwrap();
    let handle = download_constant(&mut coordinator, session);

    // The profile (range 900, which would clear the range lock) is applied
    // during the attempt; the start then fails.
    assert_eq!(
        coordinator.start_effect(us(0), session, handle + 99, 1, false, true),
        Err(ResultCode::NotFound)
    );
    assert_eq!(coordinator.runtime_settings(), before);
    assert_eq!(
        coordinator.range_lock_state(),
        RangeLockState::LowEndEngaged
    );
    assert_eq!(
        coordinator.session_engine(session).unwrap().settings(),
        before
    );
    assert_eq!(coordinator.owner_session(), None);
    assert!(events(&mut coordinator).is_empty());

    // A successful claim applies it and reports it.
    coordinator
        .start_effect(us(0), session, handle, 1, false, true)
        .unwrap();
    assert_eq!(coordinator.runtime_settings(), PROFILE);
    assert_eq!(
        events(&mut coordinator)[0],
        CoordinatorEvent::ProfileSettingsApplied { settings: PROFILE }
    );
}

// ------------------------------------------------------------------ fix 2

#[test]
fn fix_02_claim_starts_with_a_full_lease() {
    let lease = Coordinator::OWNER_LEASE.as_micros();
    let mut coordinator = Coordinator::default();
    let session = coordinator.open_session(us(0), None).unwrap();
    let handle = download_constant(&mut coordinator, session);
    // Idle (no heartbeat) for longer than the lease, then claim.
    let claim = 400_000;
    coordinator
        .start_effect(us(claim), session, handle, 1, false, true)
        .unwrap();
    assert_eq!(coordinator.render(us(claim + 2_000)).software_force, 1_000);
    assert_eq!(coordinator.owner_session(), Some(session));
    coordinator.render(us(claim + lease));
    assert_eq!(coordinator.owner_session(), Some(session));
    coordinator.render(us(claim + lease + 1));
    assert_eq!(coordinator.owner_session(), None);
}

#[test]
fn fix_02_every_session_scoped_call_renews_the_lease() {
    let lease = Coordinator::OWNER_LEASE.as_micros();
    type Call = fn(&mut Coordinator, SessionId, u32, i64);
    let calls: [(&str, Call); 6] = [
        ("upsert", |c, s, h, t| {
            c.upsert_effect(
                us(t),
                s,
                h,
                EffectUpdateMask::GAIN,
                &constant(common(INFINITE), 1_000),
                false,
            )
            .unwrap();
        }),
        ("start (no restart)", |c, s, h, t| {
            c.start_effect(us(t), s, h, 1, false, false).unwrap();
        }),
        ("set gain", |c, s, _, t| {
            c.set_gain(us(t), s, 10_000).unwrap()
        }),
        ("device command", |c, s, _, t| {
            c.device_command(us(t), s, ProviderDeviceCommand::ActuatorsOn)
                .unwrap();
        }),
        ("failed stop", |c, s, _, t| {
            assert_eq!(c.stop_effect(us(t), s, 999), Err(ResultCode::NotFound));
        }),
        ("failed destroy", |c, s, _, t| {
            assert_eq!(c.destroy_effect(us(t), s, 999), Err(ResultCode::NotFound));
        }),
    ];
    for (name, call) in calls {
        let mut coordinator = Coordinator::default();
        let session = coordinator.open_session(us(0), None).unwrap();
        let handle = download_constant(&mut coordinator, session);
        coordinator
            .start_effect(us(0), session, handle, 1, false, true)
            .unwrap();
        call(&mut coordinator, session, handle, 300_000);
        coordinator.render(us(300_000 + lease));
        assert_eq!(coordinator.owner_session(), Some(session), "{name}");
        coordinator.render(us(300_000 + lease + 1));
        assert_eq!(coordinator.owner_session(), None, "{name}");
    }
}

// ------------------------------------------------------------------ fix 3

#[test]
fn fix_03_closed_owner_is_gone_at_once_but_its_stops_are_delivered() {
    let mut coordinator = Coordinator::default();
    coordinator.set_device_ready(us(0), true);
    let session = coordinator.open_session(us(0), None).unwrap();
    let handle = upsert(&mut coordinator, session, &spring());
    coordinator
        .start_effect(us(0), session, handle, 1, false, true)
        .unwrap();
    assert_eq!(kinds(&mut coordinator), vec![(Start, 0, handle)]);

    coordinator.close_session(us(1), session).unwrap();
    assert_eq!(
        coordinator.heartbeat(us(1), session),
        Err(ResultCode::SessionLost)
    );
    assert_eq!(coordinator.session_count(), 0);
    assert_eq!(coordinator.global_status().session_count, 0);
    assert_eq!(
        coordinator.device_state(session),
        Err(ResultCode::SessionLost)
    );
    assert!(coordinator.session_engine(session).is_none());
    // Not blocked by the closed session.
    assert_eq!(
        coordinator.set_force_test(us(1), SessionId::new(5).unwrap(), ForceTestDirection::Left),
        Ok(())
    );
    assert_eq!(kinds(&mut coordinator), vec![(Stop, 0, handle)]);
}

#[test]
fn fix_03_expired_owner_is_gone_at_once_but_its_stops_are_delivered() {
    let mut coordinator = Coordinator::default();
    let session = coordinator.open_session(us(0), None).unwrap();
    let handle = upsert(&mut coordinator, session, &spring());
    coordinator
        .start_effect(us(0), session, handle, 1, false, true)
        .unwrap();
    let _ = drain_changes(&mut coordinator);
    coordinator.render(us(Coordinator::OWNER_LEASE.as_micros() + 1));
    assert_eq!(coordinator.session_count(), 0);
    assert_eq!(
        coordinator.heartbeat(us(1), session),
        Err(ResultCode::SessionLost)
    );
    assert_eq!(kinds(&mut coordinator), vec![(Stop, 0, handle)]);
}

// ------------------------------------------------------------------ fix 4

#[test]
fn fix_04_non_owner_stop_all_and_reset_touch_only_its_own_effects() {
    for command in [ProviderDeviceCommand::StopAll, ProviderDeviceCommand::Reset] {
        let mut coordinator = Coordinator::default();
        let owner = coordinator.open_session(us(0), None).unwrap();
        let other = coordinator.open_session(us(0), None).unwrap();
        let spring_handle = upsert(&mut coordinator, owner, &spring());
        coordinator
            .start_effect(us(0), owner, spring_handle, 1, false, true)
            .unwrap();
        let other_handle = download_constant(&mut coordinator, other);
        let _ = drain_changes(&mut coordinator);
        assert!(!coordinator.take_stop_all_barrier());

        coordinator.device_command(us(1), other, command).unwrap();

        assert!(!coordinator.take_stop_all_barrier(), "{command:?}");
        assert!(drain_changes(&mut coordinator).is_empty(), "{command:?}");
        assert_eq!(coordinator.owner_session(), Some(owner));
        assert_eq!(
            coordinator.effect_status(owner, spring_handle),
            Ok(EffectPlaybackState::Playing)
        );
        let expected = match command {
            ProviderDeviceCommand::StopAll => Ok(EffectPlaybackState::Stopped),
            _ => Err(ResultCode::NotFound),
        };
        assert_eq!(coordinator.effect_status(other, other_handle), expected);
    }

    // The owner's StopAll still sets the barrier and stops its slots.
    let mut coordinator = Coordinator::default();
    let owner = coordinator.open_session(us(0), None).unwrap();
    let handle = upsert(&mut coordinator, owner, &spring());
    coordinator
        .start_effect(us(0), owner, handle, 1, false, true)
        .unwrap();
    let _ = drain_changes(&mut coordinator);
    coordinator
        .device_command(us(1), owner, ProviderDeviceCommand::StopAll)
        .unwrap();
    assert!(coordinator.take_stop_all_barrier());
    assert_eq!(kinds(&mut coordinator), vec![(Stop, 0, handle)]);
    assert_eq!(coordinator.owner_session(), None);
}

// ------------------------------------------------------------------ fix 5

fn locked_owner() -> (Coordinator, SessionId) {
    let mut coordinator = Coordinator::default();
    coordinator
        .set_runtime_settings(
            us(0),
            RuntimeSettings {
                range_degrees: 540,
                boundary_force: 3_000,
                ..RuntimeSettings::DEFAULT
            },
        )
        .unwrap();
    coordinator.set_range_lock_enabled(us(0), true);
    let session = coordinator.open_session(us(0), None).unwrap();
    let handle = download_constant(&mut coordinator, session);
    coordinator
        .start_effect(us(0), session, handle, 1, false, true)
        .unwrap();
    (coordinator, session)
}

#[test]
fn fix_05_boundary_force_stays_during_pause_and_never_with_actuators_off() {
    let (mut coordinator, session) = locked_owner();
    assert_eq!(coordinator.render(us(0)).software_force, 1_000);
    coordinator.observe_steering_position(us(0), 100).unwrap();
    // The low (left) end pushes right, back towards centre: positive.
    assert_eq!(coordinator.render(us(0)).software_force, 3_000);

    coordinator
        .device_command(us(0), session, ProviderDeviceCommand::Pause)
        .unwrap();
    assert_eq!(coordinator.render(us(0)).software_force, 3_000);
    coordinator.observe_steering_position(us(0), 8_000).unwrap();
    assert_eq!(coordinator.render(us(0)).software_force, 0, "paused mix");
    coordinator.observe_steering_position(us(0), 100).unwrap();

    coordinator
        .device_command(us(0), session, ProviderDeviceCommand::ActuatorsOff)
        .unwrap();
    assert_eq!(coordinator.render(us(0)).software_force, 0);
    coordinator
        .device_command(us(0), session, ProviderDeviceCommand::Continue)
        .unwrap();
    assert_eq!(coordinator.render(us(0)).software_force, 0);
    assert!(
        coordinator.has_active_effects(),
        "the owner's effect is active"
    );

    coordinator
        .device_command(us(0), session, ProviderDeviceCommand::ActuatorsOn)
        .unwrap();
    assert_eq!(coordinator.render(us(0)).software_force, 3_000);
}

#[test]
fn fix_05_engine_uses_the_same_rule() {
    let mut engine = EffectEngine::new();
    engine
        .set_runtime_settings(RuntimeSettings {
            range_degrees: 540,
            boundary_force: 2_500,
            ..RuntimeSettings::DEFAULT
        })
        .unwrap();
    let handle = download(&mut engine, constant(common(INFINITE), 1_000));
    engine.start(us(0), handle, 1, false, true).unwrap();
    engine.observe_steering_position(16_383).unwrap();
    engine.pause(us(0));
    // The high (right) end pushes left, back towards centre: negative.
    assert_eq!(engine.render(us(0)).software_force, -2_500);
    engine.set_actuators_enabled(false).unwrap();
    assert_eq!(engine.render(us(0)).software_force, 0);
}

// ------------------------------------------------------------------ fix 6

#[test]
fn fix_06_start_during_pause_takes_effect_on_continue() {
    let mut engine = EffectEngine::new();
    let ramp_handle = download(&mut engine, ramp(common(10_000), 0, 10_000));
    let spring_handle = download(&mut engine, spring());
    engine.pause(us(1_000));
    engine
        .start(us(2_000), ramp_handle, 1, false, true)
        .unwrap();
    engine
        .start(us(2_000), spring_handle, 1, false, true)
        .unwrap();
    assert_eq!(engine.state(ramp_handle), Some(EffectPlaybackState::Paused));
    assert_eq!(
        engine.state(spring_handle),
        Some(EffectPlaybackState::Paused)
    );

    let snapshot = engine.render(us(3_000));
    assert_eq!(snapshot.software_force, 0);
    assert_eq!(snapshot.active_effect_count, 2);
    assert!(
        engine.pop_condition_change().is_none(),
        "no firmware output"
    );
    engine.render(us(4_000));
    assert!(engine.pop_condition_change().is_none());

    // The effects' clocks start at the continue, like already-playing
    // effects resume where they stopped.
    engine.continue_playback(us(5_000)).unwrap();
    let started = engine.pop_condition_change().unwrap();
    assert_eq!(
        (started.change.operation(), started.handle),
        (Start, spring_handle)
    );
    assert_eq!(
        engine.state(ramp_handle),
        Some(EffectPlaybackState::Playing)
    );
    assert_eq!(engine.render(us(5_000)).software_force, 0);
    assert_eq!(engine.render(us(7_000)).software_force, 2_000);
}

#[test]
fn fix_06_start_delay_of_an_effect_started_during_pause_counts_from_continue() {
    let mut engine = EffectEngine::new();
    let delayed = constant(
        EffectCommon {
            start_delay_us: 1_000,
            ..common(INFINITE)
        },
        4_000,
    );
    let handle = download(&mut engine, delayed);
    engine.pause(us(0));
    engine.start(us(500), handle, 1, false, true).unwrap();
    engine.continue_playback(us(10_000)).unwrap();
    assert_eq!(engine.render(us(10_999)).software_force, 0);
    assert_eq!(engine.state(handle), Some(EffectPlaybackState::Delayed));
    assert_eq!(engine.render(us(11_000)).software_force, 4_000);
}

#[test]
fn fix_06_coordinator_start_during_pause() {
    let mut coordinator = Coordinator::default();
    let session = coordinator.open_session(us(0), None).unwrap();
    let handle = upsert(&mut coordinator, session, &spring());
    coordinator
        .device_command(us(0), session, ProviderDeviceCommand::Pause)
        .unwrap();
    coordinator
        .start_effect(us(0), session, handle, 1, false, true)
        .unwrap();
    assert_eq!(coordinator.render(us(1_000)).software_force, 0);
    assert!(drain_changes(&mut coordinator).is_empty());
    coordinator
        .device_command(us(2_000), session, ProviderDeviceCommand::Continue)
        .unwrap();
    assert_eq!(kinds(&mut coordinator), vec![(Start, 0, handle)]);
}

// ------------------------------------------------------------------ fix 7

#[test]
fn fix_07_restart_into_delay_stops_the_firmware_condition_for_the_delay() {
    let mut engine = EffectEngine::new();
    let mut delayed = spring();
    delayed.common.start_delay_us = 5_000;
    let handle = download(&mut engine, delayed);
    engine.start(us(0), handle, 1, false, true).unwrap();
    assert!(engine.pop_condition_change().is_none());
    engine.render(us(5_000));
    assert_eq!(
        engine.pop_condition_change().unwrap().change.operation(),
        Start
    );

    engine.start(us(6_000), handle, 1, false, true).unwrap();
    assert_eq!(engine.state(handle), Some(EffectPlaybackState::Delayed));
    let stopped = engine.pop_condition_change().unwrap();
    assert_eq!((stopped.change.operation(), stopped.slot), (Stop, 0));
    engine.render(us(10_999));
    assert!(engine.pop_condition_change().is_none());
    engine.render(us(11_000));
    let started = engine.pop_condition_change().unwrap();
    assert_eq!((started.change.operation(), started.slot), (Start, 0));
}

// ------------------------------------------------------------------ fix 8

#[test]
fn fix_08_kind_change_is_rejected_and_the_effect_keeps_playing() {
    let mut engine = EffectEngine::new();
    let handle = download(&mut engine, spring());
    engine.start(us(0), handle, 1, false, true).unwrap();
    let _ = engine.pop_condition_change();
    let damper = condition(common(INFINITE), ConditionKind::Damper, 1_000, 1_000);
    assert_eq!(
        engine.upsert(handle, damper.clone(), false),
        Err(ResultCode::InvalidArgument)
    );
    assert_eq!(
        engine.upsert(handle, constant(common(INFINITE), 1), false),
        Err(ResultCode::InvalidArgument)
    );
    assert_eq!(engine.definition(handle), Some(&spring()));
    assert_eq!(engine.state(handle), Some(EffectPlaybackState::Playing));
    assert_eq!(engine.render(us(0)).condition_slot_mask, 0b1);
    assert!(engine.pop_condition_change().is_none());

    // Unreachable through the coordinator: merge already rejects kind changes.
    let mut coordinator = Coordinator::default();
    let session = coordinator.open_session(us(0), None).unwrap();
    let handle = upsert(&mut coordinator, session, &spring());
    assert_eq!(
        coordinator.upsert_effect(
            us(0),
            session,
            handle,
            EffectUpdateMask::ALL,
            &damper,
            false
        ),
        Err(ResultCode::InvalidArgument)
    );
}

// ------------------------------------------------------------------ fix 9

#[test]
fn fix_09_failed_open_has_no_side_effects() {
    let mut coordinator = Coordinator::default();
    coordinator.set_device_ready(us(0), true);
    for _ in 0..Coordinator::MAXIMUM_SESSIONS {
        coordinator.open_session(us(0), None).unwrap();
    }
    let _ = events(&mut coordinator);
    let _ = coordinator.take_stop_all_barrier();
    assert_eq!(
        coordinator.open_session(us(0), None),
        Err(ResultCode::DeviceFull)
    );
    assert!(!coordinator.take_stop_all_barrier());
    assert!(events(&mut coordinator).is_empty());
    // The next successful open still gets the next identifier.
    let first = SessionId::new(1).unwrap();
    coordinator.close_session(us(0), first).unwrap();
    assert_eq!(
        coordinator.open_session(us(0), None),
        Ok(SessionId::new(Coordinator::MAXIMUM_SESSIONS as u64 + 1).unwrap())
    );
}

// ----------------------------------------------------------------- fix 10

#[test]
fn fix_10_engaged_range_lock_keeps_the_mixer_active_without_an_owner() {
    let mut coordinator = Coordinator::default();
    coordinator
        .set_runtime_settings(
            us(0),
            RuntimeSettings {
                range_degrees: 540,
                boundary_force: 3_000,
                ..RuntimeSettings::DEFAULT
            },
        )
        .unwrap();
    coordinator.set_range_lock_enabled(us(0), true);
    assert!(!coordinator.has_active_effects());
    coordinator.observe_steering_position(us(0), 0).unwrap();
    assert!(coordinator.has_active_effects());
    assert!(coordinator.global_status().has_active_effects);
    // Low (left) end: pushes right, back towards centre.
    assert_eq!(coordinator.render(us(0)).software_force, 3_000);

    // A zero boundary force produces nothing, so nothing needs rendering.
    coordinator
        .set_runtime_settings(
            us(0),
            RuntimeSettings {
                range_degrees: 540,
                boundary_force: 0,
                ..RuntimeSettings::DEFAULT
            },
        )
        .unwrap();
    assert!(!coordinator.has_active_effects());
}

// ----------------------------------------------------------------- fix 11

#[test]
fn fix_11_kept_each_iteration_replays_envelope_and_phase() {
    // DirectInput: "the envelope is re-articulated with each iteration"; each
    // iteration plays the effect from its beginning, so the waveform phase
    // restarts too. The legacy behaviour already matched.
    let mut engine = EffectEngine::new();
    let handle = download(
        &mut engine,
        periodic(common(3_000), Waveform::Sine, 10_000, 0, 0, 4_000),
    );
    engine.start(us(0), handle, 2, false, true).unwrap();
    for t in [0, 700, 1_000, 2_999] {
        let first = engine.render(us(t)).software_force;
        let second = engine.render(us(t + 3_000)).software_force;
        let _ = engine.render(us(t));
        assert_eq!(first, second, "t = {t}");
    }
}

// ----------------------------------------------------------------- fix 12

#[test]
fn fix_12_condition_changes_coalesce_per_slot_and_keep_stop_before_start() {
    let mut engine = EffectEngine::new();
    let first = download(&mut engine, spring());
    let second = download(&mut engine, spring());
    let third = download(&mut engine, spring());

    // Start then pause before the runtime drained: the Start was never
    // delivered, only the (harmless) Stop remains.
    engine.start(us(0), first, 1, false, true).unwrap();
    engine.pause(us(0));
    assert_eq!(kinds(&mut engine), vec![(Stop, 0, first)]);

    // Pause/continue round trip keeps Stop before Start.
    engine.continue_playback(us(0)).unwrap();
    let _ = kinds(&mut engine);
    engine.pause(us(1));
    engine.continue_playback(us(2)).unwrap();
    assert_eq!(
        kinds(&mut engine),
        vec![(Stop, 0, first), (Start, 0, first)]
    );

    // Start then Update: one Start with the latest parameters, in the order
    // the slots were first touched.
    engine.start(us(2), second, 1, false, true).unwrap();
    engine.start(us(2), third, 1, false, true).unwrap();
    engine.set_game_gain(5_000).unwrap();
    let changes = drain_changes(&mut engine);
    let summary: Vec<_> = changes
        .iter()
        .map(|c| (c.change.operation(), c.slot))
        .collect();
    assert_eq!(summary, vec![(Start, 1), (Start, 2), (Update, 0)]);
    assert!(
        changes
            .iter()
            .all(|c| c.change.parameters().unwrap().positive_coefficient == 2_500)
    );

    // Solo: every Stop precedes the Start that reuses a slot.
    engine.start(us(3), second, 1, true, true).unwrap();
    assert_eq!(
        kinds(&mut engine),
        vec![
            (Stop, 0, first),
            (Stop, 1, second),
            (Stop, 2, third),
            (Start, 0, second)
        ]
    );
}

// ---- Condition direction ------------------------------------------------------

/// A game may hand a condition effect a negative direction. The spring must
/// stay a centring spring: its coefficients keep their signs, and only the
/// direction's magnitude scales them (new-lg4ff ignores the direction of
/// conditions altogether). The first implementation multiplied the
/// coefficients by the signed direction, which made the spring push away
/// from centre.
#[test]
fn a_negative_direction_does_not_turn_a_spring_into_a_repelling_one() {
    use logicontrol_common::Micros;
    use logicontrol_engine::EffectEngine;
    use logicontrol_protocol::FirmwareSlotOperation;
    use logicontrol_protocol::{
        ConditionKind, ConditionParameters, EffectCommon, EffectDefinition, EffectParameters,
    };

    let spring = |direction: i32| EffectDefinition {
        common: EffectCommon {
            duration_us: EffectCommon::INFINITE_DURATION,
            start_delay_us: 0,
            sample_period_us: 0,
            gain: 10_000,
            direction,
            envelope: None,
            axis: 0,
        },
        parameters: EffectParameters::Condition(ConditionParameters {
            kind: ConditionKind::Spring,
            offset: 0,
            positive_coefficient: 6_000,
            negative_coefficient: 4_000,
            positive_saturation: 10_000,
            negative_saturation: 10_000,
            dead_band: 0,
        }),
    };

    let prepared = |direction: i32| {
        let mut engine = EffectEngine::new();
        let handle = engine.upsert(0, spring(direction), false).expect("upsert");
        engine
            .start(Micros(0), handle, 1, false, false)
            .expect("start");
        engine.render(Micros(0));
        let change = engine.pop_condition_change().expect("a condition change");
        assert_eq!(change.change.operation(), FirmwareSlotOperation::Start);
        change
            .change
            .parameters()
            .expect("start carries parameters")
    };

    let forward = prepared(10_000);
    let reversed = prepared(-10_000);
    assert_eq!(forward.positive_coefficient, 6_000);
    assert_eq!(forward.negative_coefficient, 4_000);
    assert_eq!(reversed, forward, "the direction's sign must not matter");

    // Half the direction magnitude halves the response, whatever its sign.
    assert_eq!(prepared(-5_000).positive_coefficient, 3_000);
    assert_eq!(prepared(5_000).positive_coefficient, 3_000);
}
