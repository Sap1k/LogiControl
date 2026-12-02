// SPDX-License-Identifier: GPL-3.0-or-later

//! The integration tests of `logicontrol-runtime`, in one binary: each former`n//! `tests/<name>.rs` file is a module here, so the dependency graph is linked
//! once instead of once per file.
//!
//! `tests/render_allocation.rs` stays its own binary: it installs a counting
//! `#[global_allocator]`, which would count every other test's allocations.

mod common;

mod core_policy;
mod force_direction;
mod pump;
mod real_timer;
mod runtime_thread;
mod steering;
