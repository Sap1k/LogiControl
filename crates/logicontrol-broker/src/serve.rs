// SPDX-License-Identifier: GPL-3.0-or-later

//! `serve`: backend selection, host start, waiting for a shutdown trigger and
//! the ordered shutdown on the main thread.

use crate::cli::{ServeArgs, instance_env_error, resolve_instance};
use crate::datadir;
use crate::exit::Exit;
use crate::signals::{self, SIGNAL, Trigger};
use crate::version;
use logicontrol_common::{CancelToken, Clock, Severity};
use logicontrol_hid::guard::{FORBID_HID_ENV, hardware_access_forbidden};
use logicontrol_hid::testing::{FakeHid, OutputLog};
use logicontrol_ipc::InstanceName;
use logicontrol_protocol::control::DiagnosticEntry;
use logicontrol_service::{HostConfig, HostHandle, HostHid, ShutdownReason, host};
use std::ffi::OsStr;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// Environment variable that enables the experimental soft stop.
pub const SOFT_STOP_ENV: &str = "LOGICONTROL_ENABLE_SOFT_STOP";

/// How often the diagnostic mirror polls the host.
const MIRROR_INTERVAL: Duration = Duration::from_millis(250);

/// The fake backend's output log is cleared this often so that a long-running
/// `--fake-hid` broker does not grow without bound.
const FAKE_LOG_CLEAR_INTERVAL: Duration = Duration::from_secs(10);

/// If the ordered shutdown has not finished after this long, the process
/// exits anyway (exit code 1) instead of lingering hidden.
const SHUTDOWN_WATCHDOG: Duration = Duration::from_secs(20);

/// Printed when real HID is forbidden and `--fake-hid` was not given.
pub fn forbidden_serve_message() -> String {
    format!(
        "error: hardware access is forbidden in this process ({FORBID_HID_ENV} is set), so the \
         broker could never see a wheel. Start it with --fake-hid, or clear {FORBID_HID_ENV}."
    )
}

/// The soft-stop decision and an optional warning about an ignored value.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct SoftStop {
    pub enabled: bool,
    pub warning: Option<String>,
}

/// `--enable-soft-stop` wins; otherwise only an env value of exactly `1`
/// (surrounding spaces ignored) enables it. Unset, empty and `0` leave it off
/// silently; any other value leaves it off with a warning.
pub fn resolve_soft_stop(flag: bool, env: Option<&OsStr>) -> SoftStop {
    if flag {
        return SoftStop {
            enabled: true,
            warning: None,
        };
    }
    let Some(value) = env else {
        return SoftStop {
            enabled: false,
            warning: None,
        };
    };
    let text = value.to_string_lossy();
    match text.trim() {
        "1" => SoftStop {
            enabled: true,
            warning: None,
        },
        "" | "0" => SoftStop {
            enabled: false,
            warning: None,
        },
        other => SoftStop {
            enabled: false,
            warning: Some(format!(
                "{SOFT_STOP_ENV}={other:?} is not 1; the soft stop stays off"
            )),
        },
    }
}

/// Refuses a real-HID broker when hardware access is forbidden.
pub fn check_hardware_guard(fake_hid: bool, forbidden: bool) -> Result<(), Exit> {
    if forbidden && !fake_hid {
        Err(Exit::HardwareForbidden)
    } else {
        Ok(())
    }
}

/// The HID backend handed to the host.
struct Backend {
    hid: HostHid,
    fake_log: Option<OutputLog>,
    description: &'static str,
}

fn fake_backend() -> Backend {
    let fake = FakeHid::synthetic_wheel();
    Backend {
        hid: HostHid {
            enumerator: Arc::new(fake.enumerator.clone()),
            transports: Arc::new(fake.transports.clone()),
            calibration: Arc::new(fake.calibration.clone()),
            input: Arc::new(fake.input.clone()),
            notifications: Arc::new(fake.notifications.clone()),
        },
        fake_log: Some(fake.transports.log()),
        description: "fake HID (synthetic Driving Force GT)",
    }
}

