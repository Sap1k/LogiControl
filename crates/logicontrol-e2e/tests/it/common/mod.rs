// SPDX-License-Identifier: GPL-3.0-or-later

//! The end-to-end harness: the real provider DLL (loaded with `LoadLibraryW`
//! and driven through its COM vtables exactly as DirectInput drives it), the
//! real broker service hosted in-process on fake HID
//! (`logicontrol_service::testing`, started with [`StartForDll::start_for_dll`]
//! so the DLL finds it), and helpers that compute the HID bytes a wheel should
//! receive from the protocol encoder, the effect engine and the legacy golden
//! vectors.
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

pub mod dll;
pub mod effects;
pub mod expect;

pub use dll::*;
pub use effects::*;
pub use expect::*;
pub use logicontrol_service::testing::{
    Builder, RecordingSteering, SteeringEvent, TestBroker, WAIT, eventually, has_diagnostic,
    own_executable,
};

use logicontrol_ipc::testing::unique_instance;
use logicontrol_ipc::{INSTANCE_ENV_VAR, InstanceName};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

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

/// Starting a [`Builder`] so that the provider DLL finds the broker.
pub trait StartForDll {
    /// Picks the instance (a fresh unique one unless the builder names one),
    /// points the provider DLL at it with [`set_instance_env`], and starts
    /// the broker. Call with the [`serial`] lock held.
    fn start_for_dll(self) -> TestBroker;
}

impl StartForDll for Builder {
    fn start_for_dll(self) -> TestBroker {
        let instance = self.instance.clone().unwrap_or_else(unique_instance);
        set_instance_env(&instance);
        self.instance(instance).start()
    }
}

/// Assertions on a [`TestBroker`]'s write log in terms of this crate's
/// expectation helpers.
pub trait BrokerExpect {
    /// Waits until the write log, from index `mark` on, satisfies
    /// `predicate`; panics with the log otherwise.
    fn expect_writes(&self, mark: usize, what: &str, predicate: impl FnMut(&[Vec<u8>]) -> bool);

    /// Waits until the writes from `mark` on that change the wheel's state
    /// (see [`effective_since`]) are exactly `expected`.
    fn expect_changes(&self, mark: usize, what: &str, expected: &[Vec<u8>]);
}

impl BrokerExpect for TestBroker {
    fn expect_writes(
        &self,
        mark: usize,
        what: &str,
        mut predicate: impl FnMut(&[Vec<u8>]) -> bool,
    ) {
        let ok = self.wait_writes(|w| w.len() >= mark && predicate(&w[mark..]));
        assert!(
            ok,
            "{what}: writes since {mark}: {:02x?}",
            &self.writes()[mark.min(self.writes().len())..]
        );
    }

    fn expect_changes(&self, mark: usize, what: &str, expected: &[Vec<u8>]) {
        let ok = self.wait_writes(|w| effective_since(w, mark) == expected);
        assert!(
            ok,
            "{what}: expected {expected:02x?}, got {:02x?}",
            effective_since(&self.writes(), mark)
        );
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
