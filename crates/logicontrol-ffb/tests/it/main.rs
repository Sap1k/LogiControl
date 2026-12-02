// SPDX-License-Identifier: GPL-3.0-or-later

//! The integration tests of `logicontrol-ffb`, in one binary: each former`n//! `tests/<name>.rs` file is a module here, so the dependency graph is linked
//! once instead of once per file.
//!
//! `tests/com_inprocess.rs` stays its own binary: it asserts the process-global
//! object and lock counters behind `DllCanUnloadNow`, which the drivers these
//! tests create would change.

mod common;

mod fixtures;
mod marshaller;
mod pipe_backend;
