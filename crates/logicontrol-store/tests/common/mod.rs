// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared test support: a settable clock, sequential IDs, store construction.

#![allow(dead_code)]

use logicontrol_common::{ConfigurationId, MemoryDiagnostics};
use logicontrol_protocol::control::{UpsertProfileRequest, WheelTuningSettings};
use logicontrol_store::{IdGenerator, ProfileStore, StoreOptions, WallClock};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use time::OffsetDateTime;
use time::macros::datetime;
use uuid::Uuid;

#[derive(Clone)]
pub struct TestClock(Arc<Mutex<OffsetDateTime>>);

impl TestClock {
    pub fn new() -> Self {
        Self(Arc::new(Mutex::new(datetime!(2026-11-28 10:15:00 UTC))))
    }

    pub fn set(&self, value: OffsetDateTime) {
        *self.0.lock().unwrap() = value;
    }

    pub fn advance_secs(&self, seconds: i64) -> OffsetDateTime {
        let mut now = self.0.lock().unwrap();
        *now += time::Duration::seconds(seconds);
        *now
    }
}

impl WallClock for TestClock {
    fn now(&self) -> OffsetDateTime {
        *self.0.lock().unwrap()
    }
}

#[derive(Clone, Default)]
pub struct SeqIds(Arc<AtomicU64>);

impl IdGenerator for SeqIds {
    fn new_id(&self) -> Uuid {
        let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        Uuid::from_u128(0x1000_0000_0000_4000_8000_0000_0000_0000 | u128::from(n))
    }
}

pub struct Harness {
    pub clock: TestClock,
    pub ids: SeqIds,
    pub diagnostics: MemoryDiagnostics,
}

impl Harness {
    pub fn new() -> Self {
        Self {
            clock: TestClock::new(),
            ids: SeqIds::default(),
            diagnostics: MemoryDiagnostics::new(),
        }
    }

    pub fn options(&self) -> StoreOptions {
        StoreOptions {
            clock: Arc::new(self.clock.clone()),
            ids: Arc::new(self.ids.clone()),
            diagnostics: Arc::new(self.diagnostics.clone()),
        }
    }

    pub fn open(&self, directory: &Path) -> ProfileStore {
        ProfileStore::open(directory, self.options()).expect("store opens")
    }
}

pub fn store_file(directory: &Path) -> PathBuf {
    directory.join(ProfileStore::FILE_NAME)
}

pub fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/legacy")
        .join(name)
}

pub fn wheel_id(n: u128) -> ConfigurationId {
    ConfigurationId(Uuid::from_u128(
        0xAAAA_0000_0000_4000_8000_0000_0000_0000 | n,
    ))
}

pub fn request(
    wheel: ConfigurationId,
    name: &str,
    path: &str,
    settings: WheelTuningSettings,
) -> UpsertProfileRequest {
    UpsertProfileRequest {
        wheel_configuration_id: wheel,
        id: None,
        name: name.to_owned(),
        executable_path: path.to_owned(),
        product_name: String::new(),
        publisher: String::new(),
        settings,
    }
}

/// A fully qualified executable path inside `directory`.
pub fn exe(directory: &Path, name: &str) -> String {
    directory.join(name).to_string_lossy().into_owned()
}

/// Every file name in `directory`, sorted.
pub fn file_names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}
