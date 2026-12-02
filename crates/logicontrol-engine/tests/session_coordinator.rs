// SPDX-License-Identifier: GPL-3.0-or-later

//! Port of `tests/LogiControl.Broker.Tests/BrokerSessionCoordinatorTests.cs` (12 facts).
//!
//! v2 differences: `InputLost` is `SessionLost`; refusals while Emergency Stop is
//! latched are `EmergencyStopLatched` (legacy `DeviceNotReady`); a force test
//! refused because a provider session is open is `Conflict` (legacy
//! `OtherApplicationHasPriority`); the force test needs a ready device, so the
//! tests mark it ready; Emergency Stop is a control-role call.

mod common;

use common::*;
use logicontrol_common::SessionId;
use logicontrol_engine::{Coordinator, Mixer};
use logicontrol_protocol::FirmwareSlotOperation;
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::{
    EffectCommon, EffectParameters, EffectUpdateMask, ForceTestDirection, ProviderDeviceCommand,
    RuntimeSettings,
};

fn ready() -> Coordinator {
    let mut coordinator = Coordinator::default();
    coordinator.set_device_ready(us(0), true);
    coordinator
}

fn kinds(coordinator: &mut Coordinator) -> Vec<FirmwareSlotOperation> {
    drain_changes(coordinator)
        .into_iter()
        .map(|change| change.change.operation())
        .collect()
}

#[test]
fn first_starting_session_owns_wheel_until_it_becomes_idle() {
    let mut coordinator = Coordinator::default();
    let first = coordinator.open_session(us(0), None).unwrap();
    let second = coordinator.open_session(us(0), None).unwrap();
    let first_handle = download_constant(&mut coordinator, first);
    let second_handle = download_constant(&mut coordinator, second);

    assert_eq!(
        coordinator.start_effect(us(0), first, first_handle, 1, false, true),
        Ok(())
    );
    assert_eq!(coordinator.owner_session(), Some(first));
    assert_eq!(
        coordinator.start_effect(us(0), second, second_handle, 1, false, true),
        Err(ResultCode::OtherApplicationHasPriority)
    );

    assert_eq!(coordinator.stop_effect(us(0), first, first_handle), Ok(()));
    assert_eq!(coordinator.owner_session(), None);
    assert_eq!(
        coordinator.start_effect(us(0), second, second_handle, 1, false, true),
        Ok(())
    );
    assert_eq!(coordinator.owner_session(), Some(second));
}

#[test]
fn delayed_effect_claims_and_retains_ownership() {
    let mut coordinator = Coordinator::default();
    let first = coordinator.open_session(us(0), None).unwrap();
    let second = coordinator.open_session(us(0), None).unwrap();
    let delayed = constant(
        EffectCommon {
            start_delay_us: 200_000,
            ..common(10_000)
        },
        1_000,
    );
    let handle = coordinator
        .upsert_effect(us(0), first, 0, EffectUpdateMask::ALL, &delayed, false)
        .unwrap();
    let second_handle = download_constant(&mut coordinator, second);

    assert_eq!(
        coordinator.start_effect(us(0), first, handle, 1, false, true),
        Ok(())
    );
    assert!(coordinator.has_active_effects());
    assert_eq!(
        coordinator.start_effect(us(0), second, second_handle, 1, false, true),
        Err(ResultCode::OtherApplicationHasPriority)
    );
}

#[test]
fn owner_lease_expiry_stops_force_destroys_state_and_releases_slots() {
    let mut coordinator = Coordinator::default();
    let session = coordinator.open_session(us(0), None).unwrap();
    let handle = coordinator
        .upsert_effect(us(0), session, 0, EffectUpdateMask::ALL, &spring(), false)
        .unwrap();
    coordinator
        .start_effect(us(0), session, handle, 1, false, true)
        .unwrap();
    assert_eq!(coordinator.owner_session(), Some(session));

    let snapshot = coordinator.render(us(Coordinator::OWNER_LEASE.as_micros() + 1));
    assert_eq!(snapshot.software_force, 0);
    assert_eq!(coordinator.owner_session(), None);
    // The Start was never drained, so only the Stop remains (the condition
    // queue coalesces per slot; legacy delivered Start then Stop).
    assert_eq!(kinds(&mut coordinator), vec![FirmwareSlotOperation::Stop]);
    assert_eq!(
        coordinator.effect_status(session, handle),
        Err(ResultCode::SessionLost)
    );
}

#[test]
fn heartbeat_extends_owner_lease() {
    let mut coordinator = Coordinator::default();
    let session = coordinator.open_session(us(0), None).unwrap();
    let handle = download_constant(&mut coordinator, session);
    coordinator
        .start_effect(us(0), session, handle, 1, false, true)
        .unwrap();

    assert_eq!(coordinator.heartbeat(us(100_000), session), Ok(()));
    coordinator.render(us(449_999));
    assert_eq!(coordinator.owner_session(), Some(session));
    coordinator.render(us(450_001));
    assert_eq!(coordinator.owner_session(), None);
}

