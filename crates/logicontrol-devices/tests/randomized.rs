// SPDX-License-Identifier: GPL-3.0-or-later

//! Randomized interleavings of events against `DeviceMachine`.
//!
//! Invariants checked after every event:
//! - no panic;
//! - never a `Calibrate`/`ModeSwitch` for a device that is not an identified
//!   compatibility presentation, never an `OpenAndInitialize` for one that is
//!   not an identified native presentation (unknown `C294` revisions included);
//! - never a second operation while one is outstanding;
//! - never an `OpenAndInitialize` while the simulated link holds a transport;
//! - after `Shutdown` and draining, `Exit` was emitted and nothing is attached.

mod common;

use common::FakeResolver;
use logicontrol_common::{ConfigurationId, DeviceId, Micros, NullDiagnostics};
use logicontrol_devices::{
    AttachId, DeviceAction, DeviceEvent, DeviceMachine, OpId, OperationError, ReplyId,
    SettingsOrigin, TimerId,
};
use logicontrol_hid::testing::{DEFAULT_OBSERVATION, devices};
use logicontrol_hid::{HidDeviceInfo, HidError};
use logicontrol_protocol::{RuntimeSettings, WheelModel, try_identify};
use proptest::prelude::*;
use std::sync::Arc;
use uuid::Uuid;

fn pool() -> Vec<HidDeviceInfo> {
    let mut g27c = devices::compatibility(WheelModel::G27, "g");
    let mut g27n = devices::native(WheelModel::G27, "g");
    g27c.location_paths = vec!["G".into()];
    g27n.location_paths = vec!["G".into()];
    let mut foreign = devices::native(WheelModel::DrivingForceGT, "f");
    foreign.vendor_id = 0x1234;
    vec![
        devices::compatibility(WheelModel::DrivingForceGT, "d"),
        devices::native(WheelModel::DrivingForceGT, "d"),
        g27c,
        g27n,
        devices::native(WheelModel::DrivingForcePro, "p"),
        devices::compatibility(WheelModel::G25, "q"),
        devices::unknown_compatibility("u"),
        devices::unknown_compatibility("v"),
        foreign,
    ]
}

#[derive(Default)]
struct Sim {
    outstanding: Option<DeviceAction>,
    attached: Option<AttachId>,
    timers: Vec<TimerId>,
    seen_ops: Vec<OpId>,
    switches: usize,
    attaches: usize,
    exited: bool,
    next_reply: u64,
}

impl Sim {
    fn check(&mut self, actions: Vec<DeviceAction>) {
        for action in actions {
            if let Some(op) = action.operation() {
                assert!(
                    self.outstanding.is_none(),
                    "second operation {action:?} while {:?} is outstanding",
                    self.outstanding
                );
                self.seen_ops.push(op);
                match &action {
                    DeviceAction::Calibrate { device, .. }
                    | DeviceAction::ModeSwitch { device, .. } => {
                        let identity =
                            try_identify(device.vendor_id, device.product_id, device.version)
                                .expect("switching an unidentified device");
                        assert!(!identity.is_preferred_mode());
                        if matches!(action, DeviceAction::ModeSwitch { .. }) {
                            self.switches += 1;
                        }
                    }
                    DeviceAction::OpenAndInitialize { device, .. } => {
                        let identity =
                            try_identify(device.vendor_id, device.product_id, device.version)
                                .expect("opening an unidentified device");
                        assert!(identity.is_preferred_mode());
                        assert!(self.attached.is_none(), "attach while attached");
                        self.attaches += 1;
                    }
                    _ => {}
                }
                self.outstanding = Some(action);
                continue;
            }
            match action {
                DeviceAction::Schedule { timer, .. } => self.timers.push(timer),
                DeviceAction::CancelTimer { timer } => self.timers.retain(|t| *t != timer),
                DeviceAction::Exit => self.exited = true,
                _ => {}
            }
        }
    }

    /// Completes the outstanding operation; `choice` picks the outcome.
    fn complete(&mut self, choice: u8, devices: Vec<HidDeviceInfo>) -> Option<DeviceEvent> {
        let action = self.outstanding.take()?;
        let ok = !choice.is_multiple_of(3);
        Some(match action {
            DeviceAction::Enumerate { op } => DeviceEvent::Scanned {
                op,
                result: if choice.is_multiple_of(7) {
                    Err(HidError::AccessDenied)
                } else {
                    Ok(devices)
                },
            },
            DeviceAction::Calibrate { op, .. } => DeviceEvent::CalibrationDone {
                op,
                result: match choice % 4 {
                    0 => Err(HidError::Timeout),
                    1 => Err(HidError::NotConnected),
                    _ => Ok(DEFAULT_OBSERVATION),
                },
            },
            DeviceAction::ModeSwitch { op, .. } => DeviceEvent::ModeSwitchDone {
                op,
                result: if ok {
                    Ok(())
                } else {
                    Err(OperationError::Hid(HidError::Io(5)))
                },
            },
            DeviceAction::OpenAndInitialize { op, attach, .. } => {
                if ok {
                    self.attached = Some(attach);
                }
                DeviceEvent::AttachDone {
                    op,
                    result: if ok {
                        Ok(())
                    } else {
                        Err(OperationError::Cancelled)
                    },
                }
            }
            DeviceAction::Detach { op, request } => {
                let had = self.attached == Some(request.attach);
                assert!(
                    had,
                    "detach of {:?} while {:?} attached",
                    request.attach, self.attached
                );
                self.attached = None;
                DeviceEvent::DetachDone {
                    op,
                    settings: had.then_some(RuntimeSettings::DEFAULT),
                }
            }
            _ => return None,
        })
    }
}

