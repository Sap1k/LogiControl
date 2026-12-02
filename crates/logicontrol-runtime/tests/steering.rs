// SPDX-License-Identifier: GPL-3.0-or-later

//! The steering-position path into the mixer (soft stop), on fake time with
//! the real coordinator: delivery, waking an idle runtime, staleness, clear,
//! the disabled default and Emergency Stop. The boundary force's sign and
//! feel are automated-test-only: only a physical wheel can confirm them.
//! The asserted sign is the corrected one: the stop pushes back towards
//! centre, positive at the low (left) raw end and negative at the high end.

mod common;

use common::*;
use logicontrol_common::{Clock, ManualClock, Micros};
use logicontrol_engine::{
    Coordinator, MAXIMUM_RAW_STEERING_POSITION, RANGE_LOCK_ENGAGE_HIGH, RANGE_LOCK_ENGAGE_LOW,
    RANGE_LOCK_RELEASE_HIGH, RANGE_LOCK_RELEASE_LOW, RangeLockState,
};
use logicontrol_protocol::{FirmwareSlot, FirmwareSlotOperation, RuntimeSettings, WheelModel};
use logicontrol_runtime::testing::RecordingSink;
use logicontrol_runtime::{
    OutputSink, PERIOD, RuntimeCore, STEERING_WAKE_INTERVAL, SteeringInput, StepKind, StepReport,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const BOUNDARY: i32 = 3_000;
/// Force while the low raw end (wheel turned fully left) is engaged: pushes
/// right, back towards centre. Positive turns right (hardware observation,
/// 2026-11-29); the legacy code had the opposite sign.
const LOW_END_PUSH: i32 = BOUNDARY;
/// Force while the high raw end (wheel turned fully right) is engaged: pushes
/// left, back towards centre.
const HIGH_END_PUSH: i32 = -BOUNDARY;
const MIDDLE: i32 = 8_192;

fn coordinator(range_lock: bool) -> Coordinator {
    let mut coordinator = Coordinator::default();
    coordinator
        .set_runtime_settings(
            Micros::ZERO,
            RuntimeSettings {
                range_degrees: 540,
                boundary_force: BOUNDARY,
                ..RuntimeSettings::DEFAULT
            },
        )
        .expect("valid settings");
    coordinator.set_range_lock_enabled(Micros::ZERO, range_lock);
    coordinator
}

struct Rig {
    core: RuntimeCore<Coordinator>,
    clock: ManualClock,
    sink: Arc<RecordingSink>,
    input: SteeringInput,
    wakes: Arc<AtomicU64>,
}

impl Rig {
    fn new(range_lock: bool) -> Self {
        let (mut core, clock) = core(coordinator(range_lock));
        let wakes = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&wakes);
        assert!(core.set_steering_waker(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        })));
        let sink = RecordingSink::new();
        let attached: Arc<dyn OutputSink> = sink.clone();
        command(&mut core, &clock, move |core, _| {
            core.attach_output(attached, dfgt(), None).unwrap();
        });
        sink.take();
        let input = core.steering_input();
        Self {
            core,
            clock,
            sink,
            input,
            wakes,
        }
    }

    fn wakes(&self) -> u64 {
        self.wakes.load(Ordering::SeqCst)
    }

    fn step_now(&mut self) -> StepReport {
        self.core.step(self.clock.now())
    }

    /// Advances the clock to the armed deadline and steps.
    fn tick(&mut self) -> StepReport {
        let due = self.core.next_deadline().expect("a tick is armed");
        self.clock.set(due);
        let report = self.core.step(due);
        assert_eq!(report.kind, StepKind::Tick);
        report
    }

    fn force(report: &StepReport) -> i32 {
        report.snapshot.expect("rendered").software_force
    }

    fn last_force(&self) -> Option<i32> {
        self.sink.forces().last().copied()
    }

    fn samples(&self) -> u64 {
        self.core.telemetry().steering_samples
    }
}

