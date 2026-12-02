// SPDX-License-Identifier: GPL-3.0-or-later

//! The integration tests of `logicontrol-service`, in one binary: each former`n//! `tests/<name>.rs` file is a module here, so the dependency graph is linked
//! once instead of once per file.

mod common;

mod control;
mod dispatcher;
mod soft_stop;
mod stop_all;
