// SPDX-License-Identifier: GPL-3.0-or-later

//! The control panel's tests without a Slint backend, in one binary: the
//! reducer and scenario tests, the worker and pipe paths against a scripted
//! server, and the reducer against the real in-process broker. Each former
//! `tests/<name>.rs` file is a module here.
//!
//! The headless Slint tests are the separate `headless` binary, so these
//! tests' wall-clock bounds (`pipe_backend`'s request deadlines) never share
//! the process with them.

mod common;

mod force_test;
mod keyed_model;
mod legacy_ports;
mod pipe_backend;
mod provider_flow;
mod real_broker;
mod reducer;
mod scenarios;