#[test]
fn a_published_sample_reaches_the_mixer_on_the_next_step_and_only_the_latest() {
    let mut rig = Rig::new(true);
    rig.input.publish(MIDDLE);
    assert_eq!(rig.samples(), 0, "nothing is delivered before a step");
    assert_eq!(rig.step_now().kind, StepKind::Idle);
    assert_eq!(rig.samples(), 1);
    assert_eq!(
        rig.core.mixer().range_lock_state(),
        RangeLockState::Released
    );

    // Three publications between two steps: only the newest is delivered.
    rig.input.publish(0);
    rig.input.publish(MIDDLE);
    rig.input.publish(MAXIMUM_RAW_STEERING_POSITION);
    let report = rig.step_now();
    assert_eq!(rig.samples(), 2);
    assert_eq!(
        rig.core.mixer().range_lock_state(),
        RangeLockState::HighEndEngaged
    );
    assert_eq!(report.kind, StepKind::Tick);

    // A step with nothing published delivers nothing.
    rig.step_now();
    assert_eq!(rig.samples(), 2);
}

#[test]
fn engages_the_high_end_from_idle_and_goes_idle_after_release() {
    let mut rig = Rig::new(true);
    assert_eq!(rig.core.next_deadline(), None, "idle: no effects");

    rig.input.publish(RANGE_LOCK_ENGAGE_HIGH);
    assert_eq!(rig.wakes(), 1, "entering the engage zone wakes the runtime");
    let report = rig.step_now();
    assert_eq!(report.kind, StepKind::Tick);
    assert_eq!(
        Rig::force(&report),
        HIGH_END_PUSH,
        "high raw end: +boundary_force"
    );
    assert_eq!(rig.last_force(), Some(HIGH_END_PUSH));
    assert!(
        report.next_deadline.is_some(),
        "an engaged lock keeps ticking"
    );

    // While ticking the newest sample is picked up every tick, no wake needed.
    for raw in [
        16_200,
        RANGE_LOCK_RELEASE_HIGH + 1,
        MAXIMUM_RAW_STEERING_POSITION,
    ] {
        rig.input.publish(raw);
        assert_eq!(Rig::force(&rig.tick()), HIGH_END_PUSH);
    }
    assert_eq!(rig.wakes(), 1);

    rig.input.publish(RANGE_LOCK_RELEASE_HIGH);
    let report = rig.tick();
    assert_eq!(Rig::force(&report), 0);
    assert_eq!(rig.last_force(), Some(0), "the release publishes a zero");
    assert_eq!(report.next_deadline, None, "and the runtime goes idle");
    assert_eq!(rig.step_now().kind, StepKind::Idle);
}

#[test]
fn engages_the_low_end_from_idle_and_goes_idle_after_release() {
    let mut rig = Rig::new(true);
    rig.input.publish(RANGE_LOCK_ENGAGE_LOW);
    assert_eq!(rig.wakes(), 1);
    let report = rig.step_now();
    assert_eq!(report.kind, StepKind::Tick);
    assert_eq!(
        Rig::force(&report),
        LOW_END_PUSH,
        "low raw end: -boundary_force"
    );
    assert_eq!(rig.last_force(), Some(LOW_END_PUSH));

    rig.input.publish(RANGE_LOCK_RELEASE_LOW - 1);
    assert_eq!(Rig::force(&rig.tick()), LOW_END_PUSH, "hysteresis holds");
    rig.input.publish(RANGE_LOCK_RELEASE_LOW);
    let report = rig.tick();
    assert_eq!(Rig::force(&report), 0);
    assert_eq!(rig.last_force(), Some(0));
    assert_eq!(report.next_deadline, None);
}

#[test]
fn samples_outside_the_engage_zones_do_not_wake_an_idle_runtime() {
    let mut rig = Rig::new(true);
    for raw in (RANGE_LOCK_ENGAGE_LOW + 1..RANGE_LOCK_ENGAGE_HIGH).step_by(7) {
        rig.input.publish(raw);
    }
    assert_eq!(rig.wakes(), 0);
    assert_eq!(rig.step_now().kind, StepKind::Idle);
    assert_eq!(rig.core.next_deadline(), None);
    assert!(rig.sink.records().is_empty(), "nothing published");
}

