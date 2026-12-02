// SPDX-License-Identifier: GPL-3.0-or-later

//! The broker service: wires the building-block crates into a working broker
//! and handles every IPC v2 request. A library so that tests (and the
//! end-to-end suite) can host the real service in-process with fake HID.
//!
//! - [`host`]: [`host::start`] builds and starts everything; [`host::HostHandle`]
//!   waits for and performs the ordered shutdown.
//! - [`config`]: [`HostConfig`], [`HostOptions`], the HID backend bundle, the
//!   [`SteeringSink`] trait and runtime timing injection.
//! - [`system_info`]: the injectable operating-system / Memory Integrity source.
//! - `testing` (feature `testing`): an in-process broker on fake HID for
//!   tests in this and other crates, and the runtime-panic hook.
//!
//! Internally:
//!
//! - `policy`: the engine's `SettingsPolicy` over the profile store;
//! - `link`: the device layer's `OutputLink` (HID output pump hand-off to the
//!   500 Hz runtime) and `WheelConfigResolver` (the profile store);
//! - `events`: the event thread consuming runtime and coordinator events;
//! - `provider` / `control`: one thread per pipe connection;
//! - `overview`: the cheap, revisioned `GetOverview` assembly;
//! - `input`: the control-plane input monitor and the soft-stop steering feed;
//! - `failure`: the single place where internal results become IPC result
//!   codes and error kinds.
//!
//! # Safety model
//!
//! Every path that can leave force applied ends in a firmware StopAll: normal
//! shutdown, control `Shutdown`, provider disconnect or Goodbye, provider hang
//! (lease), invalid input (never reaches the engine), device removal, output
//! write fault, runtime panic, Emergency Stop and the force test's own lease.
//! The tests in `tests/it/stop_all.rs`, `tests/it/control.rs` and
//! `tests/it/soft_stop.rs` pin each path to the fake transport's ordered
//! output log.

pub mod config;
pub mod host;
pub mod system_info;
#[cfg(feature = "testing")]
pub mod testing;

mod control;
mod events;
mod failure;
mod input;
mod link;
mod overview;
mod policy;
mod provider;
mod service;
mod threads;

pub use config::{HostConfig, HostHid, HostOptions, RuntimeTiming, SoftStop, SteeringSink};
pub use host::{HostHandle, ShutdownReason, StartError};
pub use input::{axis_name, steering_position};
pub use system_info::{RegistrySystemInfo, StaticSystemInfo, SystemInfo};
pub use threads::{ThreadKind, ThreadStats};
