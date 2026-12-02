// SPDX-License-Identifier: GPL-3.0-or-later

//! `logicontrol-setup`: installs and uninstalls LogiControl's DirectInput
//! force-feedback provider. Backup-first; removes only manifest-owned
//! entries. Never prompts and never self-elevates. See [`logicontrol_setup::cli`].

use logicontrol_setup::cli::{self, Host};
use logicontrol_setup::win32::SystemError;
use logicontrol_setup::{Registry, WindowsRegistry, discovery, win32};
use std::path::PathBuf;
use std::process::ExitCode;

struct SystemHost {
    registry: WindowsRegistry,
}

impl Host for SystemHost {
    fn is_elevated(&self) -> Result<bool, SystemError> {
        win32::is_elevated()
    }

    fn default_state_dir(&self) -> Result<PathBuf, SystemError> {
        win32::default_state_dir()
    }

    fn executable_dir(&self) -> Option<PathBuf> {
        discovery::executable_dir()
    }

    fn registry(&mut self) -> &mut dyn Registry {
        &mut self.registry
    }
}

fn main() -> ExitCode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let mut host = SystemHost {
        registry: WindowsRegistry,
    };
    let result = cli::run(
        &args,
        &mut host,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    );
    ExitCode::from(result.exit_code)
}
