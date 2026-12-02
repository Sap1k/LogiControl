// SPDX-License-Identifier: GPL-3.0-or-later

//! Starting, watching and stopping the broker process.
//!
//! The procedures ([`launch`], [`stop`]) are written against the small
//! [`BrokerSystem`] / [`BrokerChild`] traits, so the decisions (attach to a
//! running broker, exit code 3 means "already running", launch-failure
//! details, never kill a broker we did not start) are tested with fakes. The
//! Windows implementation ([`RealSystem`]) spawns the process hidden, drains
//! its stderr into a bounded buffer and waits on the process handle.
//!
//! Broker command line (contract with `logicontrol-broker`):
//! `serve [--fake-hid] [--enable-soft-stop] [--instance <name>]`; exit code 3
//! when another broker already runs.

use std::ffi::OsString;
use std::io::{self, Read};
use std::os::windows::io::{AsHandle, AsRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use logicontrol_client::{ClientError, ControlApi};
use logicontrol_ipc::InstanceName;
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CREATE_NO_WINDOW, WaitForSingleObject};

use crate::state::LaunchFailure;
use crate::strings;

/// Environment variable that names the broker executable explicitly.
pub const BROKER_PATH_ENV: &str = "LOGICONTROL_BROKER_PATH";
/// Packaged broker name, next to `LogiControl.exe`.
pub const PACKAGED_BROKER: &str = "LogiControl.Broker.exe";
/// Cargo's name for the broker binary.
pub const CARGO_BROKER: &str = "logicontrol-broker.exe";
/// Broker exit code: another broker is already running.
pub const EXIT_ALREADY_RUNNING: i64 = 3;
/// How long a launch may take until the control pipe appears.
pub const LAUNCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Poll interval while waiting for the pipe (also the process-exit wait).
pub const LAUNCH_POLL: Duration = Duration::from_millis(50);
/// How long a stopping broker gets to exit after `Shutdown`.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// Most stderr bytes kept from a broker we started (the newest are kept).
pub const STDERR_LIMIT: usize = 8 * 1024;

/// Candidate broker paths in lookup order: the environment override alone
/// when set, otherwise the packaged then the cargo name next to the UI.
pub fn broker_candidates(env_override: Option<OsString>, exe_dir: &Path) -> Vec<PathBuf> {
    match env_override.filter(|v| !v.is_empty()) {
        Some(path) => vec![PathBuf::from(path)],
        None => vec![exe_dir.join(PACKAGED_BROKER), exe_dir.join(CARGO_BROKER)],
    }
}

/// The broker's arguments.
pub fn broker_args(fake_hid: bool, soft_stop: bool, instance: Option<&str>) -> Vec<OsString> {
    let mut args = vec![OsString::from("serve")];
    if fake_hid {
        args.push("--fake-hid".into());
    }
    if soft_stop {
        args.push("--enable-soft-stop".into());
    }
    if let Some(instance) = instance {
        args.push("--instance".into());
        args.push(instance.into());
    }
    args
}

/// A started broker process.
pub trait BrokerChild: Send + Sync {
    /// Waits up to `timeout` for the process to exit; its exit code if it did.
    fn wait_timeout(&self, timeout: Duration) -> io::Result<Option<i64>>;
    /// Ends the process forcibly.
    fn kill(&self) -> io::Result<()>;
    /// The newest captured stderr text (at most [`STDERR_LIMIT`] bytes).
    fn stderr_tail(&self) -> String;
}

/// What the procedures need from the system.
pub trait BrokerSystem: Send + Sync {
    fn exists(&self, path: &Path) -> bool;
    /// Whether the broker's control pipe exists (a broker is running).
    fn pipe_exists(&self) -> bool;
    fn spawn(&self, exe: &Path, args: &[OsString]) -> io::Result<Arc<dyn BrokerChild>>;
    /// Sends the control `Shutdown`.
    fn shutdown(&self) -> Result<(), ClientError>;
    fn sleep(&self, duration: Duration);
}

/// How a launch ended.
pub enum LaunchOutcome {
    /// A broker was already running; nothing was started.
    Attached,
    /// We started the broker and its pipe is up.
    Started(Arc<dyn BrokerChild>),
    Failed(LaunchFailure),
}