#[test]
fn a_wheel_held_at_the_stop_wakes_at_most_once_per_interval() {
    let mut rig = Rig::new(true);
    rig.input.publish(MAXIMUM_RAW_STEERING_POSITION);
    rig.step_now();
    // 1 kHz of reports at the stop for one second while the lock is engaged.
    let mut ticks = 0;
    for _ in 0..1_000 {
        rig.clock.advance(Micros(1_000));
        rig.input.publish(MAXIMUM_RAW_STEERING_POSITION);
        while rig
            .core
            .next_deadline()
            .is_some_and(|due| due <= rig.clock.now())
        {
            let due = rig.core.next_deadline().unwrap_or(Micros::ZERO);
            assert_eq!(Rig::force(&rig.core.step(due)), HIGH_END_PUSH);
            ticks += 1;
        }
    }
    assert_eq!(ticks, 500);
    let interval_count = (1_000_000 / STEERING_WAKE_INTERVAL.0) as u64;
    assert!(rig.wakes() <= interval_count + 1, "{} wakes", rig.wakes());
}

#[test]
fn when_samples_stop_the_runtime_ticks_until_the_lock_releases_then_writes_zero() {
    let mut rig = Rig::new(true);
    rig.input.publish(MAXIMUM_RAW_STEERING_POSITION);
    let engaged_at = rig.clock.now();
    assert_eq!(Rig::force(&rig.step_now()), HIGH_END_PUSH);

    let mut ticks = 0;
    loop {
        let report = rig.tick();
        ticks += 1;
        let elapsed = rig.clock.now().0 - engaged_at.0;
        if elapsed <= Coordinator::RANGE_LOCK_STALE_AFTER.0 {
            assert_eq!(Rig::force(&report), HIGH_END_PUSH, "fresh at {elapsed} us");
            assert!(report.next_deadline.is_some());
        } else {
            assert_eq!(Rig::force(&report), 0, "stale at {elapsed} us");
            assert_eq!(report.next_deadline, None);
            break;
        }
        assert!(ticks < 1_000, "the lock never released");
    }
    assert_eq!(
        ticks as i64,
        Coordinator::RANGE_LOCK_STALE_AFTER.0 / PERIOD.0 + 1
    );
    assert_eq!(rig.last_force(), Some(0));
    assert_eq!(
        rig.core.mixer().range_lock_state(),
        RangeLockState::Released
    );
    assert_eq!(rig.step_now().kind, StepKind::Idle);
}

#[test]
fn clear_releases_an_engaged_lock_by_the_next_tick() {
    let mut rig = Rig::new(true);
    rig.input.publish(RANGE_LOCK_ENGAGE_HIGH);
    rig.step_now();
    rig.input.publish(MAXIMUM_RAW_STEERING_POSITION);
    assert_eq!(Rig::force(&rig.tick()), HIGH_END_PUSH);
    let wakes = rig.wakes();

    rig.input.clear();
    assert_eq!(rig.wakes(), wakes + 1, "clear always wakes the runtime");
    // The woken step (before the tick is due) makes the mixer forget.
    assert_eq!(rig.step_now().kind, StepKind::Idle);
    assert_eq!(
        rig.core.mixer().range_lock_state(),
        RangeLockState::Released
    );
    let report = rig.tick();
    assert_eq!(Rig::force(&report), 0, "zero within one tick period");
    assert_eq!(rig.last_force(), Some(0));
    assert_eq!(report.next_deadline, None);

    // Nothing is delivered until the reader publishes again; then it engages.
    assert_eq!(rig.step_now().kind, StepKind::Idle);
    rig.clock.advance(STEERING_WAKE_INTERVAL);
    rig.input.publish(RANGE_LOCK_ENGAGE_HIGH);
    assert_eq!(Rig::force(&rig.step_now()), HIGH_END_PUSH);
}

#[test]
fn clear_while_idle_produces_nothing_and_a_later_publish_supersedes_it() {
    let mut rig = Rig::new(true);
    rig.input.clear();
    assert_eq!(rig.wakes(), 1);
    assert_eq!(rig.step_now().kind, StepKind::Idle);
    assert_eq!(rig.samples(), 0, "a clear is not a sample");
    assert!(rig.sink.records().is_empty());

    rig.input.clear();
    rig.input.publish(0);
    assert_eq!(
        Rig::force(&rig.step_now()),
        LOW_END_PUSH,
        "the newest information wins"
    );
    assert_eq!(rig.samples(), 1);
}

