// SPDX-License-Identifier: GPL-3.0-or-later

//! The tick core on fake time with a recording sink: output policy, deadlines,
//! faults, attach and detach.

mod common;

use common::*;
use logicontrol_common::{Clock, Micros};
use logicontrol_engine::{ConditionChangeKind, ConditionSlotChange, Coordinator, CoordinatorEvent};
use logicontrol_protocol::{
    ClassicWheelProtocol, ConditionKind, ConditionParameters, FirmwareSlot, RuntimeSettings,
};
use logicontrol_runtime::testing::{RecordingSink, SinkRecord};
use logicontrol_runtime::{OutputSink, PERIOD, RuntimeCore, RuntimeEvent, StepKind};
use std::sync::Arc;

use SinkRecord::{Barrier, Force};

fn attach<M: logicontrol_engine::Mixer + 'static>(
    core: &mut RuntimeCore<M>,
    clock: &logicontrol_common::ManualClock,
    sink: &Arc<RecordingSink>,
    protocol: ClassicWheelProtocol,
) {
    let sink: Arc<dyn OutputSink> = sink.clone();
    command(core, clock, move |core, _| {
        core.attach_output(sink, protocol, Some(Arc::new(|| {})))
            .expect("attach");
    });
}

fn settings(range_degrees: i32, idle_autocenter: i32) -> RuntimeSettings {
    RuntimeSettings {
        range_degrees,
        idle_autocenter,
        ..RuntimeSettings::DEFAULT
    }
}

fn set_settings(
    core: &mut RuntimeCore<Coordinator>,
    clock: &logicontrol_common::ManualClock,
    value: RuntimeSettings,
) {
    command(core, clock, move |core, now| {
        core.mixer_mut()
            .set_runtime_settings(now, value)
            .expect("settings");
    });
}

#[test]
fn dfgt_settings_changes_produce_the_legacy_report_sequence() {
    let p = dfgt();
    let (mut core, clock) = core(Coordinator::default());
    let sink = RecordingSink::new();
    attach(&mut core, &clock, &sink, p);
    // Attach: range (policy reset), force, idle autocenter 0 = parameters + disable.
    assert_eq!(
        sink.take(),
        vec![
            Barrier(cmd([0xF8, 0x81, 0x84, 0x03, 0, 0, 0])),
            Force(0),
            Barrier(cmd([0xFE, 0x0D, 0, 0, 0, 0, 0])),
            Barrier(cmd([0xF5, 0, 0, 0, 0, 0, 0])),
        ]
    );

    set_settings(&mut core, &clock, settings(540, 0));
    let range_540 = cmd([0xF8, 0x81, 0x1C, 0x02, 0, 0, 0]);
    assert_eq!(p.range(540).unwrap().as_slice(), &[range_540]);
    assert_eq!(sink.take(), vec![Barrier(range_540), Force(0)]);

    set_settings(&mut core, &clock, settings(540, 3_000));
    assert_eq!(
        sink.take(),
        vec![
            Force(0),
            Barrier(p.autocenter_parameters(3_000)),
            Barrier(cmd([0x14, 0, 0, 0, 0, 0, 0])),
        ]
    );

    set_settings(&mut core, &clock, settings(900, 0));
    assert_eq!(
        sink.take(),
        vec![
            Barrier(cmd([0xF8, 0x81, 0x84, 0x03, 0, 0, 0])),
            Force(0),
            Barrier(p.autocenter_parameters(0)),
            Barrier(p.disable_autocenter()),
        ]
    );

    // Unchanged settings publish only the force.
    set_settings(&mut core, &clock, settings(900, 0));
    assert_eq!(sink.take(), vec![Force(0)]);
}

