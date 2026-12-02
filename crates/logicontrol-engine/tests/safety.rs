// SPDX-License-Identifier: GPL-3.0-or-later

//! One test per safety behaviour required of the engine and coordinator.

mod common;

use common::*;
use logicontrol_common::{Micros, SessionId};
use logicontrol_engine::{Coordinator, CoordinatorEvent, EffectEngine, Mixer, SettingsPolicy};
use logicontrol_protocol::FirmwareSlotOperation;
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::ipc::StartFlags;
use logicontrol_protocol::{
    ConditionKind, EffectCommon, EffectPlaybackState, EffectUpdateMask, ForceTestDirection,
    ProviderDeviceCommand, RuntimeSettings, Waveform,
};

fn ready() -> Coordinator {
    let mut coordinator = Coordinator::default();
    coordinator.set_device_ready(true);
    coordinator
}

fn events(coordinator: &mut Coordinator) -> Vec<CoordinatorEvent> {
    let mut out = Vec::new();
    coordinator.drain_events(&mut out);
    out
}

fn start_spring(coordinator: &mut Coordinator, session: SessionId) -> u32 {
    let handle = coordinator
        .upsert_effect(us(0), session, 0, EffectUpdateMask::ALL, &spring())
        .unwrap();
    coordinator
        .start_effect(us(0), session, handle, 1, StartFlags::RESTART)
        .unwrap();
    handle
}

#[test]
fn software_force_is_clamped_after_all_gains() {
    let mut engine = EffectEngine::new();
    for _ in 0..16 {
        let handle = download(&mut engine, constant(common(INFINITE), 10_000));
        engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();
    }
    let snapshot = engine.render(us(0));
    assert_eq!(snapshot.software_force, 10_000);
    assert_eq!(snapshot.unclamped_peak, 160_000);
    assert_eq!(snapshot.clipped_ticks, 1);

    // Negative direction, with game and master gain applied before the one clamp.
    engine.reset();
    engine.set_game_gain(5_000).unwrap();
    engine
        .set_runtime_settings(RuntimeSettings {
            master_gain: 5_000,
            ..RuntimeSettings::DEFAULT
        })
        .unwrap();
    for _ in 0..16 {
        let effect_common = EffectCommon {
            direction: -10_000,
            ..common(INFINITE)
        };
        let handle = download(&mut engine, constant(effect_common, 10_000));
        engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();
    }
    let snapshot = engine.render(us(0));
    assert_eq!(snapshot.software_force, -10_000);
    assert_eq!(snapshot.unclamped_peak, 160_000);
}

#[test]
fn lease_expiry_resets_owner_requests_barrier_and_releases_ownership() {
    let mut coordinator = Coordinator::default();
    let owner = coordinator
        .open_session(us(0), Some("C:\\game.exe"))
        .unwrap();
    let handle = download_constant(&mut coordinator, owner);
    coordinator
        .start_effect(us(0), owner, handle, 1, StartFlags::RESTART)
        .unwrap();
    assert!(!coordinator.take_stop_all_barrier());
    let _ = events(&mut coordinator);

    assert_eq!(coordinator.render(us(350_000)).software_force, 1_000);
    let snapshot = coordinator.render(us(350_001));
    assert_eq!(snapshot.software_force, 0);
    assert!(coordinator.take_stop_all_barrier());
    assert_eq!(coordinator.owner_session(), None);
    assert!(!coordinator.has_active_effects());
    assert!(drain_changes(&mut coordinator).is_empty());
    // The expired session is removed once drained.
    assert_eq!(
        coordinator.heartbeat(us(350_001), owner),
        Err(ResultCode::SessionLost)
    );
    assert_eq!(
        events(&mut coordinator),
        vec![
            CoordinatorEvent::LeaseExpired { session: owner },
            CoordinatorEvent::OwnerChanged {
                session: None,
                executable_path: None
            }
        ]
    );
}