fn run(script: &[(u8, u8, u16)]) -> (usize, usize) {
    let pool = pool();
    let mut m = DeviceMachine::new(
        common::test_options(),
        Arc::new(FakeResolver::default()),
        Arc::new(NullDiagnostics),
    );
    let mut sim = Sim::default();
    let mut now = Micros::ZERO;
    for &(kind, choice, mask) in script {
        now = now.saturating_add(Micros::from_millis(i64::from(choice % 50)));
        let subset: Vec<HidDeviceInfo> = pool
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, d)| d.clone())
            .collect();
        let event = match kind % 10 {
            0 => DeviceEvent::ScanNow,
            1 => DeviceEvent::Rescan,
            2 => match sim
                .timers
                .get(usize::from(choice) % sim.timers.len().max(1))
            {
                Some(timer) => {
                    let timer = *timer;
                    sim.timers.retain(|t| *t != timer);
                    DeviceEvent::Timer(timer)
                }
                None => DeviceEvent::Timer(TimerId(9_999)),
            },
            3 | 4 => match sim.complete(choice, subset) {
                Some(event) => event,
                None => continue,
            },
            5 => match sim
                .seen_ops
                .get(usize::from(choice) % sim.seen_ops.len().max(1))
                .filter(|op| {
                    sim.outstanding.as_ref().and_then(DeviceAction::operation) != Some(**op)
                }) {
                Some(op) => DeviceEvent::ModeSwitchDone {
                    op: *op,
                    result: Ok(()),
                },
                None => continue,
            },
            6 => {
                sim.next_reply += 1;
                let candidates = &m.snapshot().candidates;
                let device = match choice % 4 {
                    0 => DeviceId::AUTOMATIC,
                    1 => DeviceId(500),
                    _ => candidates
                        .get(usize::from(choice) % candidates.len().max(1))
                        .map_or(DeviceId::AUTOMATIC, |c| c.device_id),
                };
                DeviceEvent::Select {
                    device,
                    reply: ReplyId(sim.next_reply),
                }
            }
            7 => {
                sim.next_reply += 1;
                DeviceEvent::SetSettings {
                    origin: if choice % 2 == 0 {
                        SettingsOrigin::Wheel
                    } else {
                        SettingsOrigin::Profile
                    },
                    settings: RuntimeSettings {
                        range_degrees: [40, 200, 540, 900, 1000][usize::from(choice) % 5],
                        ..RuntimeSettings::DEFAULT
                    },
                    reply: ReplyId(sim.next_reply),
                }
            }
            8 => DeviceEvent::OutputFault {
                attach: sim.attached.unwrap_or(AttachId(u64::from(choice))),
            },
            _ => {
                sim.next_reply += 1;
                let configuration = m
                    .snapshot()
                    .candidates
                    .first()
                    .map_or(ConfigurationId(Uuid::from_u128(7)), |c| c.configuration_id);
                DeviceEvent::RemoveConfiguration {
                    configuration,
                    reply: ReplyId(sim.next_reply),
                }
            }
        };
        let actions = m.handle(now, event);
        sim.check(actions);
    }

    sim.next_reply += 1;
    let actions = m.handle(
        now,
        DeviceEvent::Shutdown {
            reply: ReplyId(sim.next_reply),
        },
    );
    sim.check(actions);
    for round in 0..64u8 {
        if sim.exited {
            break;
        }
        let Some(event) = sim.complete(round, Vec::new()) else {
            break;
        };
        let actions = m.handle(now, event);
        sim.check(actions);
    }
    assert!(sim.exited, "shutdown did not finish");
    assert!(sim.attached.is_none(), "a transport is still attached");
    assert!(!m.has_attachment());
    (sim.switches, sim.attaches)
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 512,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn arbitrary_interleavings_keep_the_invariants(
        script in proptest::collection::vec((any::<u8>(), any::<u8>(), any::<u16>()), 0..120)
    ) {
        let _ = run(&script);
    }
}

#[test]
fn a_long_fixed_script_reaches_every_operation() {
    // Deterministic smoke run: switch the DFGT, attach it natively, then
    // keep interleaving rescans, selections, settings and faults.
    let mut script = vec![
        (0, 2, 0b01), // scan now
        (3, 2, 0b01), // scanned: DFGT compatibility
        (3, 2, 0),    // calibrated
        (3, 2, 0),    // mode switch sent
        (2, 0, 0),    // poll timer
        (3, 2, 0b10), // scanned: DFGT native -> attach
        (3, 2, 0),    // attached
    ];
    for round in 0..300u32 {
        let kind = [0u8, 3, 3, 3, 2, 3, 6, 3, 3, 7, 8, 3, 3][(round % 13) as usize];
        let mask = if round % 26 < 13 { 0b01 } else { 0b10 };
        script.push((kind, (round * 7) as u8, mask));
    }
    let (switches, attaches) = run(&script);
    assert!(switches > 0, "the script never switched a wheel");
    assert!(attaches > 0, "the script never attached a wheel");
}
