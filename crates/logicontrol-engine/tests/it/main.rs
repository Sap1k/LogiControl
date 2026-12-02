// SPDX-License-Identifier: GPL-3.0-or-later

//! The integration tests of `logicontrol-engine`, in one binary: each former`n//! `tests/<name>.rs` file is a module here, so the dependency graph is linked
//! once instead of once per file.
//!
//! `tests/render_allocation.rs` stays its own binary: it installs a counting
//! `#[global_allocator]`, which would count every other test's allocations.

mod common;

mod effect_engine;
mod fixes;
mod legacy_traces;
mod randomized;
mod range_lock;
mod safety;
mod session_coordinator;