#[test]
fn emergency_stop_inhibits_output_stops_everything_and_refuses_until_reset() {
    let mut coordinator = ready();
    let session = coordinator.open_session(us(0), None).unwrap();
    let constant_handle = download_constant(&mut coordinator, session);
    coordinator
        .start_effect(us(0), session, constant_handle, 1, StartFlags::RESTART)
        .unwrap();
    let spring_handle = start_spring(&mut coordinator, session);
    let _ = coordinator.render(us(0));
    let _ = drain_changes(&mut coordinator);
    let _ = events(&mut coordinator);

    coordinator.emergency_stop();
    assert!(coordinator.is_output_inhibited());
    assert!(coordinator.take_stop_all_barrier());
    let changes = drain_changes(&mut coordinator);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].change.operation(), FirmwareSlotOperation::Stop);
    assert_eq!(changes[0].handle, spring_handle);
    assert_eq!(
        coordinator.effect_status(session, constant_handle),
        Ok(EffectPlaybackState::Stopped)
    );
    assert_eq!(coordinator.render(us(2)).software_force, 0);
    assert_eq!(
        coordinator.open_session(us(2), None),
        Err(ResultCode::EmergencyStopLatched)
    );
    assert_eq!(
        coordinator.start_effect(us(2), session, constant_handle, 1, StartFlags::RESTART),
        Err(ResultCode::EmergencyStopLatched)
    );
    assert_eq!(
        coordinator
            .device_state(session)
            .map(|s| s.emergency_stop_latched),
        Ok(true)
    );
    assert_eq!(
        events(&mut coordinator),
        vec![
            CoordinatorEvent::OwnerChanged {
                session: None,
                executable_path: None
            },
            CoordinatorEvent::EmergencyStopChanged { latched: true }
        ]
    );

    coordinator.reset_emergency_stop();
    assert!(!coordinator.is_output_inhibited());
    assert_eq!(
        coordinator.render(us(3)).software_force,
        0,
        "nothing restarts"
    );
    assert!(coordinator.open_session(us(3), None).is_ok());
    assert_eq!(
        events(&mut coordinator),
        vec![CoordinatorEvent::EmergencyStopChanged { latched: false }]
    );
}

#[test]
fn no_provider_command_can_latch_emergency_stop() {
    assert!(ProviderDeviceCommand::try_from(6).is_err());
    let mut coordinator = ready();
    let session = coordinator.open_session(us(0), None).unwrap();
    let handle = download_constant(&mut coordinator, session);
    coordinator
        .start_effect(us(0), session, handle, 1, StartFlags::RESTART)
        .unwrap();
    for value in 0..=u8::MAX {
        if let Ok(command) = ProviderDeviceCommand::try_from(value) {
            let _ = coordinator.device_command(us(0), session, command);
            assert!(!coordinator.is_emergency_stop_latched(), "command {value}");
        }
    }
}

#[test]
fn force_test_is_refused_with_provider_open_latched_or_without_device() {
    let control = SessionId::new(7).unwrap();
    let mut no_device = Coordinator::default();
    assert_eq!(
        no_device.set_force_test(us(0), control, ForceTestDirection::Left),
        Err(ResultCode::DeviceNotReady)
    );
    assert_eq!(
        no_device.set_force_test(us(0), control, ForceTestDirection::Stop),
        Ok(())
    );

    let mut with_provider = ready();
    with_provider.open_session(us(0), None).unwrap();
    assert_eq!(
        with_provider.set_force_test(us(0), control, ForceTestDirection::Right),
        Err(ResultCode::Conflict)
    );

    let mut latched = ready();
    latched.emergency_stop();
    assert_eq!(
        latched.set_force_test(us(0), control, ForceTestDirection::Right),
        Err(ResultCode::EmergencyStopLatched)
    );
    assert!(!latched.has_active_effects());

    // Control session 0 used to be refused with InvalidArgument; it is now
    // unrepresentable.
    assert_eq!(SessionId::new(0), None);
}