#[test]
fn with_the_range_lock_disabled_samples_change_nothing() {
    let mut rig = Rig::new(false);
    assert!(!rig.core.mixer().is_range_lock_enabled());

    rig.input.publish(MAXIMUM_RAW_STEERING_POSITION);
    assert_eq!(
        rig.wakes(),
        1,
        "the designed wake for an engage-zone sample"
    );
    assert_eq!(rig.step_now().kind, StepKind::Idle);
    for _ in 0..1_000 {
        rig.input.publish(0);
        rig.input.publish(MAXIMUM_RAW_STEERING_POSITION);
        rig.input.publish(MIDDLE);
    }
    assert_eq!(rig.wakes(), 1, "no further wake within the interval");
    assert_eq!(rig.step_now().kind, StepKind::Idle);
    rig.clock.advance(STEERING_WAKE_INTERVAL);
    rig.input.publish(0);
    assert_eq!(rig.wakes(), 2, "at most one per interval");
    assert_eq!(rig.step_now().kind, StepKind::Idle);

    assert_eq!(rig.core.next_deadline(), None);
    assert_eq!(
        rig.core.mixer().range_lock_state(),
        RangeLockState::Released
    );
    assert!(rig.sink.records().is_empty(), "no force, nothing published");
    assert_eq!(rig.core.telemetry().ticks, 0);
}

#[test]
fn emergency_stop_releases_the_lock_and_it_reengages_only_on_fresh_samples() {
    let mut rig = Rig::new(true);
    rig.input.publish(MAXIMUM_RAW_STEERING_POSITION);
    assert_eq!(Rig::force(&rig.step_now()), HIGH_END_PUSH);

    command(&mut rig.core, &rig.clock, |core, now| {
        core.mixer_mut().emergency_stop(now);
    });
    assert_eq!(rig.last_force(), Some(0), "Emergency Stop writes zero");
    assert_eq!(rig.core.next_deadline(), None);
    assert_eq!(
        rig.core.mixer().range_lock_state(),
        RangeLockState::Released
    );

    // While latched the coordinator still tracks positions, but output stays
    // zero and the runtime stays idle.
    rig.sink.take();
    rig.clock.advance(STEERING_WAKE_INTERVAL);
    rig.input.publish(MAXIMUM_RAW_STEERING_POSITION);
    assert_eq!(rig.step_now().kind, StepKind::Idle);
    assert_eq!(rig.core.next_deadline(), None);
    assert!(rig.sink.forces().is_empty());

    // The last sample goes stale before the reset: no boundary force on reset.
    rig.clock
        .advance(Micros(Coordinator::RANGE_LOCK_STALE_AFTER.0 + 1));
    command(&mut rig.core, &rig.clock, |core, now| {
        core.mixer_mut().reset_emergency_stop(now);
    });
    assert_eq!(rig.sink.forces(), [0]);
    assert_eq!(
        rig.core.mixer().range_lock_state(),
        RangeLockState::Released
    );
    assert_eq!(rig.core.next_deadline(), None);

    // A sample after the reset engages it again.
    rig.input.publish(MAXIMUM_RAW_STEERING_POSITION);
    assert_eq!(Rig::force(&rig.step_now()), HIGH_END_PUSH);
}

#[test]
fn stop_all_now_is_not_undone_by_a_pending_sample() {
    let mut rig = Rig::new(true);
    rig.input.publish(MAXIMUM_RAW_STEERING_POSITION);
    assert_eq!(Rig::force(&rig.step_now()), HIGH_END_PUSH);
    rig.input.publish(MAXIMUM_RAW_STEERING_POSITION);
    let now = rig.clock.now();
    rig.core.stop_all_now(now);
    assert_eq!(rig.last_force(), Some(0));
    assert_eq!(
        rig.core.mixer().range_lock_state(),
        RangeLockState::Released
    );
    // The pending sample is delivered by the next step, like any other.
    let report = rig.tick();
    assert_eq!(Rig::force(&report), HIGH_END_PUSH);
}

// ---------------------------------------------------------------- runtime thread

