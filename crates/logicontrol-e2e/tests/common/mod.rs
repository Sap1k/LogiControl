// SPDX-License-Identifier: GPL-3.0-or-later

//! The end-to-end harness: the real provider DLL (loaded with `LoadLibraryW`
//! and driven through its COM vtables exactly as DirectInput drives it), the
//! real broker service hosted in-process on fake HID, and helpers that compute
//! the HID bytes a wheel should receive from the protocol encoder, the effect
//! engine and the legacy golden vectors.
//!
//! # Process-wide state
//!
//! The DLL reads the IPC instance from `LOGICONTROL_IPC_INSTANCE` when a
//! driver first connects. The environment is process-wide, so every test in a
//! binary starts with [`serial`], which takes one global lock for the whole
//! test: tests in a binary run strictly one after another, each with its own
//! unique instance name (set while holding the lock, before the test starts a
//! broker or a driver connects), its own broker, its own fake HID and its own
//! temporary data directory. `serial` also refuses to run unless
//! `LOGICONTROL_FORBID_HID=1` is set.
//!
//! Nothing here touches the registry, real DirectInput, a physical device, the
//! production pipe names or the real `%LOCALAPPDATA%\LogiControl`.

#![allow(dead_code)]

pub mod broker;
pub mod dll;
pub mod effects;
pub mod expect;

pub use broker::*;
pub use dll::*;
pub use effects::*;
pub use expect::*;

use logicontrol_ipc::{INSTANCE_ENV_VAR, InstanceName};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Bound for waits on real threads. Generous: the suite also runs with
/// several copies in parallel to prove it holds up under CPU contention.
pub const WAIT: Duration = Duration::from_secs(20);

/// Held for the whole of every test; see the module documentation.
pub struct Serial {
    _guard: MutexGuard<'static, ()>,
}

static SERIAL: Mutex<()> = Mutex::new(());

/// Serialises the test and checks the hardware guard. Call first in every test.
pub fn serial() -> Serial {
    let guard = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        std::env::var("LOGICONTROL_FORBID_HID").as_deref(),
        Ok("1"),
        "the end-to-end suite runs only with LOGICONTROL_FORBID_HID=1 (no physical HID access)"
    );
    Serial { _guard: guard }
}

/// A fresh instance name, unique across processes and tests
/// (`[a-z0-9-]{1,32}`).
pub fn unique_instance() -> InstanceName {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() ^ (d.as_secs() as u32))
        .unwrap_or(0);
    let text = format!("e2e{:x}-{:x}-{:x}", std::process::id(), count, nanos);
    InstanceName::new(&text).expect("generated instance name is valid")
}

/// Points every provider DLL driver created from now on at `instance`.
///
/// Only called with the [`serial`] lock held, before the test starts any
/// thread of its own; no other thread of this process reads the environment
/// concurrently (earlier tests joined all their threads).
pub fn set_instance_env(instance: &InstanceName) {
    // SAFETY: see the function documentation: the serial lock is held and no
    // concurrent reader of the environment exists.
    unsafe { std::env::set_var(INSTANCE_ENV_VAR, instance.as_str()) };
}

/// Polls `check` every 2 ms until it holds or [`WAIT`] passes.
pub fn eventually(mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + WAIT;
    loop {
        if check() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Polls `call` until it returns something `done` accepts, or [`WAIT`]
/// passes; returns the last value.
pub fn retry<T>(mut call: impl FnMut() -> T, mut done: impl FnMut(&T) -> bool) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        let value = call();
        if done(&value) || Instant::now() >= deadline {
            return value;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