fn windows_backend() -> Backend {
    use logicontrol_hid::win32::{
        Win32HidCalibrationMonitor, Win32HidEnumerator, Win32HidInputReader,
        Win32HidNotificationSource, Win32HidTransportFactory,
    };
    Backend {
        hid: HostHid {
            enumerator: Arc::new(Win32HidEnumerator::new()),
            transports: Arc::new(Win32HidTransportFactory::new()),
            calibration: Arc::new(Win32HidCalibrationMonitor::new()),
            input: Arc::new(Win32HidInputReader::new()),
            notifications: Arc::new(Win32HidNotificationSource::new()),
        },
        fake_log: None,
        description: "Windows HID",
    }
}

/// The one line printed after a successful start.
pub fn start_line(instance: Option<&InstanceName>, data_dir: &Path, backend: &str) -> String {
    format!(
        "{} started: instance {}, data directory {}, backend {backend}.",
        version::product_line(),
        instance.map_or("(production)", InstanceName::as_str),
        data_dir.display()
    )
}

/// Turns the host's newest-first diagnostic snapshots into new entries,
/// oldest first, at or above a minimum severity.
#[derive(Debug)]
pub struct DiagnosticMirror {
    min: Severity,
    last: Option<DiagnosticEntry>,
}

impl DiagnosticMirror {
    pub fn new(min: Severity) -> Self {
        Self { min, last: None }
    }

    /// The entries of `newest_first` not seen in an earlier call.
    pub fn take_new(&mut self, newest_first: &[DiagnosticEntry]) -> Vec<DiagnosticEntry> {
        let end = self
            .last
            .as_ref()
            .and_then(|last| newest_first.iter().position(|entry| entry == last))
            .unwrap_or(newest_first.len());
        if let Some(newest) = newest_first.first() {
            self.last = Some(newest.clone());
        }
        newest_first[..end]
            .iter()
            .rev()
            .filter(|entry| entry.severity >= self.min)
            .cloned()
            .collect()
    }
}

/// One mirrored diagnostic line.
pub fn diagnostic_line(entry: &DiagnosticEntry) -> String {
    format!(
        "{} {} [{}] {}",
        crate::format::timestamp(entry.timestamp),
        crate::format::severity_label(entry.severity),
        entry.area,
        entry.message
    )
}

fn mirror_pass(host: &HostHandle, mirror: &mut DiagnosticMirror) {
    let fresh = mirror.take_new(&host.diagnostics());
    if fresh.is_empty() {
        return;
    }
    let mut stderr = std::io::stderr().lock();
    for entry in fresh {
        let _ = writeln!(stderr, "{}", diagnostic_line(&entry));
    }
}

fn spawn_mirror(
    host: Arc<HostHandle>,
    min: Severity,
    stop: CancelToken,
    fake_log: Option<OutputLog>,
) -> std::io::Result<std::thread::JoinHandle<DiagnosticMirror>> {
    std::thread::Builder::new()
        .name("logicontrol-diagnostic-mirror".into())
        .spawn(move || {
            let mut mirror = DiagnosticMirror::new(min);
            let mut since_clear = Duration::ZERO;
            loop {
                mirror_pass(&host, &mut mirror);
                if stop.wait_timeout(MIRROR_INTERVAL) {
                    return mirror;
                }
                since_clear += MIRROR_INTERVAL;
                if since_clear >= FAKE_LOG_CLEAR_INTERVAL {
                    since_clear = Duration::ZERO;
                    if let Some(log) = &fake_log {
                        log.clear();
                    }
                }
            }
        })
}

/// Debug builds only (never in a release build): with
/// `LOGICONTROL_BROKER_TEST_PANIC=1` a thread panics shortly after start, so
/// the process-level tests can prove that a panic runs the ordered shutdown
/// and exits with code 1.
#[cfg(debug_assertions)]
fn debug_panic_hook_for_tests() {
    if std::env::var_os("LOGICONTROL_BROKER_TEST_PANIC").is_some_and(|v| v == "1") {
        let _ = std::thread::Builder::new()
            .name("test-panic".into())
            .spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                panic!("injected test panic (LOGICONTROL_BROKER_TEST_PANIC)");
            });
    }
}