#[test]
fn driving_force_pro_range_uses_the_discrete_two_report_sequence() {
    let (mut core, clock) = core(Coordinator::default());
    let sink = RecordingSink::new();
    attach(&mut core, &clock, &sink, dfp());
    assert_eq!(
        &sink.barriers()[..2],
        &[
            cmd([0xF8, 0x03, 0, 0, 0, 0, 0]),
            cmd([0x81, 0x0B, 0, 0, 0, 0, 0])
        ]
    );
    sink.take();
    set_settings(&mut core, &clock, settings(200, 0));
    assert_eq!(
        sink.take(),
        vec![
            Barrier(cmd([0xF8, 0x02, 0, 0, 0, 0, 0])),
            Barrier(cmd([0x81, 0x0B, 0, 0, 0, 0, 0])),
            Force(0),
        ]
    );
}

#[test]
fn unsupported_range_is_reported_once_and_sends_nothing() {
    let script = Script::default();
    script.lock().settings.range_degrees = 540;
    let (mut core, clock) = core(script.mixer());
    let sink = RecordingSink::new();
    attach(&mut core, &clock, &sink, dfp());
    assert!(
        !sink
            .barriers()
            .iter()
            .any(|c| c.0[0] == 0xF8 || c.0[0] == 0x81)
    );
    let events: Vec<_> = core.drain_events().collect();
    assert_eq!(
        events,
        vec![RuntimeEvent::UnsupportedRange { degrees: 540 }]
    );
    command(&mut core, &clock, |_, _| {});
    assert_eq!(core.drain_events().count(), 0);
    assert_eq!(core.telemetry().unsupported_ranges, 1);
}

// Ported from RuntimeTests.RuntimeDisablesAutocenterForEffectsAndRestoresConfiguredIdleStrengthAfterFinalStop.
// Legacy drove an EffectEngine on the real timer; this drives the Coordinator on fake time.
#[test]
fn runtime_disables_autocenter_for_effects_and_restores_configured_idle_strength_after_final_stop()
{
    let (mut core, clock) = core(Coordinator::default());
    let sink = RecordingSink::new();
    attach(&mut core, &clock, &sink, dfgt());
    set_settings(&mut core, &clock, settings(900, 3_000));
    assert!(sink.barriers().iter().any(|c| c.0[0] == 0x14));
    sink.take();

    let ids = Arc::new(std::sync::Mutex::new(None));
    let slot = Arc::clone(&ids);
    command(&mut core, &clock, move |core, now| {
        *slot.lock().unwrap() = Some(play_constant(core.mixer_mut(), now, 1_000));
    });
    assert!(sink.barriers().iter().any(|c| c.0[0] == 0xF5));
    sink.take();

    let (session, handle) = ids.lock().unwrap().expect("ids");
    command(&mut core, &clock, move |core, now| {
        core.mixer_mut()
            .stop_effect(now, session, handle)
            .expect("stop");
    });
    let restored = sink.barriers();
    let position =
        |predicate: &dyn Fn(&[u8; 7]) -> bool| restored.iter().position(|c| predicate(&c.0));
    let stop = position(&|c| c[0] == 0x13).expect("slot-0 stop");
    let parameters = position(&|c| c[0] == 0xFE && c[1] == 0x0D).expect("autocenter parameters");
    let enable = position(&|c| c[0] == 0x14).expect("autocenter enable");
    assert!(stop < parameters);
    assert!(parameters < enable);
    assert_eq!(restored[parameters], dfgt().autocenter_parameters(3_000));
}

// Ported from RuntimeTests.EmergencyStopDisablesIdleAutocenterUntilManualReset, extended to
// assert the exact Emergency Stop report sequence.
#[test]
fn emergency_stop_disables_idle_autocenter_until_manual_reset() {
    let p = dfgt();
    let (mut core, clock) = core(Coordinator::default());
    let sink = RecordingSink::new();
    attach(&mut core, &clock, &sink, p);
    set_settings(&mut core, &clock, settings(900, 3_000));
    assert!(sink.barriers().iter().any(|c| c.0[0] == 0x14));
    command(&mut core, &clock, |core, now| {
        play_constant(core.mixer_mut(), now, 1_000);
    });
    sink.take();

    command(&mut core, &clock, |core, now| {
        core.mixer_mut().emergency_stop(now)
    });
    assert_eq!(
        sink.take(),
        vec![
            Barrier(p.stop_all()),
            Force(0),
            Barrier(p.slot_stop(FirmwareSlot::CONSTANT)),
            Barrier(p.autocenter_parameters(0)),
            Barrier(p.disable_autocenter()),
        ]
    );
    assert!(core.drain_events().any(|e| e
        == RuntimeEvent::Coordinator(CoordinatorEvent::EmergencyStopChanged { latched: true })));
    assert_eq!(core.next_deadline(), None);

    // While latched: zero force only, no autocenter.
    command(&mut core, &clock, |_, _| {});
    assert_eq!(sink.take(), vec![Force(0)]);

    command(&mut core, &clock, |core, now| {
        core.mixer_mut().reset_emergency_stop(now)
    });
    assert_eq!(
        sink.take(),
        vec![
            Force(0),
            Barrier(p.autocenter_parameters(3_000)),
            Barrier(p.enable_autocenter()),
        ]
    );
}