#[test]
fn force_test_ends_with_barrier_on_every_end_condition() {
    let control = SessionId::new(7).unwrap();
    type Ender = (&'static str, fn(&mut Coordinator));
    let enders: [Ender; 7] = [
        ("open session", |c| {
            c.open_session(us(10), None).unwrap();
        }),
        ("emergency stop", |c| c.emergency_stop()),
        ("device removed", |c| c.device_removed()),
        ("device not ready", |c| c.set_device_ready(false)),
        ("lease expiry", |c| {
            let _ = c.render(us(350_001));
        }),
        ("control session gone", |c| {
            c.release_control_session(SessionId::new(7).unwrap())
        }),
        ("runtime stop all", |c| Mixer::stop_all(c)),
    ];
    for (name, end) in enders {
        let mut coordinator = ready();
        coordinator
            .set_force_test(us(0), control, ForceTestDirection::Right)
            .unwrap();
        assert_eq!(coordinator.render(us(0)).active_effect_count, 1);
        let _ = events(&mut coordinator);
        end(&mut coordinator);
        assert!(!coordinator.is_force_test_active(), "{name}");
        assert!(coordinator.take_stop_all_barrier(), "{name}");
        assert_eq!(coordinator.render(us(11)).software_force, 0, "{name}");
        assert!(
            events(&mut coordinator).contains(&CoordinatorEvent::ForceTestEnded),
            "{name}"
        );
    }

    // Another control session going away does not end it.
    let mut coordinator = ready();
    coordinator
        .set_force_test(us(0), control, ForceTestDirection::Left)
        .unwrap();
    coordinator.release_control_session(SessionId::new(8).unwrap());
    assert!(coordinator.is_force_test_active());
    assert!(!coordinator.take_stop_all_barrier());
}

#[test]
fn force_test_magnitude_never_exceeds_the_constant() {
    let mut coordinator = ready();
    let control = SessionId::new(3).unwrap();
    coordinator
        .set_force_test(Micros(i64::MIN / 2), control, ForceTestDirection::Left)
        .unwrap();
    // Renewed at an absurdly later time: the legacy multiply would wrap.
    coordinator
        .set_force_test(Micros(i64::MAX / 2), control, ForceTestDirection::Left)
        .unwrap();
    let snapshot = coordinator.render(Micros(i64::MAX / 2));
    assert_eq!(snapshot.software_force, -Coordinator::FORCE_TEST_MAGNITUDE);
}

#[test]
fn close_session_resets_effects_and_requests_barrier_only_for_the_owner() {
    let mut coordinator = Coordinator::default();
    let owner = coordinator.open_session(us(0), None).unwrap();
    let other = coordinator.open_session(us(0), None).unwrap();
    let spring_handle = start_spring(&mut coordinator, owner);
    let _ = download_constant(&mut coordinator, other);
    let _ = coordinator.render(us(0));
    let _ = drain_changes(&mut coordinator);
    assert!(!coordinator.take_stop_all_barrier());

    coordinator.close_session(us(1), other).unwrap();
    assert!(!coordinator.take_stop_all_barrier());
    assert_eq!(coordinator.owner_session(), Some(owner));

    coordinator.close_session(us(1), owner).unwrap();
    assert!(coordinator.take_stop_all_barrier());
    assert_eq!(coordinator.owner_session(), None);
    let changes = drain_changes(&mut coordinator);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].change.operation(), FirmwareSlotOperation::Stop);
    assert_eq!(changes[0].handle, spring_handle);
    assert_eq!(coordinator.session_count(), 0);
    assert_eq!(
        coordinator.close_session(us(1), owner),
        Err(ResultCode::SessionLost)
    );
}

#[test]
fn closing_a_released_session_still_delivers_its_pending_condition_stops() {
    let mut coordinator = Coordinator::default();
    let session = coordinator.open_session(us(0), None).unwrap();
    let handle = start_spring(&mut coordinator, session);
    let _ = drain_changes(&mut coordinator);
    // Stop releases ownership with a Stop pending; the session closes before the
    // runtime drains it, and its slot is immediately reused.
    coordinator.stop_effect(us(1), session, handle).unwrap();
    coordinator.close_session(us(1), session).unwrap();
    let next = coordinator.open_session(us(1), None).unwrap();
    let changes = drain_changes(&mut coordinator);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].change.operation(), FirmwareSlotOperation::Stop);
    assert_eq!(changes[0].handle, handle);
    assert_eq!(coordinator.session_count(), 1);
    assert!(coordinator.heartbeat(us(2), next).is_ok());
}