/// Runs the broker until a shutdown trigger, then shuts it down in order.
pub fn run(args: ServeArgs) -> Exit {
    let instance = match resolve_instance(args.instance.as_ref()) {
        Ok(instance) => instance,
        Err(error) => {
            eprintln!("error: {}", instance_env_error(&error));
            return Exit::Usage;
        }
    };
    let soft_stop = resolve_soft_stop(
        args.enable_soft_stop,
        std::env::var_os(SOFT_STOP_ENV).as_deref(),
    );
    if let Some(warning) = &soft_stop.warning {
        eprintln!("warning: {warning}");
    }
    if let Err(exit) = check_hardware_guard(args.fake_hid, hardware_access_forbidden()) {
        eprintln!("{}", forbidden_serve_message());
        return exit;
    }
    let data_dir =
        match datadir::resolve_and_create(args.data_dir.as_deref(), datadir::local_app_data) {
            Ok(dir) => dir,
            Err(error) => {
                eprintln!("error: the data directory could not be prepared: {error}");
                return Exit::DataDirectory;
            }
        };

    signals::install_panic_hook(Some(data_dir.join("logs")));
    if let Err(error) = signals::install_console_handler() {
        eprintln!("warning: Ctrl+C and console close will not stop the broker cleanly: {error}");
    }
    if let Err(error) = signals::spawn_session_window() {
        eprintln!("warning: logoff and system shutdown may not stop the broker cleanly: {error}");
    }

    let clock: Arc<dyn Clock> = match logicontrol_runtime::QpcClock::new() {
        Ok(clock) => Arc::new(clock),
        Err(error) => {
            eprintln!("error: {error}");
            return Exit::StartFailure;
        }
    };
    let backend = if args.fake_hid {
        fake_backend()
    } else {
        windows_backend()
    };
    let mut config = HostConfig::new(backend.hid, &data_dir, clock);
    config.fake_hid = args.fake_hid;
    config.instance = instance.clone();
    config.soft_stop_enabled = soft_stop.enabled;
    config.build_id = version::build_id().unwrap_or_default().to_owned();

    let host = match host::start(config) {
        Ok(host) => Arc::new(host),
        Err(error) => {
            match (&error, &instance) {
                (host::StartError::AlreadyRunning, Some(instance)) => {
                    eprintln!("error: {error} (instance {instance}).")
                }
                _ => eprintln!("error: {error}."),
            }
            return Exit::from_start_error(&error);
        }
    };
    println!(
        "{}",
        start_line(instance.as_ref(), &data_dir, backend.description)
    );
    if soft_stop.enabled {
        println!(
            "Soft stop is enabled. It is experimental and has not been verified on a physical wheel."
        );
    }
    let _ = std::io::stdout().flush();

    // A control `Shutdown` request arrives on a connection thread; turn it
    // into the same trigger as every other path.
    {
        let waiter = Arc::clone(&host);
        let spawned = std::thread::Builder::new()
            .name("logicontrol-control-shutdown".into())
            .spawn(move || {
                if let ShutdownReason::ControlRequest(reason) = waiter.wait() {
                    SIGNAL.raise(Trigger::ControlRequest(reason));
                }
            });
        if let Err(error) = spawned {
            eprintln!("error: a broker thread could not start: {error}.");
            host.shutdown();
            return Exit::StartFailure;
        }
    }
    let min_severity = if args.verbose {
        Severity::Trace
    } else {
        Severity::Warning
    };
    let mirror_stop = CancelToken::new();
    let mirror = spawn_mirror(
        Arc::clone(&host),
        min_severity,
        mirror_stop.clone(),
        backend.fake_log,
    );

    #[cfg(debug_assertions)]
    debug_panic_hook_for_tests();

    let trigger = SIGNAL.wait();
    if args.verbose || trigger.is_failure() {
        eprintln!("Stopping all force output and shutting down: {trigger}.");
    }
    let _ = std::thread::Builder::new()
        .name("logicontrol-shutdown-watchdog".into())
        .spawn(|| {
            if !SIGNAL.wait_finished(SHUTDOWN_WATCHDOG) {
                eprintln!(
                    "error: the ordered shutdown did not finish within {} s; exiting.",
                    SHUTDOWN_WATCHDOG.as_secs()
                );
                std::process::exit(i32::from(Exit::InternalFailure.code()));
            }
        });

    host.shutdown();

    mirror_stop.cancel();
    let mut last_mirror = match mirror {
        Ok(thread) => thread
            .join()
            .unwrap_or_else(|_| DiagnosticMirror::new(min_severity)),
        Err(_) => DiagnosticMirror::new(min_severity),
    };
    mirror_pass(&host, &mut last_mirror);
    drop(host);
    SIGNAL.mark_finished();
    if SIGNAL.panicked() {
        Exit::InternalFailure
    } else {
        Exit::Ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use time::OffsetDateTime;

    fn os(value: &str) -> OsString {
        OsString::from(value)
    }

    #[test]
    fn soft_stop_flag_wins_over_the_environment() {
        for env in [None, Some(os("0")), Some(os("yes")), Some(os("1"))] {
            let decision = resolve_soft_stop(true, env.as_deref());
            assert!(decision.enabled);
            assert_eq!(decision.warning, None);
        }
    }

    #[test]
    fn soft_stop_environment_needs_exactly_one() {
        assert!(resolve_soft_stop(false, Some(&os("1"))).enabled);
        assert!(resolve_soft_stop(false, Some(&os(" 1 "))).enabled);
        for quiet_off in [None, Some(os("")), Some(os("0"))] {
            assert_eq!(
                resolve_soft_stop(false, quiet_off.as_deref()),
                SoftStop {
                    enabled: false,
                    warning: None
                }
            );
        }
        for noisy_off in ["true", "yes", "2"] {
            let decision = resolve_soft_stop(false, Some(&os(noisy_off)));
            assert!(!decision.enabled);
            assert!(decision.warning.unwrap().contains(SOFT_STOP_ENV));
        }
    }

    #[test]
    fn hardware_guard_refuses_only_real_hid() {
        assert_eq!(
            check_hardware_guard(false, true),
            Err(Exit::HardwareForbidden)
        );
        assert_eq!(check_hardware_guard(true, true), Ok(()));
        assert_eq!(check_hardware_guard(false, false), Ok(()));
        assert_eq!(check_hardware_guard(true, false), Ok(()));
        assert!(forbidden_serve_message().contains(FORBID_HID_ENV));
        assert!(forbidden_serve_message().contains("--fake-hid"));
    }

    #[test]
    fn start_line_names_version_instance_directory_and_backend() {
        let instance = InstanceName::new("t-9").unwrap();
        let line = start_line(Some(&instance), Path::new(r"C:\data"), "fake HID");
        assert!(line.starts_with("LogiControl Broker "));
        assert!(line.contains(version::VERSION));
        assert!(line.contains("instance t-9"));
        assert!(line.contains(r"data directory C:\data"));
        assert!(line.contains("backend fake HID"));
        assert!(start_line(None, Path::new("x"), "b").contains("instance (production)"));
    }

    fn entry(second: i64, severity: Severity, message: &str) -> DiagnosticEntry {
        DiagnosticEntry {
            timestamp: OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(second),
            severity,
            area: "test".into(),
            message: message.into(),
        }
    }

    #[test]
    fn mirror_reports_each_entry_once_oldest_first() {
        let mut mirror = DiagnosticMirror::new(Severity::Trace);
        let a = entry(1, Severity::Info, "a");
        let b = entry(2, Severity::Warning, "b");
        let c = entry(3, Severity::Error, "c");
        assert_eq!(
            mirror.take_new(&[b.clone(), a.clone()]),
            vec![a.clone(), b.clone()]
        );
        assert_eq!(mirror.take_new(&[b.clone(), a.clone()]), vec![]);
        assert_eq!(
            mirror.take_new(&[c.clone(), b.clone(), a.clone()]),
            vec![c.clone()]
        );
        assert_eq!(mirror.take_new(&[]), vec![]);
    }

    #[test]
    fn mirror_filters_by_severity_and_survives_buffer_wraparound() {
        let mut mirror = DiagnosticMirror::new(Severity::Warning);
        let a = entry(1, Severity::Info, "a");
        let b = entry(2, Severity::Warning, "b");
        assert_eq!(mirror.take_new(&[b.clone(), a.clone()]), vec![b.clone()]);
        // The last seen entry fell out of the bounded buffer: everything is new.
        let c = entry(3, Severity::Error, "c");
        let d = entry(4, Severity::Trace, "d");
        assert_eq!(mirror.take_new(&[d, c.clone()]), vec![c]);
    }

    #[test]
    fn diagnostic_lines_are_readable() {
        let line = diagnostic_line(&entry(0, Severity::Warning, "hello"));
        assert_eq!(line, "1970-01-01T00:00:00Z warning [test] hello");
    }
}