#[test]
fn partial_update_is_merged_by_broker_and_validate_only_does_not_allocate() {
    let mut coordinator = Coordinator::default();
    let session = coordinator.open_session(us(0), None).unwrap();
    let initial = constant(
        EffectCommon {
            gain: 5_000,
            ..common(100_000)
        },
        1_000,
    );
    let handle = coordinator
        .upsert_effect(us(0), session, 0, EffectUpdateMask::ALL, &initial, false)
        .unwrap();
    let update = constant(
        EffectCommon {
            gain: 7_000,
            ..common(1)
        },
        9_000,
    );
    assert_eq!(
        coordinator.upsert_effect(
            us(0),
            session,
            handle,
            EffectUpdateMask::GAIN,
            &update,
            false
        ),
        Ok(handle)
    );
    let queried = coordinator.effect_definition(session, handle).unwrap();
    assert_eq!(
        queried.parameters,
        EffectParameters::Constant { magnitude: 1_000 }
    );
    assert_eq!(queried.common.duration_us, 100_000);
    assert_eq!(queried.common.gain, 7_000);

    assert_eq!(
        coordinator.upsert_effect(us(0), session, 0, EffectUpdateMask::ALL, &update, true),
        Ok(0)
    );
    assert_eq!(
        coordinator.effect_status(session, 0),
        Err(ResultCode::NotFound)
    );
}

#[test]
fn changing_bound_axis_is_rejected_but_omitting_axis_preserves_it() {
    let mut coordinator = Coordinator::default();
    let session = coordinator.open_session(us(0), None).unwrap();
    let initial = constant(
        EffectCommon {
            axis: 17,
            ..common(100_000)
        },
        1_000,
    );
    let handle = coordinator
        .upsert_effect(us(0), session, 0, EffectUpdateMask::ALL, &initial, false)
        .unwrap();
    let mut different_axis = initial.clone();
    different_axis.common.axis = 18;
    different_axis.common.gain = 5_000;

    assert_eq!(
        coordinator.upsert_effect(
            us(0),
            session,
            handle,
            EffectUpdateMask::AXIS,
            &different_axis,
            false
        ),
        Err(ResultCode::InvalidArgument)
    );
    assert_eq!(
        coordinator.upsert_effect(
            us(0),
            session,
            handle,
            EffectUpdateMask::GAIN,
            &different_axis,
            false
        ),
        Ok(handle)
    );
    let queried = coordinator.effect_definition(session, handle).unwrap();
    assert_eq!(queried.common.axis, 17);
    assert_eq!(queried.common.gain, 5_000);
}

#[test]
fn device_removal_invalidates_all_handles_and_releases_ownership_and_condition_slots() {
    let mut coordinator = Coordinator::default();
    let owner = coordinator.open_session(us(0), None).unwrap();
    let observer = coordinator.open_session(us(0), None).unwrap();
    let condition_handle = coordinator
        .upsert_effect(us(0), owner, 0, EffectUpdateMask::ALL, &spring(), false)
        .unwrap();
    let observer_handle = download_constant(&mut coordinator, observer);
    assert_eq!(
        coordinator.start_effect(us(0), owner, condition_handle, 1, false, true),
        Ok(())
    );

    coordinator.device_removed(us(0));

    assert_eq!(coordinator.owner_session(), None);
    assert!(!coordinator.has_active_effects());
    assert_eq!(
        coordinator.effect_status(owner, condition_handle),
        Err(ResultCode::NotFound)
    );
    assert_eq!(
        coordinator.effect_status(observer, observer_handle),
        Err(ResultCode::NotFound)
    );
    // The Start was never drained, so only the Stop remains (the condition
    // queue coalesces per slot; legacy delivered Start then Stop).
    assert_eq!(kinds(&mut coordinator), vec![FirmwareSlotOperation::Stop]);
}

#[test]
fn runtime_settings_apply_to_active_inactive_and_new_sessions() {
    let mut coordinator = Coordinator::default();
    let first = coordinator.open_session(us(0), None).unwrap();
    let second = coordinator.open_session(us(0), None).unwrap();
    let first_handle = download_constant(&mut coordinator, first);
    let second_handle = download_constant(&mut coordinator, second);
    coordinator
        .start_effect(us(0), first, first_handle, 1, false, true)
        .unwrap();
    assert_eq!(coordinator.render(us(0)).software_force, 1_000);

    let settings = RuntimeSettings {
        master_gain: 5_000,
        ..RuntimeSettings::DEFAULT
    };
    assert_eq!(coordinator.set_runtime_settings(us(0), settings), Ok(()));
    assert_eq!(coordinator.runtime_settings(), settings);
    assert_eq!(coordinator.render(us(0)).software_force, 500);

    assert_eq!(
        coordinator.set_runtime_settings(
            us(0),
            RuntimeSettings {
                master_gain: -1,
                ..settings
            }
        ),
        Err(ResultCode::InvalidArgument)
    );
    assert_eq!(coordinator.runtime_settings(), settings);
    assert_eq!(coordinator.render(us(0)).software_force, 500);

    coordinator.stop_effect(us(0), first, first_handle).unwrap();
    coordinator
        .start_effect(us(0), second, second_handle, 1, false, true)
        .unwrap();
    assert_eq!(coordinator.render(us(0)).software_force, 500);
    coordinator
        .stop_effect(us(0), second, second_handle)
        .unwrap();

    let third = coordinator.open_session(us(0), None).unwrap();
    let third_handle = download_constant(&mut coordinator, third);
    coordinator
        .start_effect(us(0), third, third_handle, 1, false, true)
        .unwrap();
    assert_eq!(coordinator.render(us(0)).software_force, 500);
}