#[test]
fn condition_queue_never_refuses_and_keeps_only_meaningful_changes() {
    // Legacy refused (here: threw) once 63 changes were queued. The queue now
    // coalesces per slot, so nothing is ever refused and nothing that matters
    // to the firmware is lost.
    let mut engine = EffectEngine::new();
    let mut handles = Vec::new();
    for _ in 0..3 {
        let handle = download(&mut engine, spring());
        engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();
        handles.push(handle);
    }
    for gain in (0..10_000).rev() {
        assert_eq!(engine.set_game_gain(gain), Ok(()));
        assert!(engine.pending_condition_changes() <= 6);
    }
    assert_eq!(
        engine.set_runtime_settings(RuntimeSettings::DEFAULT),
        Ok(())
    );
    assert_eq!(engine.upsert(handles[0], spring()), Ok(handles[0]));

    // Three Starts, each carrying the latest parameters (game gain 0).
    let changes: Vec<_> = std::iter::from_fn(|| engine.pop_condition_change()).collect();
    assert_eq!(changes.len(), 3);
    for (slot, change) in changes.iter().enumerate() {
        assert_eq!(change.change.operation(), FirmwareSlotOperation::Start);
        assert_eq!(usize::from(change.slot), slot);
        assert_eq!(change.change.parameters().unwrap().positive_coefficient, 0);
    }

    // Force-reducing operations: Stops are always delivered.
    engine.set_game_gain(10_000).unwrap();
    engine.stop(handles[0]).unwrap();
    engine.pause(us(0));
    engine.stop_all();
    let changes: Vec<_> = std::iter::from_fn(|| engine.pop_condition_change()).collect();
    assert_eq!(changes.len(), 3);
    assert!(
        changes
            .iter()
            .all(|c| c.change.operation() == FirmwareSlotOperation::Stop)
    );
}

#[test]
fn coordinator_settings_change_is_never_refused() {
    let mut coordinator = Coordinator::default();
    let session = coordinator.open_session(us(0), None).unwrap();
    for _ in 0..3 {
        start_spring(&mut coordinator, session);
    }
    for gain in (9_000..10_000).rev() {
        assert_eq!(coordinator.set_gain(us(0), session, gain), Ok(()));
    }
    let changed = RuntimeSettings {
        master_gain: 1_234,
        ..RuntimeSettings::DEFAULT
    };
    assert_eq!(coordinator.set_runtime_settings(changed), Ok(()));
    assert_eq!(coordinator.runtime_settings(), changed);
    let changes = drain_changes(&mut coordinator);
    assert_eq!(changes.len(), 3);
    assert!(
        changes
            .iter()
            .all(|c| c.change.operation() == FirmwareSlotOperation::Start)
    );
    // Safety paths still work and deliver a Stop for every running slot.
    coordinator.emergency_stop();
    let changes = drain_changes(&mut coordinator);
    assert_eq!(changes.len(), 3);
    assert!(
        changes
            .iter()
            .all(|c| c.change.operation() == FirmwareSlotOperation::Stop)
    );
    assert!(coordinator.take_stop_all_barrier());
}

