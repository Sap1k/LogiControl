// SPDX-License-Identifier: GPL-3.0-or-later

//! Completions delivered after a supersession (or twice, or for an unknown
//! operation) never act on their result. The only thing a superseded
//! operation's end does is free the single HID worker, so the queued
//! transition starts (its first action is always `Enumerate` or `Detach`).
//! Driven on `DeviceMachine` directly.

use crate::common::FakeResolver;
use logicontrol_common::{DeviceId, Micros, NullDiagnostics};
use logicontrol_devices::{
    DeviceAction, DeviceEvent, DeviceMachine, OpId, OperationError, ReplyId, TimerId,
};
use logicontrol_hid::HidDeviceInfo;
use logicontrol_hid::testing::{DEFAULT_OBSERVATION, devices};
use logicontrol_protocol::{DeviceLifecycleState, WheelModel};
use std::sync::Arc;

const NOW: Micros = Micros(1_000);

fn machine() -> DeviceMachine {
    DeviceMachine::new(
        crate::common::test_options(),
        Arc::new(FakeResolver::default()),
        Arc::new(NullDiagnostics),
    )
}

fn op_of(actions: &[DeviceAction]) -> OpId {
    actions
        .iter()
        .find_map(DeviceAction::operation)
        .expect("an operation")
}

fn wheels() -> (HidDeviceInfo, HidDeviceInfo, HidDeviceInfo) {
    let compat = devices::compatibility(WheelModel::DrivingForceGT, "a");
    let native = devices::native(WheelModel::DrivingForceGT, "a");
    let mut g27 = devices::native(WheelModel::G27, "b");
    g27.location_paths = vec!["OTHER".into()];
    (compat, native, g27)
}

/// Scans `devices` and returns the machine with two candidates listed.
fn scanned(devices: Vec<HidDeviceInfo>) -> DeviceMachine {
    let mut m = machine();
    let actions = m.handle(NOW, DeviceEvent::ScanNow);
    let op = op_of(&actions);
    m.handle(
        NOW,
        DeviceEvent::Scanned {
            op,
            result: Ok(devices),
        },
    );
    m
}

fn ids(m: &DeviceMachine) -> (DeviceId, DeviceId) {
    let snap = m.snapshot();
    let dfgt = crate::common::id_of(snap, WheelModel::DrivingForceGT);
    let g27 = crate::common::id_of(snap, WheelModel::G27);
    (dfgt, g27)
}

fn only_new_transition(actions: &[DeviceAction]) {
    for action in actions {
        assert!(
            matches!(
                action,
                DeviceAction::Enumerate { .. }
                    | DeviceAction::Detach { .. }
                    | DeviceAction::Publish
                    | DeviceAction::Reply { .. }
            ),
            "unexpected action after a superseded completion: {action:?}"
        );
    }
}

/// Selects the DFGT (in compatibility mode) and stops at the given step.
fn select_dfgt_until_calibrating() -> (DeviceMachine, OpId, DeviceId, HidDeviceInfo) {
    let (compat, _, g27) = wheels();
    let mut m = scanned(vec![compat.clone(), g27.clone()]);
    let (dfgt, g27_id) = ids(&m);
    let actions = m.handle(
        NOW,
        DeviceEvent::Select {
            device: Some(dfgt),
            reply: ReplyId(1),
        },
    );
    let scan = op_of(&actions);
    let actions = m.handle(
        NOW,
        DeviceEvent::Scanned {
            op: scan,
            result: Ok(vec![compat.clone(), g27]),
        },
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, DeviceAction::Calibrate { .. }))
    );
    (m, op_of(&actions), g27_id, compat)
}

#[test]
fn superseded_calibration_success_never_switches() {
    let (mut m, calibrate, g27, _) = select_dfgt_until_calibrating();
    let actions = m.handle(
        NOW,
        DeviceEvent::Select {
            device: Some(g27),
            reply: ReplyId(2),
        },
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, DeviceAction::CancelOperation { op } if *op == calibrate))
    );
    assert!(
        actions.iter().all(|a| a.operation().is_none()),
        "worker busy"
    );

    let actions = m.handle(
        NOW,
        DeviceEvent::CalibrationDone {
            op: calibrate,
            result: Ok(DEFAULT_OBSERVATION),
        },
    );
    only_new_transition(&actions);
    assert_ne!(
        m.snapshot().lifecycle_state,
        DeviceLifecycleState::Switching
    );

    // A duplicate delivery does nothing at all.
    let again = m.handle(
        NOW,
        DeviceEvent::CalibrationDone {
            op: calibrate,
            result: Ok(DEFAULT_OBSERVATION),
        },
    );
    assert!(again.is_empty(), "{again:?}");
}

#[test]
fn superseded_mode_switch_completion_never_awaits_native_mode() {
    let (mut m, calibrate, g27, _) = select_dfgt_until_calibrating();
    let actions = m.handle(
        NOW,
        DeviceEvent::CalibrationDone {
            op: calibrate,
            result: Ok(DEFAULT_OBSERVATION),
        },
    );
    let switch = op_of(&actions);
    m.handle(
        NOW,
        DeviceEvent::Select {
            device: Some(g27),
            reply: ReplyId(2),
        },
    );
    let actions = m.handle(
        NOW,
        DeviceEvent::ModeSwitchDone {
            op: switch,
            result: Ok(()),
        },
    );
    only_new_transition(&actions);
    assert!(
        actions
            .iter()
            .all(|a| !matches!(a, DeviceAction::Schedule { .. }))
    );
    assert_ne!(
        m.snapshot().lifecycle_state,
        DeviceLifecycleState::AwaitingNativeMode
    );
}

