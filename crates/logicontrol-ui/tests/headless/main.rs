// SPDX-License-Identifier: GPL-3.0-or-later

//! The control panel's headless Slint tests, in one binary: each former
//! `tests/<name>.rs` file is a module here.
//!
//! Sharing a process changes nothing for them. Every piece of Slint state
//! they touch is per thread: the platform (`set_platform` stores it in a
//! thread-local context), the mock clock and animation driver, the timer list
//! and the testing backend's window list; the backend creates no event-loop
//! proxy without threading. The test harness runs every test on a thread of
//! its own, and [`common::init`] installs the testing backend once per thread,
//! exactly as it did when each file was its own binary.

mod common;

mod entrance_animation;
mod icons;
mod motion;
mod polish;
mod popups;
mod scroll_position;
mod ui_behaviour;
mod ui_host;
