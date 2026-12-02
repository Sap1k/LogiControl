// SPDX-License-Identifier: GPL-3.0-or-later

//! The integration tests of `logicontrol-devices`, in one binary: each former`n//! `tests/<name>.rs` file is a module here, so the dependency graph is linked
//! once instead of once per file.

mod common;

mod driver;
mod legacy_device_manager;
mod lifecycle_models;
mod ordering;
mod randomized;
mod settings_and_removal;
mod stale_completions;
