// SPDX-License-Identifier: GPL-3.0-or-later

//! Steady-state ticks (render, publish to the HID pump, telemetry, events) must
//! not allocate on the runtime thread. A counting global allocator observes
//! allocations made by this thread only; the pump's writer thread is excluded.

// Shared with the `it` binary; this binary uses part of it.
#[allow(dead_code)]
#[path = "it/common/mod.rs"]
mod common;

use common::*;
use logicontrol_common::{Clock, Micros};
use logicontrol_engine::Coordinator;
use logicontrol_protocol::ipc::StartFlags;
use logicontrol_protocol::{
    ConditionKind, ConditionParameters, EffectDefinition, EffectParameters, EffectUpdateMask,
    WheelModel,
};
use logicontrol_runtime::{OutputSink, PERIOD, StepKind};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountingAllocator;

static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
}

fn note_allocation() {
    if COUNTING.with(Cell::get) {
        ALLOCATIONS.fetch_add(1, Ordering::SeqCst);
    }
}

// SAFETY: every method forwards to the system allocator with the caller's
// arguments unchanged; counting has no effect on the returned memory.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note_allocation();
        // SAFETY: forwarded verbatim; the caller upholds `GlobalAlloc::alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note_allocation();
        // SAFETY: forwarded verbatim; the caller upholds the contract.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note_allocation();
        // SAFETY: forwarded verbatim; `ptr` was allocated by `System` via this allocator.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: forwarded verbatim; `ptr` was allocated by `System` via this allocator.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[test]
fn steady_state_ticks_do_not_allocate() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let pump = wheel.pump();
    let (mut core, clock) = core(Coordinator::default());
    let sink: Arc<dyn OutputSink> = pump.clone();
    let protocol = wheel.protocol;
    command(&mut core, &clock, move |core, _| {
        core.attach_output(sink, protocol, None).unwrap();
    });
    let session = Arc::new(std::sync::Mutex::new(None));
    let slot = Arc::clone(&session);
    command(&mut core, &clock, move |core, now| {
        let (session, _) = play_constant(core.mixer_mut(), now, 2_500);
        let spring = EffectDefinition {
            common: common(logicontrol_protocol::EffectCommon::INFINITE_DURATION),
            parameters: EffectParameters::Condition(ConditionParameters {
                kind: ConditionKind::Spring,
                offset: 0,
                positive_coefficient: 5_000,
                negative_coefficient: -5_000,
                positive_saturation: 10_000,
                negative_saturation: 10_000,
                dead_band: 0,
            }),
        };
        let mixer = core.mixer_mut();
        let handle = mixer
            .upsert_effect(now, session, 0, EffectUpdateMask::ALL, &spring)
            .unwrap();
        mixer
            .start_effect(now, session, handle, 1, StartFlags::RESTART)
            .unwrap();
        *slot.lock().unwrap() = Some(session);
    });
    let session = session.lock().unwrap().expect("session");
    // Warm up (first tick after start may emit one-off barriers).
    for _ in 0..10 {
        let due = core.next_deadline().expect("armed");
        clock.set(due);
        core.step(due);
        core.drain_events().for_each(drop);
    }

    ALLOCATIONS.store(0, Ordering::SeqCst);
    COUNTING.with(|counting| counting.set(true));
    for _ in 0..2_000 {
        let due = core.next_deadline().unwrap_or(Micros::ZERO);
        clock.set(due);
        let _ = core.mixer_mut().heartbeat(due, session);
        let report = core.step(clock.now());
        core.drain_events().for_each(drop);
        assert_eq!(report.kind, StepKind::Tick);
        assert_eq!(report.missed_deadlines, 0);
    }
    COUNTING.with(|counting| counting.set(false));
    assert_eq!(ALLOCATIONS.load(Ordering::SeqCst), 0);
    assert_eq!(
        core.next_deadline().map(|d| d.0 % PERIOD.0),
        Some(START.0 % PERIOD.0)
    );
    drop(core);
    pump.flush(LONG).unwrap();
}

/// The same steady state with the range lock on and a steering sample
/// published before every tick (including wake-ups and an engaged lock).
#[test]
fn steady_state_ticks_with_steering_samples_do_not_allocate() {
    use logicontrol_engine::{MAXIMUM_RAW_STEERING_POSITION, RANGE_LOCK_ENGAGE_HIGH};
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let pump = wheel.pump();
    let (mut core, clock) = core(Coordinator::default());
    assert!(core.set_steering_waker(Arc::new(|| {})));
    let input = core.steering_input();
    let sink: Arc<dyn OutputSink> = pump.clone();
    let protocol = wheel.protocol;
    command(&mut core, &clock, move |core, _| {
        core.attach_output(sink, protocol, None).unwrap();
        let mixer = core.mixer_mut();
        mixer
            .set_runtime_settings(logicontrol_protocol::RuntimeSettings {
                range_degrees: 540,
                ..logicontrol_protocol::RuntimeSettings::DEFAULT
            })
            .unwrap();
        mixer.set_range_lock_enabled(true);
    });
    let session = Arc::new(std::sync::Mutex::new(None));
    let slot = Arc::clone(&session);
    command(&mut core, &clock, move |core, now| {
        let (session, _) = play_constant(core.mixer_mut(), now, 2_500);
        *slot.lock().unwrap() = Some(session);
    });
    let session = session.lock().unwrap().expect("session");
    for _ in 0..10 {
        let due = core.next_deadline().expect("armed");
        clock.set(due);
        input.publish(MAXIMUM_RAW_STEERING_POSITION);
        core.step(due);
        core.drain_events().for_each(drop);
    }

    ALLOCATIONS.store(0, Ordering::SeqCst);
    COUNTING.with(|counting| counting.set(true));
    for tick in 0..2_000 {
        let due = core.next_deadline().unwrap_or(Micros::ZERO);
        clock.set(due);
        let _ = core.mixer_mut().heartbeat(due, session);
        // Alternate inside the engaged zone and the hysteresis band.
        let raw = if tick % 2 == 0 {
            MAXIMUM_RAW_STEERING_POSITION
        } else {
            RANGE_LOCK_ENGAGE_HIGH - 100
        };
        input.publish(raw);
        let report = core.step(clock.now());
        core.drain_events().for_each(drop);
        assert_eq!(report.kind, StepKind::Tick);
        // The right end stop pushes left, back towards centre (negative;
        // corrected sign, hardware observation 2026-11-29).
        assert_eq!(report.snapshot.map(|s| s.software_force), Some(-3_000));
    }
    COUNTING.with(|counting| counting.set(false));
    assert_eq!(ALLOCATIONS.load(Ordering::SeqCst), 0);
    assert_eq!(core.telemetry().steering_samples, 2_010);
    drop(core);
    pump.flush(LONG).unwrap();
}
