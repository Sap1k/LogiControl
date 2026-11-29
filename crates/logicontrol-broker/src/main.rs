// SPDX-License-Identifier: GPL-3.0-or-later

//! The broker executable (`LogiControl.Broker.exe`): command line, console
//! control handling and single-instance startup around
//! `logicontrol_service::host`.
//!
//! - [`cli`]: the clap model; [`exit`]: exit codes;
//! - [`serve`]: backend selection, start, shutdown triggers ([`signals`]);
//! - [`commands`] + [`format`]: client commands over the control pipe;
//! - [`list`]: read-only HID enumeration; [`bench`]: runtime timing benchmark;
//! - [`datadir`], [`version`].

mod bench;
mod cli;
mod commands;
mod datadir;
mod exit;
mod format;
mod list;
mod serve;
mod signals;
mod version;

use crate::cli::Command;
use crate::commands::Outcome;
use crate::exit::Exit;
use std::io::Write;
use std::process::ExitCode;

fn main() -> ExitCode {
    // --version and --help are answered here, before anything else happens.
    let cli = match cli::parse_from(std::env::args_os()) {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            return ExitCode::from(u8::try_from(error.exit_code()).unwrap_or(Exit::Usage.code()));
        }
    };
    let exit = match cli.command {
        None => run_serve(cli.serve),
        Some(Command::Serve(args)) => run_serve(args),
        Some(Command::List { json }) => emit(list::run(
            json,
            logicontrol_hid::guard::hardware_access_forbidden(),
            || Box::new(logicontrol_hid::win32::Win32HidEnumerator::new()),
        )),
        Some(Command::BenchRuntime(args)) => {
            emit(bench::run(args.seconds, args.runs, args.stress, args.json))
        }
        Some(command) => match commands::request_of(&command) {
            Some((request, client)) => emit(commands::run(request, client)),
            None => Exit::Usage,
        },
    };
    exit.into()
}

/// `serve`, with a panic on the main thread mapped to the documented code
/// (the host is dropped while unwinding, which runs the ordered shutdown).
fn run_serve(args: cli::ServeArgs) -> Exit {
    match std::panic::catch_unwind(|| serve::run(args)) {
        Ok(exit) => exit,
        Err(_) => Exit::InternalFailure,
    }
}

fn emit(outcome: Outcome) -> Exit {
    if !outcome.stdout.is_empty() {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(outcome.stdout.as_bytes());
        let _ = stdout.flush();
    }
    if !outcome.stderr.is_empty() {
        let _ = std::io::stderr()
            .lock()
            .write_all(outcome.stderr.as_bytes());
    }
    outcome.exit
}