#[test]
fn a_published_sample_wakes_the_runtime_thread_and_reaches_the_wheel() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let pump = wheel.pump();
    let (runtime, timer) = start_manual(coordinator(true));
    let sink: Arc<dyn OutputSink> = pump.clone();
    runtime.attach_output(sink, wheel.protocol, LONG).unwrap();
    assert_eq!(timer.wait_until_blocked(LONG), Some(None), "idle");
    let input = runtime.steering_input();

    // From another thread, as the input reader would.
    let reader = input.clone();
    std::thread::spawn(move || reader.publish(MAXIMUM_RAW_STEERING_POSITION))
        .join()
        .unwrap();
    let blocked = timer.wait_until_blocked(LONG).expect("blocked");
    assert!(blocked.is_some(), "woken and ticking");
    pump.flush(LONG).unwrap();
    let start = wheel
        .protocol
        .constant(
            FirmwareSlot::CONSTANT,
            FirmwareSlotOperation::Start,
            HIGH_END_PUSH,
        )
        .0;
    assert_eq!(wheel.writes().last(), Some(&start));
    // At the right end the stop pushes left: a wire byte above 0x80
    // (0x80 + round(3000 / 10000 * 127) = 0x80 + 38).
    assert_eq!(start[2], 0xA6);

    input.publish(MIDDLE);
    assert!(timer.fire(Micros::ZERO, LONG).is_some());
    assert_eq!(timer.wait_until_blocked(LONG), Some(None), "idle again");
    pump.flush(LONG).unwrap();
    let zero = wheel
        .protocol
        .constant(FirmwareSlot::CONSTANT, FirmwareSlotOperation::Update, 0)
        .0;
    assert_eq!(wheel.writes().last(), Some(&zero));
    let telemetry = runtime.telemetry();
    assert_eq!(telemetry.steering_samples, 2);
    assert_eq!(telemetry.ticks, 2);
    runtime.shutdown();
}

#[test]
fn the_runtime_thread_keeps_ticking_until_a_stale_lock_releases() {
    let sink = RecordingSink::new();
    let (runtime, timer) = start_manual(coordinator(true));
    let attached: Arc<dyn OutputSink> = sink.clone();
    runtime.attach_output(attached, dfgt(), LONG).unwrap();
    runtime.steering_input().publish(RANGE_LOCK_ENGAGE_LOW);
    assert!(timer.wait_until_blocked(LONG).expect("blocked").is_some());
    let mut fired = 0;
    while timer.fire(Micros::ZERO, LONG).is_some() {
        fired += 1;
        assert!(fired < 1_000, "the lock never released");
    }
    assert_eq!(timer.wait_until_blocked(LONG), Some(None));
    assert_eq!(
        fired as i64,
        Coordinator::RANGE_LOCK_STALE_AFTER.0 / PERIOD.0 + 1
    );
    let forces = sink.forces();
    assert_eq!(forces.last(), Some(&0));
    assert!(forces.contains(&LOW_END_PUSH));
    runtime.shutdown();
}

#[test]
fn clear_on_the_runtime_thread_releases_within_one_tick() {
    let sink = RecordingSink::new();
    let (runtime, timer) = start_manual(coordinator(true));
    let attached: Arc<dyn OutputSink> = sink.clone();
    runtime.attach_output(attached, dfgt(), LONG).unwrap();
    let input = runtime.steering_input();
    input.publish(MAXIMUM_RAW_STEERING_POSITION);
    assert!(timer.wait_until_blocked(LONG).expect("blocked").is_some());
    input.clear();
    // The clear is consumed by the woken step; the next tick writes zero.
    assert!(timer.wait_until_blocked(LONG).expect("blocked").is_some());
    assert!(timer.fire(Micros::ZERO, LONG).is_some());
    assert_eq!(timer.wait_until_blocked(LONG), Some(None));
    assert_eq!(sink.forces().last(), Some(&0));
    assert!(
        !runtime
            .invoke(
                |c, _| c.range_lock_state() != RangeLockState::Released,
                LONG
            )
            .unwrap()
    );
    runtime.shutdown();
}

#[test]
fn steering_input_is_send_sync_and_survives_shutdown() {
    fn assert_send_sync<T: Send + Sync + Clone>() {}
    assert_send_sync::<SteeringInput>();
    let (runtime, _timer) = start_manual(coordinator(true));
    let input = runtime.steering_input();
    runtime.shutdown();
    input.publish(0);
    input.clear();
}
