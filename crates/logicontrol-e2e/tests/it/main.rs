// SPDX-License-Identifier: GPL-3.0-or-later

//! The integration tests of `logicontrol-e2e`, in one binary: each former
//! `tests/<name>.rs` file is a module here, so the dependency graph is linked
//! once instead of once per file.
//!
//! Every test here holds the process-wide [`common::serial`] lock, so they
//! run one after another. `tests/lifecycle.rs` and `tests/loader.rs` stay
//! their own binaries: they count the process's threads, handles and DLL
//! heartbeat threads, which the threads of sibling tests (the test harness's
//! own included) would disturb.

mod common;

mod effects;
mod happy_path;
mod safety;
mod sessions;
mod soft_stop;
