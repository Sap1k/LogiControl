// SPDX-License-Identifier: GPL-3.0-or-later

//! Settings changes (no reports from the device layer; game profiles never
//! remembered for the wheel) and removal of a saved wheel right after it left.

mod common;

use common::*;
use logicontrol_common::{DeviceId, Micros, NullDiagnostics};
use logicontrol_devices::{
    DeviceAction, DeviceEvent, DeviceMachine, OpId, ReplyId, ReplyOutcome, SettingsOrigin,
};
use logicontrol_hid::testing::{FakeEnumerator, devices};
use logicontrol_protocol::{RuntimeSettings, WheelModel};
use std::sync::Arc;

const NOW: Micros = Micros(1_000);

fn range(degrees: i32) -> RuntimeSettings {
    RuntimeSettings {
        range_degrees: degrees,
        ..RuntimeSettings::DEFAULT
    }
}

fn op_of(actions: &[DeviceAction]) -> OpId {
    actions
        .iter()
        .find_map(DeviceAction::operation)
        .expect("an operation")
}

#[test]
fn a_settings_change_sends_no_report_from_the_device_layer() {
    let native = devices::native(WheelModel::G27, "w");
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![native.clone()]));
    let mut driver = fixture.inline();
    driver.scan_once();
    let before = fixture.factory.log().len();
    driver.clear_actions();

    assert_eq!(driver.set_settings(range(540)), Ok(()));
    assert_eq!(driver.apply_profile_settings(range(360)), Ok(()));

    assert_eq!(
        fixture.factory.log().len(),
        before,
        "the runtime owns range reports"
    );
    assert!(driver.actions().iter().all(|a| a.operation().is_none()));
    let applied: Vec<RuntimeSettings> = driver
        .actions()
        .iter()
        .filter_map(|a| match a {
            DeviceAction::ApplySettings { settings, .. } => Some(*settings),
            _ => None,
        })
        .collect();
    assert_eq!(applied, vec![range(540), range(360)]);
    assert_eq!(fixture.link.settings(), range(360));
}

#[test]
fn a_game_profile_never_becomes_the_wheels_remembered_settings() {
    let native = devices::native(WheelModel::DrivingForceGT, "w");
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![native.clone()]));
    let mut driver = fixture.inline();
    driver.scan_once();
    assert_eq!(driver.set_settings(range(540)), Ok(()));

    // A game claims the wheel and the service applies its profile.
    fixture.link.set_game_owner(true);
    assert_eq!(driver.apply_profile_settings(range(180)), Ok(()));
    assert_eq!(fixture.link.settings(), range(180));

    // Unplug and re-plug: the wheel comes back with its own 540, not 180.
    fixture.enumerator.set_devices(vec![]);
    driver.scan_once();
    fixture.enumerator.set_devices(vec![native.clone()]);
    driver.scan_once();
    let writes = fixture.writes(&native.path);
    let second_init = &writes[writes.len() - 5..];
    assert_eq!(second_init[2], vec![0, 0xF8, 0x81, 0x1C, 0x02, 0, 0, 0]);
    assert_eq!(fixture.link.settings(), range(540));
}