/// Launches the broker (or attaches to a running one). Blocking: call it on
/// a worker thread. `candidates` from [`broker_candidates`].
pub fn launch(
    system: &dyn BrokerSystem,
    candidates: &[PathBuf],
    args: &[OsString],
    timeout: Duration,
) -> LaunchOutcome {
    if system.pipe_exists() {
        return LaunchOutcome::Attached;
    }
    let Some(exe) = candidates.iter().find(|p| system.exists(p)) else {
        let searched: Vec<String> = candidates.iter().map(|p| p.display().to_string()).collect();
        return LaunchOutcome::Failed(LaunchFailure {
            executable_path: searched.first().cloned().unwrap_or_default(),
            exit_code: None,
            error: strings::broker_not_found(&searched),
        });
    };
    let failure = |exit_code, error| {
        LaunchOutcome::Failed(LaunchFailure {
            executable_path: exe.display().to_string(),
            exit_code,
            error,
        })
    };
    let child = match system.spawn(exe, args) {
        Ok(child) => child,
        Err(error) => return failure(None, strings::broker_spawn_failed(&error.to_string())),
    };
    let polls = (timeout.as_millis() / LAUNCH_POLL.as_millis().max(1)).max(1);
    for _ in 0..polls {
        match child.wait_timeout(LAUNCH_POLL) {
            Ok(Some(code)) => {
                // Lost a race with another launcher: use the running broker.
                if code == EXIT_ALREADY_RUNNING && system.pipe_exists() {
                    return LaunchOutcome::Attached;
                }
                return failure(
                    Some(code),
                    strings::broker_exited_early(&child.stderr_tail()),
                );
            }
            Ok(None) => {}
            Err(error) => return failure(None, strings::broker_spawn_failed(&error.to_string())),
        }
        if system.pipe_exists() {
            return LaunchOutcome::Started(child);
        }
    }
    // Ours and not working: end it so it does not linger half-started.
    let _ = child.kill();
    let code = child.wait_timeout(STOP_TIMEOUT).ok().flatten();
    failure(
        code,
        strings::broker_no_pipe(timeout.as_secs(), &child.stderr_tail()),
    )
}

/// How a stop ended.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum StopOutcome {
    /// The broker exited (exit code when it was ours).
    Exited(Option<i64>),
    /// Ours, ignored Shutdown past the timeout, and was ended forcibly.
    Forced,
    /// Shutdown failed or an external broker kept running; never killed.
    Failed(String),
}

/// Asks the broker to shut down and waits (bounded) for it to go. Only a
/// broker we started (`child`) is ever killed, and only after the timeout.
pub fn stop(
    system: &dyn BrokerSystem,
    child: Option<&Arc<dyn BrokerChild>>,
    timeout: Duration,
) -> StopOutcome {
    let shutdown = system.shutdown();
    let shutdown_error = match shutdown {
        // The broker may close the pipe while answering.
        Ok(()) | Err(ClientError::Disconnected) | Err(ClientError::NotRunning) => None,
        Err(error) => Some(error),
    };
    match child {
        Some(child) => match child.wait_timeout(timeout) {
            Ok(Some(code)) => StopOutcome::Exited(Some(code)),
            _ => {
                if child.kill().is_ok() {
                    StopOutcome::Forced
                } else {
                    StopOutcome::Failed(strings::BROKER_STOP_TIMEOUT.to_owned())
                }
            }
        },
        None => {
            if let Some(error) = shutdown_error {
                return StopOutcome::Failed(strings::client_error(&error).to_owned());
            }
            let polls = (timeout.as_millis() / 100).max(1);
            for _ in 0..polls {
                if !system.pipe_exists() {
                    return StopOutcome::Exited(None);
                }
                system.sleep(Duration::from_millis(100));
            }
            if system.pipe_exists() {
                StopOutcome::Failed(strings::BROKER_STOP_TIMEOUT.to_owned())
            } else {
                StopOutcome::Exited(None)
            }
        }
    }
}

// ============================================================================
// Windows implementation
// ============================================================================

/// The real system: files, the named pipe, processes.
pub struct RealSystem {
    /// IPC instance (`None` = production pipe names).
    pub instance: Option<String>,
}

