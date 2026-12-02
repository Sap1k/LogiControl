// SPDX-License-Identifier: GPL-3.0-or-later

//! The render path (`render`, `pop_condition_change`, `take_stop_all_barrier`)
//! must not allocate in steady state. A counting global allocator observes
//! allocations made by this thread while the render path runs.

// Shared with the `it` binary; this binary uses part of it.
#[allow(dead_code)]
#[path = "it/common/mod.rs"]
mod common;

use common::*;
use logicontrol_engine::{Coordinator, Mixer};
use logicontrol_protocol::ipc::StartFlags;
use logicontrol_protocol::{EffectUpdateMask, Waveform};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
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
fn steady_state_render_does_not_allocate() {
    let mut coordinator = Coordinator::default();
    let session = coordinator
        .open_session(us(0), Some("C:\\game.exe"))
        .unwrap();
    let definitions = [
        constant(common(INFINITE), 1_000),
        periodic(common(INFINITE), Waveform::Sine, 3_000, 0, 0, 10_000),
        custom(common_with_period(INFINITE, 2_000), &[100, -200, 300]),
        ramp(common(1_000_000), -500, 500),
        spring(),
    ];
    for definition in &definitions {
        let handle = coordinator
            .upsert_effect(us(0), session, 0, EffectUpdateMask::ALL, definition)
            .unwrap();
        coordinator
            .start_effect(us(0), session, handle, 1, StartFlags::RESTART)
            .unwrap();
    }
    let _ = drain_changes(&mut coordinator);

    ALLOCATIONS.store(0, Ordering::SeqCst);
    COUNTING.with(|counting| counting.set(true));
    let mut now = 0;
    for _ in 0..2_000 {
        now += 2_000;
        let _ = coordinator.heartbeat(us(now), session);
        let snapshot = coordinator.render(us(now));
        let _ = coordinator.take_stop_all_barrier();
        while coordinator.pop_condition_change().is_some() {}
        assert!(snapshot.active_effect_count >= 4);
    }
    COUNTING.with(|counting| counting.set(false));
    assert_eq!(ALLOCATIONS.load(Ordering::SeqCst), 0);
}