#[test]
fn many_ownership_cycles_without_draining_never_overflow() {
    // The legacy drain queue threw after 31 releases without a pop. Now the
    // released changes coalesce per firmware slot: a Start the firmware never
    // received is superseded by the later Stop.
    let mut coordinator = Coordinator::default();
    let a = coordinator.open_session(us(0), None).unwrap();
    let b = coordinator.open_session(us(0), None).unwrap();
    let ha = coordinator
        .upsert_effect(us(0), a, 0, EffectUpdateMask::ALL, &spring())
        .unwrap();
    let hb = coordinator
        .upsert_effect(us(0), b, 0, EffectUpdateMask::ALL, &spring())
        .unwrap();
    for _ in 0..30 {
        coordinator
            .start_effect(us(0), a, ha, 1, StartFlags::RESTART)
            .unwrap();
        coordinator.stop_effect(us(0), a, ha).unwrap();
        coordinator
            .start_effect(us(0), b, hb, 1, StartFlags::RESTART)
            .unwrap();
        coordinator.stop_effect(us(0), b, hb).unwrap();
    }
    let changes = drain_changes(&mut coordinator);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].change.operation(), FirmwareSlotOperation::Stop);
    assert_eq!(changes[0].slot, 0);

    // With a final Start pending, the Stop precedes it.
    coordinator
        .start_effect(us(0), a, ha, 1, StartFlags::RESTART)
        .unwrap();
    coordinator.stop_effect(us(0), a, ha).unwrap();
    coordinator
        .start_effect(us(0), b, hb, 1, StartFlags::RESTART)
        .unwrap();
    let changes: Vec<_> = drain_changes(&mut coordinator)
        .into_iter()
        .map(|c| (c.change.operation(), c.handle))
        .collect();
    assert_eq!(
        changes,
        vec![
            (FirmwareSlotOperation::Stop, ha),
            (FirmwareSlotOperation::Start, hb)
        ]
    );
}
#[test]
fn start_time_overflow_is_an_error_not_a_panic() {
    let mut engine = EffectEngine::new();
    let mut delayed = spring();
    delayed.common.start_delay_us = 10;
    let handle = download(&mut engine, delayed);
    assert_eq!(
        engine.start(
            Micros(i64::MAX - 5),
            handle,
            1,
            StartFlags::SOLO | StartFlags::RESTART
        ),
        Err(ResultCode::InternalError)
    );
    assert_eq!(engine.state(handle), Some(EffectPlaybackState::Downloaded));
    assert_eq!(engine.pending_condition_changes(), 0);
    assert!(!engine.take_stop_all_barrier(), "solo stop did not run");
}

struct RejectingPolicy;

impl SettingsPolicy for RejectingPolicy {
    fn settings_for_owner(&mut self, _path: Option<&str>) -> Option<RuntimeSettings> {
        Some(RuntimeSettings {
            range_degrees: 200,
            ..RuntimeSettings::DEFAULT
        })
    }

    fn settings_when_unowned(&mut self) -> Option<RuntimeSettings> {
        None
    }

    fn admit(&mut self, _settings: &RuntimeSettings) -> Result<(), ResultCode> {
        Err(ResultCode::InvalidArgument)
    }
}

#[test]
fn rejected_profile_refuses_the_claim_without_changing_settings() {
    let mut coordinator = Coordinator::new(Box::new(RejectingPolicy));
    let session = coordinator.open_session(us(0), None).unwrap();
    let handle = download_constant(&mut coordinator, session);
    assert_eq!(
        coordinator.start_effect(us(0), session, handle, 1, StartFlags::RESTART),
        Err(ResultCode::InvalidArgument)
    );
    assert_eq!(coordinator.owner_session(), None);
    assert_eq!(coordinator.runtime_settings(), RuntimeSettings::DEFAULT);
    assert!(events(&mut coordinator).is_empty());
}

#[test]
fn profile_settings_and_ownership_are_reported_as_events() {
    struct Profiles;
    impl SettingsPolicy for Profiles {
        fn settings_for_owner(&mut self, path: Option<&str>) -> Option<RuntimeSettings> {
            (path == Some("C:\\a.exe")).then_some(RuntimeSettings {
                master_gain: 4_000,
                ..RuntimeSettings::DEFAULT
            })
        }
        fn settings_when_unowned(&mut self) -> Option<RuntimeSettings> {
            Some(RuntimeSettings::DEFAULT)
        }
    }

    let mut coordinator = Coordinator::new(Box::new(Profiles));
    let session = coordinator.open_session(us(0), Some("C:\\a.exe")).unwrap();
    let handle = download_constant(&mut coordinator, session);
    coordinator
        .start_effect(us(0), session, handle, 1, StartFlags::RESTART)
        .unwrap();
    assert_eq!(coordinator.render(us(0)).software_force, 400);
    coordinator.stop_effect(us(0), session, handle).unwrap();
    assert_eq!(
        events(&mut coordinator),
        vec![
            CoordinatorEvent::ProfileSettingsApplied {
                settings: RuntimeSettings {
                    master_gain: 4_000,
                    ..RuntimeSettings::DEFAULT
                }
            },
            CoordinatorEvent::OwnerChanged {
                session: Some(session),
                executable_path: Some("C:\\a.exe".to_owned())
            },
            CoordinatorEvent::ProfileSettingsApplied {
                settings: RuntimeSettings::DEFAULT
            },
            CoordinatorEvent::OwnerChanged {
                session: None,
                executable_path: None
            },
        ]
    );
}