#[test]
fn force_test_ramps_renews_expires_and_stops_through_the_runtime_mixer() {
    let mut coordinator = ready();
    let control = SessionId::new(41).unwrap();
    assert_eq!(
        coordinator.set_force_test(us(0), control, ForceTestDirection::Right),
        Ok(())
    );
    assert!(coordinator.has_active_effects());
    assert_eq!(coordinator.render(us(0)).software_force, 0);
    let ramp = Coordinator::FORCE_TEST_RAMP.as_micros();
    assert_eq!(coordinator.render(us(ramp / 2)).software_force, 1_500);
    assert_eq!(
        coordinator.render(us(ramp)).software_force,
        Coordinator::FORCE_TEST_MAGNITUDE
    );

    assert_eq!(
        coordinator.set_force_test(us(300_000), control, ForceTestDirection::Right),
        Ok(())
    );
    assert_eq!(
        coordinator.render(us(600_000)).software_force,
        Coordinator::FORCE_TEST_MAGNITUDE
    );
    assert_eq!(coordinator.render(us(650_001)).software_force, 0);
    assert!(!coordinator.has_active_effects());
    assert!(coordinator.take_stop_all_barrier());
}

#[test]
fn provider_arrival_preempts_force_test_and_different_control_cannot_take_it_over() {
    let mut coordinator = ready();
    assert_eq!(
        coordinator.set_force_test(us(0), SessionId::new(41).unwrap(), ForceTestDirection::Left),
        Ok(())
    );
    assert_eq!(
        coordinator.set_force_test(
            us(0),
            SessionId::new(42).unwrap(),
            ForceTestDirection::Right
        ),
        Err(ResultCode::OtherApplicationHasPriority)
    );

    assert!(coordinator.open_session(us(0), None).is_ok());

    assert!(!coordinator.has_active_effects());
    assert!(coordinator.take_stop_all_barrier());
    assert_eq!(
        coordinator.set_force_test(us(0), SessionId::new(41).unwrap(), ForceTestDirection::Left),
        Err(ResultCode::Conflict)
    );
}

#[test]
fn force_test_stops_for_all_broker_safety_transitions_and_direction_changes() {
    let stops: [fn(&mut Coordinator); 3] = [
        |coordinator| Mixer::stop_all(coordinator, us(0)),
        |coordinator| coordinator.device_removed(us(0)),
        |coordinator| coordinator.emergency_stop(us(0)),
    ];
    for stop in stops {
        let mut coordinator = ready();
        assert_eq!(
            coordinator.set_force_test(us(0), SessionId::new(9).unwrap(), ForceTestDirection::Left),
            Ok(())
        );
        stop(&mut coordinator);
        assert!(!coordinator.has_active_effects());
        assert!(coordinator.take_stop_all_barrier());
    }

    let mut changed = ready();
    assert_eq!(
        changed.set_force_test(us(0), SessionId::new(9).unwrap(), ForceTestDirection::Left),
        Ok(())
    );
    assert_eq!(
        changed.set_force_test(us(0), SessionId::new(9).unwrap(), ForceTestDirection::Right),
        Ok(())
    );
    assert!(changed.has_active_effects());
    assert!(changed.take_stop_all_barrier());
    assert_eq!(changed.render(us(0)).software_force, 0);
}

#[test]
fn emergency_stop_latches_until_explicit_reset_and_rejects_force_producers() {
    let mut coordinator = ready();
    let session = coordinator.open_session(us(0), None).unwrap();
    let handle = download_constant(&mut coordinator, session);

    coordinator.emergency_stop(us(0));

    assert!(coordinator.is_emergency_stop_latched());
    assert!(coordinator.is_output_inhibited());
    assert_eq!(
        coordinator.start_effect(us(0), session, handle, 1, false, true),
        Err(ResultCode::EmergencyStopLatched)
    );
    assert_eq!(
        coordinator.set_force_test(us(0), SessionId::new(9).unwrap(), ForceTestDirection::Left),
        Err(ResultCode::EmergencyStopLatched)
    );
    assert_eq!(
        coordinator.open_session(us(0), None),
        Err(ResultCode::EmergencyStopLatched)
    );
    assert_eq!(
        coordinator.device_command(us(0), session, ProviderDeviceCommand::ActuatorsOn),
        Err(ResultCode::EmergencyStopLatched)
    );

    coordinator.reset_emergency_stop(us(0));
    assert!(!coordinator.is_emergency_stop_latched());
    assert_eq!(
        coordinator.start_effect(us(0), session, handle, 1, false, true),
        Ok(())
    );
}
