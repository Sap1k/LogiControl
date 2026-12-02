// SPDX-License-Identifier: GPL-3.0-or-later

//! LogiControl's DirectInput provider registration.
//!
//! The control panel uses the read-only parts in-process ([`status::status`]
//! with [`WindowsRegistry`], [`Plan`]) and launches the `logicontrol-setup`
//! binary elevated for `install`/`repair`/`uninstall`, reading the outcome
//! from `--result-file` (a [`cli::CommandResult`]).
//!
//! Every registry operation goes through the [`Registry`] trait; the tests
//! use [`registry::memory::MemoryRegistry`] and never touch the real
//! registry. Registration is backup-first and uninstall removes only what the
//! manifest proves this tool wrote.
//!
//! In-process status for the UI:
//!
//! ```no_run
//! let report = logicontrol_setup::system_status(None);
//! println!("{:?}: {}", report.state, report.summary);
//! ```

pub mod cli;
pub mod discovery;
pub mod engine;
pub mod pe;
pub mod plan;
pub mod registry;
pub mod state;
pub mod status;
pub mod value;
pub mod win32;

pub use plan::Plan;
pub use registry::Registry;
pub use status::{InstallState, StatusReport};
pub use win32::WindowsRegistry;

use std::path::{Path, PathBuf};

/// Status of this machine, read-only and without elevation: the real
/// registry, the default state directory, and the DLLs next to `app_dir`
/// (default: the running executable's folder) as the expected DLLs.
///
/// Errors (unreadable registry, unknown Program Files) are reported as
/// [`InstallState::Unknown`] inside the report.
pub fn system_status(app_dir: Option<&Path>) -> StatusReport {
    let dir: Option<PathBuf> = app_dir
        .map(Path::to_path_buf)
        .or_else(discovery::executable_dir);
    let expected = dir
        .as_deref()
        .and_then(|dir| discovery::discover(dir).ok())
        .and_then(|found| {
            Some((
                found.x64.to_str()?.to_owned(),
                found.x86.to_str()?.to_owned(),
            ))
        });
    let state_dir = match win32::default_state_dir() {
        Ok(path) => path,
        Err(error) => {
            return status::unknown(
                "LogiControl cannot tell whether the force-feedback provider is installed, because the Program Files folder could not be located.",
                error.to_string(),
            );
        }
    };
    status::status(
        &WindowsRegistry,
        &state::StateDir::new(state_dir),
        &status::StatusInputs {
            check_dll: &cli::inspect_dll,
            expected_dlls: expected,
        },
    )
}