#[test]
fn session_ids_are_never_zero_or_reused() {
    let mut coordinator = Coordinator::default();
    let mut seen = std::collections::HashSet::new();
    for _ in 0..100 {
        let id = coordinator.open_session(us(0), None).unwrap();
        assert_ne!(id.get(), 0);
        assert!(seen.insert(id));
        coordinator.close_session(us(0), id).unwrap();
    }
    for _ in 0..Coordinator::MAXIMUM_SESSIONS {
        coordinator.open_session(us(0), None).unwrap();
    }
    assert_eq!(
        coordinator.open_session(us(0), None),
        Err(ResultCode::DeviceFull)
    );
}

#[test]
fn iterations_zero_is_invalid_through_the_coordinator() {
    let mut coordinator = Coordinator::default();
    let session = coordinator.open_session(us(0), None).unwrap();
    let handle = download_constant(&mut coordinator, session);
    assert_eq!(
        coordinator.start_effect(us(0), session, handle, 0, StartFlags::RESTART),
        Err(ResultCode::InvalidArgument)
    );
    assert_eq!(coordinator.owner_session(), None);
}

#[test]
fn condition_preparation_uses_the_class_gain_for_each_kind() {
    let settings = RuntimeSettings {
        spring_gain: 8_000,
        damper_gain: 6_000,
        friction_gain: 4_000,
        ..RuntimeSettings::DEFAULT
    };
    for (kind, class_gain) in [
        (ConditionKind::Spring, 8_000),
        (ConditionKind::Damper, 6_000),
        (ConditionKind::Inertia, 6_000),
        (ConditionKind::Friction, 4_000),
    ] {
        let mut engine = EffectEngine::new();
        engine.set_runtime_settings(settings).unwrap();
        let effect_common = EffectCommon {
            direction: -5_000,
            ..common(INFINITE)
        };
        let handle = download(&mut engine, condition(effect_common, kind, 10_000, -10_000));
        engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();
        let parameters = engine
            .pop_condition_change()
            .unwrap()
            .change
            .parameters()
            .unwrap();
        assert_eq!(parameters.kind, kind);
        // The direction scales by its magnitude only: the coefficients keep
        // their own signs (the first implementation flipped them here).
        assert_eq!(parameters.positive_coefficient, 5_000);
        assert_eq!(parameters.negative_coefficient, -5_000);
        assert_eq!(parameters.positive_saturation, 5_000 * class_gain / 10_000);
    }
}

#[test]
fn periodic_gain_applies_to_periodic_and_custom_only() {
    let settings = RuntimeSettings {
        periodic_gain: 5_000,
        ..RuntimeSettings::DEFAULT
    };
    let cases = [
        (constant(common(INFINITE), 8_000), 8_000),
        (ramp(common(INFINITE), 8_000, 0), 8_000),
        (
            periodic(common(INFINITE), Waveform::Square, 8_000, 0, 0, 1_000),
            4_000,
        ),
        (custom(common(INFINITE), &[8_000]), 4_000),
    ];
    for (definition, expected) in cases {
        let mut engine = EffectEngine::new();
        engine.set_runtime_settings(settings).unwrap();
        let handle = download(&mut engine, definition);
        engine.start(us(0), handle, 1, StartFlags::RESTART).unwrap();
        assert_eq!(engine.render(us(0)).software_force, expected);
    }
}
