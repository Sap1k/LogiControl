// SPDX-License-Identifier: GPL-3.0-or-later

//! Ordering guarantees between replies, snapshots and superseded operations,
//! checked deterministically on the machine.
//!
//! - A reply is never emitted before the snapshot it implies is published
//!   (a caller woken by `select` reads the snapshot next).
//! - A selection that supersedes an operation is answered only after that
//!   operation reported its end (its transport is closed by then) and after
//!   the new wheel's own transition finished.

use crate::common::FakeResolver;
use logicontrol_common::{Micros, NullDiagnostics};
use logicontrol_devices::{
    DeviceAction, DeviceEvent, DeviceMachine, OpId, OperationError, ReplyId, ReplyOutcome,
    SelectResult,
};
use logicontrol_hid::HidDeviceInfo;
use logicontrol_hid::testing::devices;
use logicontrol_protocol::WheelModel;
use std::sync::Arc;

const NOW: Micros = Micros(5_000);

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

fn reply_index(actions: &[DeviceAction], reply: ReplyId) -> Option<usize> {
    actions
        .iter()
        .position(|a| matches!(a, DeviceAction::Reply { reply: r, .. } if *r == reply))
}

fn wheels() -> Vec<HidDeviceInfo> {
    let dfgt = devices::native(WheelModel::DrivingForceGT, "a");
    let mut g27 = devices::native(WheelModel::G27, "b");
    g27.location_paths = vec!["OTHER".into()];
    vec![dfgt, g27]
}

fn scanned(m: &mut DeviceMachine) {
    let actions = m.handle(NOW, DeviceEvent::ScanNow);
    m.handle(
        NOW,
        DeviceEvent::Scanned {
            op: op_of(&actions),
            result: Ok(wheels()),
        },
    );
}

#[test]
fn the_snapshot_is_published_before_the_selection_is_answered() {
    let mut m = machine();
    scanned(&mut m);
    let dfgt = crate::common::id_of(m.snapshot(), WheelModel::DrivingForceGT);
    let reply = ReplyId(1);
    let actions = m.handle(
        NOW,
        DeviceEvent::Select {
            device: Some(dfgt),
            reply,
        },
    );
    let actions = m.handle(
        NOW,
        DeviceEvent::Scanned {
            op: op_of(&actions),
            result: Ok(wheels()),
        },
    );
    let actions = m.handle(
        NOW,
        DeviceEvent::AttachDone {
            op: op_of(&actions),
            result: Ok(()),
        },
    );
    let answered = reply_index(&actions, reply).expect("answered");
    let published = actions
        .iter()
        .position(|a| matches!(a, DeviceAction::Publish))
        .expect("published");
    assert!(published < answered, "{actions:?}");
    assert!(m.snapshot().ready);
}

#[test]
fn a_superseding_selection_is_answered_only_after_the_old_operation_ended() {
    let mut m = machine();
    scanned(&mut m);
    let dfgt = crate::common::id_of(m.snapshot(), WheelModel::DrivingForceGT);
    let g27 = crate::common::id_of(m.snapshot(), WheelModel::G27);
    let old = ReplyId(1);
    let new = ReplyId(2);
    let actions = m.handle(
        NOW,
        DeviceEvent::Select {
            device: Some(dfgt),
            reply: old,
        },
    );
    let actions = m.handle(
        NOW,
        DeviceEvent::Scanned {
            op: op_of(&actions),
            result: Ok(wheels()),
        },
    );
    // The DFGT is mid-initialisation.
    let attach = op_of(&actions);
    assert!(matches!(
        actions.iter().find(|a| a.operation().is_some()),
        Some(DeviceAction::OpenAndInitialize { .. })
    ));

    let actions = m.handle(
        NOW,
        DeviceEvent::Select {
            device: Some(g27),
            reply: new,
        },
    );
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, DeviceAction::CancelOperation { op } if *op == attach))
    );
    assert!(
        reply_index(&actions, old).is_some(),
        "superseded selection answered"
    );
    assert!(
        reply_index(&actions, new).is_none(),
        "new selection not yet answered"
    );
    assert!(
        actions.iter().all(|a| a.operation().is_none()),
        "worker still busy"
    );

    // The executor closes the partial transport, then reports the end.
    let actions = m.handle(
        NOW,
        DeviceEvent::AttachDone {
            op: attach,
            result: Err(OperationError::Cancelled),
        },
    );
    assert!(reply_index(&actions, new).is_none());
    let actions = m.handle(
        NOW,
        DeviceEvent::Scanned {
            op: op_of(&actions),
            result: Ok(wheels()),
        },
    );
    let g27_attach = actions
        .iter()
        .find_map(|a| match a {
            DeviceAction::OpenAndInitialize { op, device, .. } => Some((*op, device.clone())),
            _ => None,
        })
        .expect("G27 attach");
    assert_eq!(g27_attach.1.product_id, 0xC29B);
    assert!(reply_index(&actions, new).is_none());

    let actions = m.handle(
        NOW,
        DeviceEvent::AttachDone {
            op: g27_attach.0,
            result: Ok(()),
        },
    );
    let answered = reply_index(&actions, new).expect("answered after the G27 attached");
    assert!(matches!(
        &actions[answered],
        DeviceAction::Reply {
            outcome: ReplyOutcome::Select(SelectResult::Applied),
            ..
        }
    ));
    assert!(
        actions[..answered]
            .iter()
            .any(|a| matches!(a, DeviceAction::Publish))
    );
}
