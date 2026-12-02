// SPDX-License-Identifier: GPL-3.0-or-later

//! Scenario 9: lifecycle hygiene. Every scenario in this suite already ends
//! with `Dll::unload` (`DllCanUnloadNow == S_OK`, no heartbeat thread left,
//! `FreeLibrary`) and `TestBroker::finish` (StopAll last per wheel, every
//! transport dropped, every broker thread joined, nothing written after
//! shutdown). This file repeats a whole connect/play/disconnect cycle many
//! times in one process to catch leaks of threads and handles.

mod common;

use common::*;
use logicontrol_hid::testing::{FakeEnumerator, FakeHid, devices};
use logicontrol_protocol::{FirmwareSlotOperation, WheelModel};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetProcessHandleCount,
};

fn process_threads() -> usize {
    let mut count = 0;
    // SAFETY: Toolhelp enumeration of this process's threads; the snapshot
    // handle is closed here.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0).expect("snapshot");
        let pid = GetCurrentProcessId();
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut more = Thread32First(snapshot, &mut entry).is_ok();
        while more {
            if entry.th32OwnerProcessID == pid {
                count += 1;
            }
            more = Thread32Next(snapshot, &mut entry).is_ok();
        }
        let _ = windows::Win32::Foundation::CloseHandle(snapshot);
    }
    count
}

fn process_handles() -> u32 {
    let mut count = 0;
    // SAFETY: querying this process's own handle count into a local.
    unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) }.expect("handle count");
    count
}

/// One full cycle: broker up, DLL loaded, a game binds, plays, stops,
/// releases, DLL unloaded, broker down; every hygiene check in between.
fn cycle(model: WheelModel, magnitude: i32) {
    let device = devices::native(model, "e2e-cycle");
    let path = device.path.clone();
    let hid = FakeHid {
        enumerator: FakeEnumerator::with_devices(vec![device]),
        ..FakeHid::new()
    };
    let broker = Builder::new(hid).start_for_dll();
    broker.wait_ready();
    let wheel = Wheel::new(model);
    let dll = Dll::load();
    {
        let game = dll.game();
        assert_eq!(game.bind(&path), S_OK);
        let mut effect = Effect::constant(magnitude);
        let handle = game.create(&mut effect).expect("download");
        let mark = broker.writes().len();
        assert_eq!(game.start(handle), S_OK);
        broker.expect_writes(mark, "cycle force", |w| {
            w.contains(&wheel.constant(FirmwareSlotOperation::Start, magnitude))
        });
        assert!(eventually(|| heartbeat_threads() == 1));
        assert_eq!(game.stop(handle), S_OK);
        assert_eq!(game.destroy(handle), S_OK);
        assert_eq!(game.release(), 0);
    }
    broker.wait_no_sessions();
    assert!(eventually(|| broker.host().open_connections() == 0));
    dll.unload();
    broker.finish();
}

#[test]
fn twenty_full_cycles_leak_no_threads_or_handles() {
    let _serial = serial();
    // Warm-up: lazily created process-wide resources (thread pool, loader
    // data, the first temp directory) are excluded from the baseline.
    cycle(WheelModel::DrivingForceGT, 4_000);
    let threads = process_threads();
    let handles = process_handles();
    let models = WheelModel::ALL;
    for iteration in 0..20 {
        let model = models[iteration % models.len()];
        cycle(model, 1_000 + 400 * iteration as i32);
        assert_eq!(heartbeat_threads(), 0);
    }
    let threads_after = process_threads();
    let handles_after = process_handles();
    eprintln!("threads {threads} -> {threads_after}, handles {handles} -> {handles_after}");
    assert!(
        threads_after <= threads + 2,
        "threads grew from {threads} to {threads_after} over 20 cycles"
    );
    assert!(
        handles_after <= handles + 10,
        "handles grew from {handles} to {handles_after} over 20 cycles"
    );
}

/// Many drivers from one DLL, created and released without ever connecting
/// and while connected, leave the DLL unloadable.
#[test]
fn drivers_created_and_released_in_any_state_leave_the_dll_unloadable() {
    let _serial = serial();
    let device = devices::native(WheelModel::G27, "e2e-drivers");
    let path = device.path.clone();
    let hid = FakeHid {
        enumerator: FakeEnumerator::with_devices(vec![device]),
        ..FakeHid::new()
    };
    let broker = Builder::new(hid).start_for_dll();
    broker.wait_ready();
    let dll = Dll::load();
    // Never bound, bound but never connected, connected and idle, connected
    // with a downloaded effect, connected and playing.
    let never = dll.game();
    let bound = dll.game();
    assert_eq!(bound.bind(&path), S_OK);
    let idle = dll.game();
    assert_eq!(idle.bind(&path), S_OK);
    assert_eq!(idle.set_gain(10_000), S_OK);
    let downloaded = dll.game();
    assert_eq!(downloaded.bind(&path), S_OK);
    let mut effect = Effect::constant(2_000);
    downloaded.create(&mut effect).expect("download");
    let playing = dll.game();
    assert_eq!(playing.bind(&path), S_OK);
    let handle = playing.create(&mut effect).expect("download");
    assert_eq!(playing.start(handle), S_OK);
    assert_eq!(broker.host().cached_status().session_count, 3);
    assert!(eventually(|| heartbeat_threads() == 3));
    assert_eq!(dll.can_unload_now(), S_FALSE);
    let mark = broker.writes().len();
    for game in [playing, downloaded, idle, bound, never] {
        assert_eq!(game.release(), 0);
    }
    broker.expect_writes(mark, "owner released", |w| stop_all_after(w, 0).is_some());
    broker.wait_no_sessions();
    dll.unload();
    broker.finish();
}