#[test]
fn condition_changes_are_published_in_order_after_the_force() {
    let script = Script::default();
    let spring = ConditionParameters {
        kind: ConditionKind::Spring,
        offset: 0,
        positive_coefficient: 1_000,
        negative_coefficient: -1_000,
        positive_saturation: 10_000,
        negative_saturation: 10_000,
        dead_band: 0,
    };
    let change = |kind, slot| ConditionSlotChange {
        change: kind,
        slot,
        handle: 9,
        parameters: (kind != ConditionChangeKind::Stop).then_some(spring),
    };
    let (mut core, clock) = core(script.mixer());
    let sink = RecordingSink::new();
    attach(&mut core, &clock, &sink, dfgt());
    sink.take();
    {
        let mut state = script.lock();
        state
            .changes
            .push_back(change(ConditionChangeKind::Start, 0));
        state
            .changes
            .push_back(change(ConditionChangeKind::Update, 0));
        state
            .changes
            .push_back(change(ConditionChangeKind::Stop, 0));
        state.stop_all_pending = true;
    }
    command(&mut core, &clock, |_, _| {});
    assert_eq!(
        sink.take(),
        vec![
            Barrier(dfgt().stop_all()),
            Force(0),
            SinkRecord::Condition(change(ConditionChangeKind::Start, 0)),
            SinkRecord::Condition(change(ConditionChangeKind::Update, 0)),
            SinkRecord::Condition(change(ConditionChangeKind::Stop, 0)),
        ]
    );
}

#[test]
fn deadlines_advance_by_whole_periods_and_idle_mixer_does_not_tick() {
    let script = Script::default();
    let (mut core, clock) = core(script.mixer());
    assert_eq!(core.next_deadline(), None);
    assert_eq!(core.step(clock.now()).kind, StepKind::Idle);

    let s = script.clone();
    command(&mut core, &clock, move |_, _| s.play(500));
    let first = START.saturating_add(PERIOD);
    assert_eq!(core.next_deadline(), Some(first));
    assert_eq!(core.step(Micros(first.0 - 1)).kind, StepKind::Idle);

    // On time.
    clock.set(first);
    let report = core.step(first);
    assert_eq!(report.kind, StepKind::Tick);
    assert_eq!(report.missed_deadlines, 0);
    assert_eq!(report.next_deadline, Some(Micros(first.0 + 2_000)));

    // A command between ticks keeps the armed deadline.
    command(&mut core, &clock, |_, _| {});
    assert_eq!(core.next_deadline(), Some(Micros(first.0 + 2_000)));

    // 4.5 ms late: two whole periods are skipped and counted.
    let late = Micros(first.0 + 2_000 + 4_500);
    clock.set(late);
    let report = core.step(late);
    assert_eq!(report.missed_deadlines, 2);
    assert_eq!(report.next_deadline, Some(Micros(first.0 + 8_000)));

    // An overrunning render (2.5 ms) is counted and skips one period.
    script.lock().render_cost = Some((clock.clone(), Micros(2_500)));
    let due = Micros(first.0 + 8_000);
    clock.set(due);
    let report = core.step(due);
    assert_eq!(report.missed_deadlines, 1);
    assert_eq!(report.next_deadline, Some(Micros(first.0 + 12_000)));
    script.lock().render_cost = None;

    // The mixer goes idle: the command batch that sees it disarms the timer.
    let s = script.clone();
    command(&mut core, &clock, move |_, _| s.lock().has_active = false);
    assert_eq!(core.next_deadline(), None);

    let telemetry = core.telemetry();
    assert_eq!(telemetry.ticks, 3);
    assert_eq!(telemetry.missed_deadlines, 3);
    assert_eq!(telemetry.overruns, 1);
    assert_eq!(telemetry.absolute_jitter.iter().sum::<u64>(), 3);
    assert_eq!(
        telemetry.late_jitter[logicontrol_runtime::telemetry::bucket_index(4_500)],
        1
    );
    assert_eq!(telemetry.computation.iter().sum::<u64>(), 3);
    assert_eq!(telemetry.commands, 3);
    assert_eq!(telemetry.command_to_mix.iter().sum::<u64>(), 3);
}

