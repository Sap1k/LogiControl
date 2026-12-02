// SPDX-License-Identifier: GPL-3.0-or-later

//! The integration tests of `logicontrol-protocol`, in one binary: each former`n//! `tests/<name>.rs` file is a module here, so the dependency graph is linked
//! once instead of once per file.

mod common;

mod catalog;
mod effect_codec;
mod golden_reports;
mod ipc_golden;
mod percent_conversion;
mod proptests;
mod registration;