impl BrokerSystem for RealSystem {
    fn exists(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn pipe_exists(&self) -> bool {
        let Ok(instance) = self.instance.as_deref().map(InstanceName::new).transpose() else {
            return false;
        };
        logicontrol_client::control_pipe_exists(instance.as_ref()).unwrap_or(false)
    }

    fn spawn(&self, exe: &Path, args: &[OsString]) -> io::Result<Arc<dyn BrokerChild>> {
        let mut child = Command::new(exe)
            .args(args)
            .current_dir(exe.parent().unwrap_or(Path::new(".")))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn()?;
        let stderr = Arc::new(Mutex::new(Tail::default()));
        if let Some(mut pipe) = child.stderr.take() {
            let sink = Arc::clone(&stderr);
            // Drains stderr for the broker's whole life so it never blocks
            // on a full pipe; only the newest STDERR_LIMIT bytes are kept.
            std::thread::Builder::new()
                .name("logicontrol-ui-broker-stderr".into())
                .spawn(move || {
                    let mut buffer = [0u8; 1024];
                    while let Ok(n) = pipe.read(&mut buffer) {
                        if n == 0 {
                            break;
                        }
                        sink.lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(&buffer[..n]);
                    }
                })?;
        }
        let handle = child.as_handle().try_clone_to_owned()?;
        Ok(Arc::new(RealChild {
            child: Mutex::new(child),
            handle,
            stderr,
        }))
    }

    fn shutdown(&self) -> Result<(), ClientError> {
        let mut client = crate::connection::disconnected(self.instance.as_deref())?;
        client.set_request_deadline(Duration::from_secs(2));
        client.shutdown("control panel")
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// The newest bytes of a stream, bounded.
#[derive(Default)]
struct Tail(Vec<u8>);

impl Tail {
    fn push(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
        if self.0.len() > STDERR_LIMIT {
            let excess = self.0.len() - STDERR_LIMIT;
            self.0.drain(..excess);
        }
    }
}

struct RealChild {
    child: Mutex<Child>,
    /// A duplicate of the process handle, waited on without the lock.
    handle: OwnedHandle,
    stderr: Arc<Mutex<Tail>>,
}

impl BrokerChild for RealChild {
    fn wait_timeout(&self, timeout: Duration) -> io::Result<Option<i64>> {
        let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
        // SAFETY: `self.handle` is an owned, valid process handle for the
        // lifetime of `self`; waiting does not transfer ownership.
        let result = unsafe { WaitForSingleObject(HANDLE(self.handle.as_raw_handle()), millis) };
        if result != WAIT_OBJECT_0 {
            return Ok(None);
        }
        let status = self
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_wait()?;
        Ok(status.map(|s| s.code().map_or(-1, i64::from)))
    }

    fn kill(&self) -> io::Result<()> {
        self.child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .kill()
    }

    fn stderr_tail(&self) -> String {
        let tail = self.stderr.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&tail.0).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// A scripted child: answers `wait_timeout` from a queue (then "running").
    #[derive(Default)]
    struct FakeChild {
        waits: Mutex<VecDeque<Option<i64>>>,
        killed: AtomicBool,
        stderr: String,
    }

    impl BrokerChild for FakeChild {
        fn wait_timeout(&self, _: Duration) -> io::Result<Option<i64>> {
            if self.killed.load(Ordering::SeqCst) {
                return Ok(Some(1));
            }
            Ok(self.waits.lock().unwrap().pop_front().flatten())
        }
        fn kill(&self) -> io::Result<()> {
            self.killed.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn stderr_tail(&self) -> String {
            self.stderr.clone()
        }
    }

    #[derive(Default)]
    struct FakeSystem {
        files: Vec<PathBuf>,
        /// `pipe_exists` answers, in order; then the last one repeats.
        pipe: Mutex<VecDeque<bool>>,
        child: Option<Arc<FakeChild>>,
        spawned: Mutex<Vec<(PathBuf, Vec<OsString>)>>,
        shutdowns: AtomicUsize,
        shutdown_result: Option<ClientError>,
    }

    impl FakeSystem {
        fn pipe(self, answers: &[bool]) -> Self {
            *self.pipe.lock().unwrap() = answers.iter().copied().collect();
            self
        }
    }

    impl BrokerSystem for FakeSystem {
        fn exists(&self, path: &Path) -> bool {
            self.files.iter().any(|f| f == path)
        }
        fn pipe_exists(&self) -> bool {
            let mut pipe = self.pipe.lock().unwrap();
            if pipe.len() > 1 {
                pipe.pop_front().unwrap_or(false)
            } else {
                pipe.front().copied().unwrap_or(false)
            }
        }
        fn spawn(&self, exe: &Path, args: &[OsString]) -> io::Result<Arc<dyn BrokerChild>> {
            self.spawned
                .lock()
                .unwrap()
                .push((exe.to_owned(), args.to_vec()));
            match &self.child {
                Some(child) => Ok(child.clone() as Arc<dyn BrokerChild>),
                None => Err(io::Error::other("access denied")),
            }
        }
        fn shutdown(&self) -> Result<(), ClientError> {
            self.shutdowns.fetch_add(1, Ordering::SeqCst);
            self.shutdown_result.clone().map_or(Ok(()), Err)
        }
        fn sleep(&self, _: Duration) {}
    }

    fn dir() -> PathBuf {
        PathBuf::from(r"C:\LogiControl")
    }

    #[test]
    fn discovery_order_is_env_then_packaged_then_cargo() {
        assert_eq!(
            broker_candidates(Some(r"D:\x\b.exe".into()), &dir()),
            vec![PathBuf::from(r"D:\x\b.exe")]
        );
        assert_eq!(
            broker_candidates(Some("".into()), &dir()),
            vec![dir().join(PACKAGED_BROKER), dir().join(CARGO_BROKER)]
        );
        assert_eq!(
            broker_candidates(None, &dir()),
            vec![dir().join(PACKAGED_BROKER), dir().join(CARGO_BROKER)]
        );
    }

    #[test]
    fn args_follow_the_broker_contract() {
        assert_eq!(
            broker_args(false, false, None),
            vec![OsString::from("serve")]
        );
        assert_eq!(
            broker_args(true, true, Some("t1")),
            [
                "serve",
                "--fake-hid",
                "--enable-soft-stop",
                "--instance",
                "t1"
            ]
            .map(OsString::from)
            .to_vec()
        );
    }

    #[test]
    fn running_broker_is_attached_without_spawning() {
        let system = FakeSystem {
            files: vec![dir().join(CARGO_BROKER)],
            ..FakeSystem::default()
        }
        .pipe(&[true]);
        let candidates = broker_candidates(None, &dir());
        assert!(matches!(
            launch(&system, &candidates, &[], LAUNCH_TIMEOUT),
            LaunchOutcome::Attached
        ));
        assert!(system.spawned.lock().unwrap().is_empty());
    }

    #[test]
    fn first_existing_candidate_is_started_and_reported_when_pipe_appears() {
        let child = Arc::new(FakeChild::default());
        let system = FakeSystem {
            files: vec![dir().join(CARGO_BROKER)],
            child: Some(child),
            ..FakeSystem::default()
        }
        .pipe(&[false, false, false, true]);
        let candidates = broker_candidates(None, &dir());
        let outcome = launch(
            &system,
            &candidates,
            &broker_args(false, false, None),
            LAUNCH_TIMEOUT,
        );
        assert!(matches!(outcome, LaunchOutcome::Started(_)));
        assert_eq!(
            system.spawned.lock().unwrap()[0].0,
            dir().join(CARGO_BROKER)
        );
    }

    #[test]
    fn missing_executable_lists_where_it_looked() {
        let system = FakeSystem::default().pipe(&[false]);
        let candidates = broker_candidates(None, &dir());
        let LaunchOutcome::Failed(failure) = launch(&system, &candidates, &[], LAUNCH_TIMEOUT)
        else {
            panic!("expected a failure");
        };
        assert_eq!(failure.exit_code, None);
        assert!(failure.error.contains(PACKAGED_BROKER));
        assert!(failure.error.contains(CARGO_BROKER));
    }

    #[test]
    fn early_exit_reports_code_and_stderr() {
        let child = Arc::new(FakeChild {
            waits: Mutex::new(VecDeque::from([None, Some(1)])),
            stderr: "error: cannot open the profile store".into(),
            ..FakeChild::default()
        });
        let system = FakeSystem {
            files: vec![dir().join(PACKAGED_BROKER)],
            child: Some(child),
            ..FakeSystem::default()
        }
        .pipe(&[false]);
        let LaunchOutcome::Failed(failure) = launch(
            &system,
            &broker_candidates(None, &dir()),
            &[],
            LAUNCH_TIMEOUT,
        ) else {
            panic!("expected a failure");
        };
        assert_eq!(failure.exit_code, Some(1));
        assert_eq!(
            failure.executable_path,
            dir().join(PACKAGED_BROKER).display().to_string()
        );
        assert!(failure.error.contains("cannot open the profile store"));
    }

    #[test]
    fn exit_code_3_attaches_to_the_broker_that_won() {
        let child = Arc::new(FakeChild {
            waits: Mutex::new(VecDeque::from([Some(EXIT_ALREADY_RUNNING)])),
            ..FakeChild::default()
        });
        let system = FakeSystem {
            files: vec![dir().join(CARGO_BROKER)],
            child: Some(child),
            ..FakeSystem::default()
        }
        .pipe(&[false, true]);
        assert!(matches!(
            launch(
                &system,
                &broker_candidates(None, &dir()),
                &[],
                LAUNCH_TIMEOUT
            ),
            LaunchOutcome::Attached
        ));
    }

    #[test]
    fn pipe_that_never_appears_kills_our_process_and_fails() {
        let child = Arc::new(FakeChild::default());
        let system = FakeSystem {
            files: vec![dir().join(CARGO_BROKER)],
            child: Some(child.clone()),
            ..FakeSystem::default()
        }
        .pipe(&[false]);
        let LaunchOutcome::Failed(failure) = launch(
            &system,
            &broker_candidates(None, &dir()),
            &[],
            Duration::from_millis(200),
        ) else {
            panic!("expected a failure");
        };
        assert!(child.killed.load(Ordering::SeqCst));
        assert!(failure.error.contains("ended it"));
    }

    #[test]
    fn spawn_error_is_reported() {
        let system = FakeSystem {
            files: vec![dir().join(CARGO_BROKER)],
            ..FakeSystem::default()
        }
        .pipe(&[false]);
        let LaunchOutcome::Failed(failure) = launch(
            &system,
            &broker_candidates(None, &dir()),
            &[],
            LAUNCH_TIMEOUT,
        ) else {
            panic!("expected a failure");
        };
        assert!(failure.error.contains("access denied"));
    }

    #[test]
    fn stopping_our_broker_waits_then_forces_only_after_timeout() {
        let polite = Arc::new(FakeChild {
            waits: Mutex::new(VecDeque::from([Some(0)])),
            ..FakeChild::default()
        });
        let system = FakeSystem::default();
        let child: Arc<dyn BrokerChild> = polite.clone();
        assert_eq!(
            stop(&system, Some(&child), STOP_TIMEOUT),
            StopOutcome::Exited(Some(0))
        );
        assert!(!polite.killed.load(Ordering::SeqCst));
        assert_eq!(system.shutdowns.load(Ordering::SeqCst), 1);

        let stubborn = Arc::new(FakeChild::default());
        let child: Arc<dyn BrokerChild> = stubborn.clone();
        assert_eq!(
            stop(&system, Some(&child), STOP_TIMEOUT),
            StopOutcome::Forced
        );
        assert!(stubborn.killed.load(Ordering::SeqCst));
    }

    #[test]
    fn external_broker_is_never_killed() {
        let system = FakeSystem::default().pipe(&[true]);
        assert!(matches!(
            stop(&system, None, Duration::from_millis(300)),
            StopOutcome::Failed(_)
        ));
        let system = FakeSystem::default().pipe(&[true, false]);
        assert_eq!(stop(&system, None, STOP_TIMEOUT), StopOutcome::Exited(None));
        let system = FakeSystem {
            shutdown_result: Some(ClientError::Timeout),
            ..FakeSystem::default()
        }
        .pipe(&[true]);
        assert!(matches!(
            stop(&system, None, STOP_TIMEOUT),
            StopOutcome::Failed(_)
        ));
    }

    #[test]
    fn stderr_tail_is_bounded() {
        let mut tail = Tail::default();
        tail.push(&vec![b'a'; STDERR_LIMIT]);
        tail.push(b"END");
        assert_eq!(tail.0.len(), STDERR_LIMIT);
        assert!(tail.0.ends_with(b"END"));
    }
}