#[test]
fn faulted_sink_is_detached_and_the_mixer_stopped() {
    let script = Script::default();
    script.play(2_000);
    let (mut core, clock) = core(script.mixer());
    let sink = RecordingSink::new();
    attach(&mut core, &clock, &sink, dfgt());
    assert!(sink.has_fault_waker());
    sink.set_faulted();
    sink.take();

    let report = core.step(clock.now());
    assert_eq!(report.kind, StepKind::OutputFault);
    assert_eq!(script.stop_all_calls(), 1);
    assert!(core.output().is_none());
    assert!(!sink.has_fault_waker());
    assert_eq!(
        core.drain_events().collect::<Vec<_>>(),
        vec![RuntimeEvent::OutputFaulted { output: sink.id() }]
    );
    // Nothing reaches the faulted sink afterwards.
    script.play(3_000);
    command(&mut core, &clock, |_, _| {});
    assert!(sink.records().is_empty());
    assert_eq!(core.telemetry().output_faults, 1);
}

#[test]
fn attach_twice_is_refused_and_detach_publishes_stop_all_last() {
    let script = Script::default();
    script.play(2_000);
    let (mut core, clock) = core(script.mixer());
    let sink = RecordingSink::new();
    attach(&mut core, &clock, &sink, dfgt());
    // Effects active at attach: autocenter disabled, no idle autocenter.
    assert_eq!(
        sink.take(),
        vec![
            Barrier(cmd([0xF8, 0x81, 0x84, 0x03, 0, 0, 0])),
            Barrier(dfgt().disable_autocenter()),
            Force(2_000),
        ]
    );
    let other = RecordingSink::new();
    let other_dyn: Arc<dyn OutputSink> = other.clone();
    assert_eq!(
        core.attach_output(other_dyn, dfgt(), None),
        Err(logicontrol_runtime::AttachError::AlreadyAttached)
    );

    let detached = core.detach_output().expect("attached");
    assert_eq!(detached.sink.id(), sink.id());
    assert_eq!(sink.take(), vec![Barrier(dfgt().stop_all())]);
    clock.advance(PERIOD);
    core.step(clock.now());
    assert!(sink.records().is_empty());
    assert!(core.detach_output().is_none());
}

#[test]
fn shutdown_stops_the_mixer_and_ends_with_stop_all() {
    let script = Script::default();
    script.play(2_000);
    let (mut core, clock) = core(script.mixer());
    let sink = RecordingSink::new();
    attach(&mut core, &clock, &sink, dfgt());
    sink.take();
    let detached = core.shutdown(clock.now()).expect("attached");
    assert_eq!(detached.sink.id(), sink.id());
    let p = dfgt();
    assert_eq!(
        sink.take(),
        vec![
            Barrier(p.stop_all()),
            Force(0),
            Barrier(p.slot_stop(FirmwareSlot::CONSTANT)),
            Barrier(p.autocenter_parameters(0)),
            Barrier(p.disable_autocenter()),
            Barrier(p.stop_all()),
        ]
    );
    assert_eq!(script.stop_all_calls(), 1);
}