#[test]
fn profile_settings_are_not_remembered_by_the_machine() {
    // Machine level, with a link that reports nothing on detach: only the
    // wheel's own settings can be applied at the next attach.
    let mut m = DeviceMachine::new(
        test_options(),
        Arc::new(FakeResolver::default()),
        Arc::new(NullDiagnostics),
    );
    let native = devices::native(WheelModel::G25, "w");
    let attach = |m: &mut DeviceMachine| -> RuntimeSettings {
        let actions = m.handle(NOW, DeviceEvent::ScanNow);
        let actions = m.handle(
            NOW,
            DeviceEvent::Scanned {
                op: op_of(&actions),
                result: Ok(vec![native.clone()]),
            },
        );
        let (op, settings) = actions
            .iter()
            .find_map(|a| match a {
                DeviceAction::OpenAndInitialize { op, settings, .. } => Some((*op, *settings)),
                _ => None,
            })
            .expect("attach");
        m.handle(NOW, DeviceEvent::AttachDone { op, result: Ok(()) });
        settings
    };
    assert_eq!(attach(&mut m), RuntimeSettings::DEFAULT);
    let set = |m: &mut DeviceMachine, settings, origin, reply| {
        m.handle(
            NOW,
            DeviceEvent::SetSettings {
                settings,
                origin,
                reply: ReplyId(reply),
            },
        )
    };
    set(&mut m, range(720), SettingsOrigin::Wheel, 1);
    set(&mut m, range(270), SettingsOrigin::Profile, 2);

    let actions = m.handle(NOW, DeviceEvent::ScanNow);
    let actions = m.handle(
        NOW,
        DeviceEvent::Scanned {
            op: op_of(&actions),
            result: Ok(vec![]),
        },
    );
    m.handle(
        NOW,
        DeviceEvent::DetachDone {
            op: op_of(&actions),
            settings: None,
        },
    );
    assert_eq!(attach(&mut m), range(720));
}

#[test]
fn removal_requested_while_the_wheel_is_being_detached_is_answered_when_it_ends() {
    let mut m = DeviceMachine::new(
        test_options(),
        Arc::new(FakeResolver::default()),
        Arc::new(NullDiagnostics),
    );
    let native = devices::native(WheelModel::DrivingForcePro, "w");
    let actions = m.handle(NOW, DeviceEvent::ScanNow);
    let actions = m.handle(
        NOW,
        DeviceEvent::Scanned {
            op: op_of(&actions),
            result: Ok(vec![native]),
        },
    );
    m.handle(
        NOW,
        DeviceEvent::AttachDone {
            op: op_of(&actions),
            result: Ok(()),
        },
    );
    let configuration = m.snapshot().candidates[0].configuration_id;

    // The wheel leaves: the snapshot already lists no candidate while the
    // detach is still running.
    let actions = m.handle(NOW, DeviceEvent::ScanNow);
    let actions = m.handle(
        NOW,
        DeviceEvent::Scanned {
            op: op_of(&actions),
            result: Ok(vec![]),
        },
    );
    let detach = op_of(&actions);
    assert!(m.snapshot().candidates.is_empty());

    let reply = ReplyId(7);
    let actions = m.handle(
        NOW,
        DeviceEvent::RemoveConfiguration {
            configuration,
            reply,
        },
    );
    assert!(
        actions
            .iter()
            .all(|a| !matches!(a, DeviceAction::Reply { .. })),
        "not decided while the detach runs: {actions:?}"
    );

    let actions = m.handle(
        NOW,
        DeviceEvent::DetachDone {
            op: detach,
            settings: Some(RuntimeSettings::DEFAULT),
        },
    );
    assert!(actions.iter().any(|a| matches!(
        a,
        DeviceAction::Reply { reply: r, outcome: ReplyOutcome::Removal(Ok(())) } if *r == reply
    )));
    assert!(m.is_idle());
    assert_eq!(m.snapshot().selected_device, DeviceId::AUTOMATIC);
}

#[test]
fn removal_queued_behind_a_scan_that_finds_the_wheel_again_is_refused() {
    let native = devices::native(WheelModel::G27, "w");
    let fixture = Fixture::new(FakeEnumerator::with_devices(vec![native.clone()]));
    let mut driver = fixture.inline();
    driver.scan_once();
    let configuration = driver.snapshot().candidates[0].configuration_id;
    driver.set_hold(true);
    driver.send(DeviceEvent::ScanNow);
    let reply = ReplyId(99);
    driver.send(DeviceEvent::RemoveConfiguration {
        configuration,
        reply,
    });
    assert!(driver.take_reply(reply).is_none(), "queued behind the scan");
    driver.set_hold(false);
    driver.settle();
    assert_eq!(
        driver.take_reply(reply),
        Some(ReplyOutcome::Removal(Err(
            logicontrol_protocol::ipc::ResultCode::InvalidArgument
        )))
    );
    assert!(fixture.resolver.removed().is_empty());
}
