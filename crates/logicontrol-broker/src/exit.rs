// SPDX-License-Identifier: GPL-3.0-or-later

//! Process exit codes. Every command maps its outcome to exactly one of these.

use logicontrol_client::ClientError;
use logicontrol_service::StartError;
use std::process::ExitCode;

/// The documented exit codes (also listed in `--help`, see [`HELP_TEXT`]).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
#[repr(u8)]
pub enum Exit {
    /// Success; for `serve`, a clean ordered shutdown.
    Ok = 0,
    /// The broker panicked after it had started (the ordered shutdown still
    /// ran), or `list` could not enumerate devices.
    InternalFailure = 1,
    /// Invalid command line.
    Usage = 2,
    /// Another broker already owns this instance's pipes.
    AlreadyRunning = 3,
    /// The data directory or the profile store could not be used.
    DataDirectory = 4,
    /// The broker could not start (pipes, effect runtime or a thread).
    StartFailure = 5,
    /// `LOGICONTROL_FORBID_HID` forbids hardware access and `--fake-hid` was not given.
    HardwareForbidden = 6,
    /// Client commands: no broker is running on this instance.
    NotRunning = 7,
    /// Client commands: the broker refused the request or did not answer properly.
    RequestFailed = 8,
    /// `bench-runtime`: at least one run missed the timing goals.
    GoalsMissed = 9,
}

/// The exit-code table printed at the end of `--help`.
pub const HELP_TEXT: &str = "\
Exit codes:
  0  success (serve: clean ordered shutdown)
  1  internal failure: a panic in serve (the ordered shutdown still ran), or list
     could not enumerate devices
  2  invalid command line
  3  another broker is already running on this instance
  4  the data directory or profile store could not be used
  5  the broker could not start (pipes, effect runtime or a thread)
  6  hardware access is forbidden (LOGICONTROL_FORBID_HID) and --fake-hid was not given
  7  no broker is running (client commands)
  8  the broker refused the request or did not answer properly (client commands)
  9  bench-runtime: the timing goals were missed";

impl Exit {
    /// The numeric process exit code.
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// Exit code for a failed [`logicontrol_service::host::start`].
    pub fn from_start_error(error: &StartError) -> Self {
        match error {
            StartError::AlreadyRunning => Self::AlreadyRunning,
            StartError::DataDirectory(_) | StartError::Store(_) => Self::DataDirectory,
            StartError::PipeName(_)
            | StartError::Pipe(_)
            | StartError::Runtime(_)
            | StartError::Thread(_) => Self::StartFailure,
        }
    }

    /// Exit code for a failed control request.
    pub fn from_client_error(error: &ClientError) -> Self {
        match error {
            ClientError::NotRunning => Self::NotRunning,
            _ => Self::RequestFailed,
        }
    }
}

impl From<Exit> for ExitCode {
    fn from(value: Exit) -> Self {
        ExitCode::from(value.code())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use logicontrol_protocol::ipc::{ErrorKind, ResultCode};

    #[test]
    fn codes_are_distinct_and_documented() {
        let all = [
            Exit::Ok,
            Exit::InternalFailure,
            Exit::Usage,
            Exit::AlreadyRunning,
            Exit::DataDirectory,
            Exit::StartFailure,
            Exit::HardwareForbidden,
            Exit::NotRunning,
            Exit::RequestFailed,
            Exit::GoalsMissed,
        ];
        let mut codes: Vec<u8> = all.iter().map(|e| e.code()).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), all.len());
        for exit in all {
            assert!(
                HELP_TEXT.contains(&format!("\n  {}  ", exit.code())),
                "{exit:?} is not documented"
            );
        }
        assert_eq!(Exit::AlreadyRunning.code(), 3, "fixed by docs/ipc-v2.md");
        assert_eq!(Exit::Usage.code(), 2, "clap's usage-error code");
    }

    #[test]
    fn start_errors_map_to_their_codes() {
        assert_eq!(
            Exit::from_start_error(&StartError::AlreadyRunning),
            Exit::AlreadyRunning
        );
        assert_eq!(
            Exit::from_start_error(&StartError::DataDirectory(std::io::Error::other("x"))),
            Exit::DataDirectory
        );
        assert_eq!(
            Exit::from_start_error(&StartError::Pipe(std::io::Error::other("x"))),
            Exit::StartFailure
        );
        assert_eq!(
            Exit::from_start_error(&StartError::Thread(std::io::Error::other("x"))),
            Exit::StartFailure
        );
    }

    #[test]
    fn client_errors_map_to_their_codes() {
        assert_eq!(
            Exit::from_client_error(&ClientError::NotRunning),
            Exit::NotRunning
        );
        assert_eq!(
            Exit::from_client_error(&ClientError::Timeout),
            Exit::RequestFailed
        );
        assert_eq!(
            Exit::from_client_error(&ClientError::Broker {
                code: ResultCode::InvalidArgument,
                kind: ErrorKind::RangeUnsupported,
                field: None,
                message: "no".into(),
            }),
            Exit::RequestFailed
        );
    }
}