#[test]
fn superseded_scan_result_is_not_evaluated() {
    let (compat, _, g27) = wheels();
    let mut m = scanned(vec![compat.clone(), g27.clone()]);
    let (dfgt, g27_id) = ids(&m);
    let actions = m.handle(
        NOW,
        DeviceEvent::Select {
            device: Some(dfgt),
            reply: ReplyId(1),
        },
    );
    let scan = op_of(&actions);
    m.handle(
        NOW,
        DeviceEvent::Select {
            device: Some(g27_id),
            reply: ReplyId(2),
        },
    );
    let before = m.snapshot().candidates.clone();
    let actions = m.handle(
        NOW,
        DeviceEvent::Scanned {
            op: scan,
            result: Ok(vec![]),
        },
    );
    only_new_transition(&actions);
    assert_eq!(m.snapshot().candidates, before, "stale result ignored");
}

#[test]
fn superseded_attach_failure_does_not_fault() {
    let (_, native, g27) = wheels();
    let mut m = scanned(vec![native.clone(), g27.clone()]);
    let (dfgt, g27_id) = ids(&m);
    let actions = m.handle(
        NOW,
        DeviceEvent::Select {
            device: Some(dfgt),
            reply: ReplyId(1),
        },
    );
    let scan = op_of(&actions);
    let actions = m.handle(
        NOW,
        DeviceEvent::Scanned {
            op: scan,
            result: Ok(vec![native, g27]),
        },
    );
    let attach = op_of(&actions);
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, DeviceAction::OpenAndInitialize { .. }))
    );
    m.handle(
        NOW,
        DeviceEvent::Select {
            device: Some(g27_id),
            reply: ReplyId(2),
        },
    );
    let actions = m.handle(
        NOW,
        DeviceEvent::AttachDone {
            op: attach,
            result: Err(OperationError::Cancelled),
        },
    );
    only_new_transition(&actions);
    assert_ne!(m.snapshot().lifecycle_state, DeviceLifecycleState::Faulted);
}

#[test]
fn superseded_attach_success_is_detached_before_anything_else() {
    let (_, native, g27) = wheels();
    let mut m = scanned(vec![native.clone(), g27.clone()]);
    let (dfgt, g27_id) = ids(&m);
    let actions = m.handle(
        NOW,
        DeviceEvent::Select {
            device: Some(dfgt),
            reply: ReplyId(1),
        },
    );
    let actions = m.handle(
        NOW,
        DeviceEvent::Scanned {
            op: op_of(&actions),
            result: Ok(vec![native, g27]),
        },
    );
    let attach = op_of(&actions);
    m.handle(
        NOW,
        DeviceEvent::Select {
            device: Some(g27_id),
            reply: ReplyId(2),
        },
    );
    // The cancellation arrived too late: the link took the transport.
    let actions = m.handle(
        NOW,
        DeviceEvent::AttachDone {
            op: attach,
            result: Ok(()),
        },
    );
    assert!(matches!(
        actions.iter().find(|a| a.operation().is_some()),
        Some(DeviceAction::Detach { .. })
    ));
    assert!(!m.snapshot().ready);
}

#[test]
fn unknown_operation_and_timer_ids_are_ignored() {
    let (compat, _, g27) = wheels();
    let mut m = scanned(vec![compat, g27]);
    let before = m.snapshot().clone();
    for event in [
        DeviceEvent::Scanned {
            op: OpId(999),
            result: Ok(vec![]),
        },
        DeviceEvent::CalibrationDone {
            op: OpId(999),
            result: Ok(DEFAULT_OBSERVATION),
        },
        DeviceEvent::ModeSwitchDone {
            op: OpId(999),
            result: Ok(()),
        },
        DeviceEvent::AttachDone {
            op: OpId(999),
            result: Ok(()),
        },
        DeviceEvent::DetachDone {
            op: OpId(999),
            settings: None,
        },
        DeviceEvent::Timer(TimerId(999)),
    ] {
        let actions = m.handle(NOW, event);
        assert!(actions.is_empty(), "{actions:?}");
    }
    assert_eq!(m.snapshot(), &before);
}

#[test]
fn late_poll_timer_after_supersession_is_ignored() {
    let (mut m, calibrate, g27, _) = select_dfgt_until_calibrating();
    let actions = m.handle(
        NOW,
        DeviceEvent::CalibrationDone {
            op: calibrate,
            result: Ok(DEFAULT_OBSERVATION),
        },
    );
    let switch = op_of(&actions);
    let actions = m.handle(
        NOW,
        DeviceEvent::ModeSwitchDone {
            op: switch,
            result: Ok(()),
        },
    );
    let timer = actions
        .iter()
        .find_map(|a| match a {
            DeviceAction::Schedule { timer, .. } => Some(*timer),
            _ => None,
        })
        .expect("poll timer");
    let actions = m.handle(
        NOW,
        DeviceEvent::Select {
            device: Some(g27),
            reply: ReplyId(2),
        },
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, DeviceAction::CancelTimer { timer: t } if *t == timer))
    );
    // Nothing was outstanding, so the new scan started immediately.
    let scan = op_of(&actions);
    let late = m.handle(NOW, DeviceEvent::Timer(timer));
    assert!(late.is_empty(), "{late:?}");
    assert_eq!(m.outstanding_operation(), Some(scan));
}
