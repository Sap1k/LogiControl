// SPDX-License-Identifier: GPL-3.0-or-later

//! Process-level tests: the built `logicontrol-broker` binary as a child process.
//!
//! Every `serve` here runs with `--fake-hid`, a unique `--instance`, a temp
//! `--data-dir` and `LOGICONTROL_FORBID_HID=1`. No test uses the production
//! pipes or the real `%LOCALAPPDATA%\LogiControl`, and `list` only runs under
//! the hardware guard. Children are killed when a test fails (see [`Child`]).

use logicontrol_client::{ControlApi, PipeControlClient};
use logicontrol_ipc::InstanceName;
use std::io::{BufRead, BufReader, Read};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_logicontrol-broker");
/// Generous: parallel tests and a loaded machine.
const WAIT: Duration = Duration::from_secs(30);
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

fn unique_instance() -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!(
        "brk-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        nanos % 1_000_000
    )
}

/// A command for the binary with a controlled environment.
fn broker_command() -> Command {
    let mut command = Command::new(BIN);
    command
        .env("LOGICONTROL_FORBID_HID", "1")
        .env_remove("LOGICONTROL_IPC_INSTANCE")
        .env_remove("LOGICONTROL_ENABLE_SOFT_STOP")
        .env_remove("LOGICONTROL_BROKER_TEST_PANIC")
        .stdin(Stdio::null());
    command
}

/// Runs a short-lived command to completion.
fn run(args: &[&str]) -> Output {
    run_with(broker_command(), args)
}

fn run_with(mut command: Command, args: &[&str]) -> Output {
    let mut child = Child::spawn(
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    );
    let status = child
        .wait(WAIT)
        .unwrap_or_else(|| panic!("{args:?} did not exit in time"));
    let (stdout, stderr) = child.take_output();
    Output {
        status,
        stdout: stdout.into_bytes(),
        stderr: stderr.into_bytes(),
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn code(output: &Output) -> i32 {
    output.status.code().unwrap_or(-1)
}

/// A child process that is killed on drop, with stdout/stderr collected by
/// reader threads.
struct Child {
    child: std::process::Child,
    stdout: Arc<Mutex<String>>,
    stderr: Arc<Mutex<String>>,
    readers: Vec<std::thread::JoinHandle<()>>,
}

impl Child {
    fn spawn(command: &mut Command) -> Self {
        let mut child = command.spawn().expect("spawn the broker binary");
        let stdout = Arc::new(Mutex::new(String::new()));
        let stderr = Arc::new(Mutex::new(String::new()));
        let mut readers = Vec::new();
        if let Some(pipe) = child.stdout.take() {
            readers.push(collect(pipe, Arc::clone(&stdout)));
        }
        if let Some(pipe) = child.stderr.take() {
            readers.push(collect(pipe, Arc::clone(&stderr)));
        }
        Self {
            child,
            stdout,
            stderr,
            readers,
        }
    }

    fn id(&self) -> u32 {
        self.child.id()
    }

    fn wait(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Output so far (complete after exit, once the readers finished).
    fn take_output(&mut self) -> (String, String) {
        for reader in self.readers.drain(..) {
            let _ = reader.join();
        }
        (
            self.stdout.lock().unwrap().clone(),
            self.stderr.lock().unwrap().clone(),
        )
    }

    fn stdout_so_far(&self) -> String {
        self.stdout.lock().unwrap().clone()
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if self.is_running() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

fn collect(
    pipe: impl Read + Send + 'static,
    into: Arc<Mutex<String>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let reader = BufReader::new(pipe);
        for line in reader.lines() {
            let Ok(line) = line else { return };
            let mut text = into.lock().unwrap();
            text.push_str(&line);
            text.push('\n');
        }
    })
}

/// A running `serve --fake-hid` broker in its own process group.
struct Broker {
    child: Child,
    instance: String,
    data_dir: PathBuf,
    _temp: tempfile::TempDir,
}

impl Broker {
    fn start() -> Self {
        Self::start_with(|_| {})
    }

    fn start_with(configure: impl FnOnce(&mut Command)) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let data_dir = temp.path().join("data");
        let instance = unique_instance();
        let mut command = broker_command();
        command
            .args(["serve", "--fake-hid", "--instance", &instance, "--data-dir"])
            .arg(&data_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NEW_PROCESS_GROUP);
        configure(&mut command);
        let child = Child::spawn(&mut command);
        Self {
            child,
            instance,
            data_dir,
            _temp: temp,
        }
    }

    /// Waits until a control client sees the synthetic wheel ready.
    fn wait_ready(&mut self) {
        let deadline = Instant::now() + WAIT;
        loop {
            assert!(
                self.child.is_running(),
                "the broker exited early: {:?}",
                self.child.take_output()
            );
            if let Ok(mut client) =
                PipeControlClient::connect(Some(&InstanceName::new(&self.instance).unwrap()))
                && let Ok(Some(overview)) = client.overview(None)
                && overview.device_ready
                && overview
                    .wheels
                    .first()
                    .is_some_and(|w| w.is_ready && w.vendor_id == 0x046D)
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the synthetic wheel never became ready"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Runs a client command against this broker.
    fn client(&self, args: &[&str]) -> Output {
        let mut all: Vec<&str> = args.to_vec();
        all.extend(["--instance", &self.instance]);
        run(&all)
    }

    fn client_json(&self, args: &[&str]) -> serde_json::Value {
        let mut all: Vec<&str> = args.to_vec();
        all.push("--json");
        let output = self.client(&all);
        assert_eq!(code(&output), 0, "{args:?}: {}", text(&output.stderr));
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|e| panic!("{args:?}: {e}: {}", text(&output.stdout)))
    }

    fn expect_exit(&mut self, expected: i32) -> (String, String) {
        let status = self
            .child
            .wait(WAIT)
            .unwrap_or_else(|| panic!("the broker did not exit: {}", self.child.stdout_so_far()));
        let output = self.child.take_output();
        assert_eq!(status.code(), Some(expected), "output: {output:?}");
        output
    }
}

fn assert_ok_text(output: &Output, args: &[&str]) -> String {
    assert_eq!(code(output), 0, "{args:?}: {}", text(&output.stderr));
    let stdout = text(&output.stdout);
    assert!(!stdout.trim().is_empty(), "{args:?} printed nothing");
    assert!(
        serde_json::from_str::<serde_json::Value>(&stdout).is_err(),
        "{args:?}: text output looks like JSON"
    );
    stdout
}

fn file_contains(path: &Path, needle: &str) -> bool {
    std::fs::read_to_string(path).is_ok_and(|text| text.contains(needle))
}

#[test]
fn serve_and_every_client_command() {
    let mut broker = Broker::start();
    broker.wait_ready();
    assert!(
        broker.child.stdout_so_far().contains(&format!(
            "started: instance {}, data directory",
            broker.instance
        )),
        "start line: {}",
        broker.child.stdout_so_far()
    );

    // status / devices
    let status = assert_ok_text(&broker.client(&["status"]), &["status"]);
    assert!(
        status.contains("Driving Force GT, attached and ready"),
        "{status}"
    );
    let overview = broker.client_json(&["status"]);
    assert_eq!(overview["deviceReady"], true);
    let devices_text = assert_ok_text(&broker.client(&["devices"]), &["devices"]);
    assert!(devices_text.starts_with("DEVICE  MODEL"), "{devices_text}");
    assert!(
        devices_text.contains("C29A  1326  attached  yes    yes"),
        "{devices_text}"
    );
    let devices = broker.client_json(&["devices"]);
    let wheel = &devices[0];
    assert_eq!(wheel["model"], "drivingForceGt");
    let device_id = wheel["deviceId"].as_u64().unwrap().to_string();
    let configuration = wheel["configurationId"].as_str().unwrap().to_owned();

    // select
    let output = broker.client(&["select", &device_id]);
    assert_eq!(
        assert_ok_text(&output, &["select"]),
        format!("Selected wheel {device_id} (Driving Force GT).\n")
    );
    let selected = broker.client_json(&["select", "auto"]);
    assert_eq!(selected["isAutomaticSelection"], true);

    // profiles
    let profiles = assert_ok_text(&broker.client(&["profiles", &configuration]), &["profiles"]);
    assert!(profiles.contains("No game profiles."), "{profiles}");
    let set = broker.client_json(&["profiles", &configuration]);
    assert_eq!(set["wheelConfigurationId"], configuration.as_str());
    let unknown = broker.client(&["profiles", "00000000-0000-0000-0000-000000000001"]);
    assert_eq!(
        code(&unknown),
        8,
        "unknown wheel: {}",
        text(&unknown.stderr)
    );
    assert!(text(&unknown.stderr).starts_with("error: "));

    // settings
    let settings = assert_ok_text(&broker.client(&["settings"]), &["settings"]);
    assert!(settings.contains("900 degrees"), "{settings}");
    let changed = broker.client_json(&["settings", "--range", "540", "--master", "8000"]);
    assert_eq!(changed["rangeDegrees"], 540);
    assert_eq!(changed["masterGain"], 8000);
    let now = broker.client_json(&["settings"]);
    assert_eq!(now["rangeDegrees"], 540);
    let bad = broker.client(&["settings", "--master", "10001"]);
    assert_eq!(code(&bad), 2);

    // telemetry / diagnostics / info
    assert_ok_text(&broker.client(&["telemetry"]), &["telemetry"]);
    assert!(broker.client_json(&["telemetry"])["ticks"].is_u64());
    let diagnostics = assert_ok_text(
        &broker.client(&["diagnostics", "--events", "5"]),
        &["diagnostics"],
    );
    assert!(
        diagnostics.contains("diagnostic events, newest first"),
        "{diagnostics}"
    );
    let page = broker.client_json(&["diagnostics", "--min-severity", "info"]);
    assert!(page["entries"].as_array().is_some_and(|e| !e.is_empty()));
    let info_text = assert_ok_text(&broker.client(&["info"]), &["info"]);
    assert!(
        info_text.contains("fake (synthetic Driving Force GT)"),
        "{info_text}"
    );
    let info = broker.client_json(&["info"]);
    assert_eq!(info["fakeHid"], true);
    assert_eq!(info["pid"], broker.child.id());

    // Emergency Stop
    let output = broker.client(&["emergency-stop"]);
    assert!(assert_ok_text(&output, &["emergency-stop"]).contains("latched"));
    assert_eq!(
        broker.client_json(&["status"])["emergencyStopLatched"],
        true
    );
    let refused = broker.client(&["reset-emergency-stop"]);
    assert_eq!(code(&refused), 2);
    assert!(text(&refused.stderr).contains("--confirm"));
    assert_eq!(
        broker.client_json(&["status"])["emergencyStopLatched"],
        true
    );
    let reset = broker.client_json(&["reset-emergency-stop", "--confirm"]);
    assert_eq!(reset["emergencyStopLatched"], false);
    assert_eq!(
        broker.client_json(&["status"])["emergencyStopLatched"],
        false
    );

    // A second broker on the same instance exits 3 quickly; the first keeps working.
    let started = Instant::now();
    let second = run(&[
        "serve",
        "--fake-hid",
        "--instance",
        &broker.instance,
        "--data-dir",
        broker.data_dir.to_str().unwrap(),
    ]);
    assert_eq!(code(&second), 3, "{}", text(&second.stderr));
    assert!(started.elapsed() < Duration::from_secs(10));
    let stderr = text(&second.stderr);
    assert_eq!(stderr.lines().count(), 1, "one line: {stderr}");
    assert!(stderr.contains("already running"), "{stderr}");
    assert_eq!(broker.client_json(&["status"])["deviceReady"], true);

    // shutdown: serve exits 0 and leaves its files behind.
    let output = broker.client(&["shutdown", "--reason", "process test"]);
    assert!(assert_ok_text(&output, &["shutdown"]).contains("accepted the shutdown request"));
    broker.expect_exit(0);
    assert!(broker.data_dir.join("profiles.v2.json").is_file());
    let log = broker.data_dir.join("logs").join("broker.log");
    assert!(log.is_file());
    assert!(
        file_contains(&log, "broker stopped"),
        "ordered shutdown ran to the end"
    );
    assert!(!broker.data_dir.join("logs").join("panic.log").exists());
}

#[test]
fn ctrl_break_shuts_down_cleanly() {
    use windows::Win32::System::Console::{
        CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent, GetConsoleWindow,
    };
    let mut broker = Broker::start();
    broker.wait_ready();
    // SAFETY: plain Win32 calls with value arguments. The event goes only to
    // the child's own process group (created with CREATE_NEW_PROCESS_GROUP),
    // never to this test process's group.
    let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, broker.child.id()) };
    if let Err(error) = sent {
        // SAFETY: no arguments; only reports whether this process has a console window.
        let has_console = unsafe { !GetConsoleWindow().is_invalid() };
        assert!(
            !has_console,
            "GenerateConsoleCtrlEvent failed although a console exists: {error}"
        );
        eprintln!(
            "skipped: this test process has no console to deliver Ctrl+Break through ({error}); \
             the handler logic is covered by the signals unit tests"
        );
        return;
    }
    let (_, stderr) = broker.expect_exit(0);
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(file_contains(
        &broker.data_dir.join("logs").join("broker.log"),
        "broker stopped"
    ));
}

#[test]
fn window_close_shuts_down_cleanly() {
    // `taskkill` without /F posts WM_CLOSE to the process's top-level windows:
    // the broker's hidden session window turns it into an ordered shutdown.
    let mut broker = Broker::start();
    broker.wait_ready();
    let output = Command::new("taskkill")
        .args(["/PID", &broker.child.id().to_string()])
        .output()
        .expect("run taskkill");
    assert!(
        output.status.success(),
        "taskkill: {}",
        text(&output.stderr)
    );
    broker.expect_exit(0);
    assert!(file_contains(
        &broker.data_dir.join("logs").join("broker.log"),
        "broker stopped"
    ));
}

#[test]
fn a_panic_runs_the_ordered_shutdown_and_exits_1() {
    if !cfg!(debug_assertions) {
        eprintln!("skipped: the panic injection hook exists only in debug builds");
        return;
    }
    let mut broker = Broker::start_with(|command| {
        command.env("LOGICONTROL_BROKER_TEST_PANIC", "1");
    });
    let (_, stderr) = broker.expect_exit(1);
    assert!(
        stderr.contains("panicked in thread 'test-panic'"),
        "{stderr}"
    );
    assert!(stderr.contains("Stopping all force output"), "{stderr}");
    let logs = broker.data_dir.join("logs");
    assert!(file_contains(
        &logs.join("panic.log"),
        "injected test panic"
    ));
    assert!(file_contains(&logs.join("broker.log"), "broker stopped"));
}

#[test]
fn client_commands_without_a_broker_print_the_hint() {
    let instance = unique_instance();
    for args in [
        vec!["status"],
        vec!["devices", "--json"],
        vec!["settings", "--master", "5000"],
        vec!["shutdown"],
        vec!["emergency-stop"],
    ] {
        let mut all = args.clone();
        all.extend(["--instance", &instance]);
        let output = run(&all);
        assert_eq!(code(&output), 7, "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let stderr = text(&output.stderr);
        assert!(stderr.contains("not running"), "{args:?}: {stderr}");
        assert!(stderr.contains("hint:"), "{args:?}: {stderr}");
    }
}

#[test]
fn version_and_help_touch_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let data_dir = temp.path().join("never");
    let instance = unique_instance();
    let real_default =
        std::env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("LogiControl"));
    let existed_before = real_default.as_ref().is_some_and(|p| p.exists());
    for flag in ["--version", "--help", "-V", "-h"] {
        let output = run(&[
            flag,
            "--fake-hid",
            "--instance",
            &instance,
            "--data-dir",
            data_dir.to_str().unwrap(),
        ]);
        assert_eq!(code(&output), 0, "{flag}: {}", text(&output.stderr));
        let stdout = text(&output.stdout);
        assert!(!data_dir.exists(), "{flag} created the data directory");
        assert!(
            !logicontrol_client::control_pipe_exists(Some(&InstanceName::new(&instance).unwrap()))
                .unwrap()
        );
        if flag.contains('V') || flag == "--version" {
            assert!(
                stdout.starts_with(&format!(
                    "LogiControl Broker {} (",
                    env!("CARGO_PKG_VERSION")
                )),
                "{stdout}"
            );
        } else {
            assert!(stdout.contains("Usage:"), "{stdout}");
        }
    }
    let output = run(&["--version"]);
    assert_eq!(code(&output), 0);
    let output = run(&["status", "--help"]);
    assert_eq!(code(&output), 0);
    assert!(text(&output.stdout).contains("Exit codes:"));
    if !existed_before && let Some(path) = real_default {
        assert!(!path.exists(), "the real data directory was created");
    }
}

#[test]
fn usage_errors_exit_2() {
    for args in [
        vec!["select", "0"],
        vec!["frobnicate"],
        vec!["status", "--instance", "Not-Valid"],
        vec!["bench-runtime", "--seconds", "0"],
        vec!["--fake-hid", "status"],
    ] {
        let output = run(&args);
        assert_eq!(code(&output), 2, "{args:?}: {}", text(&output.stderr));
        assert!(!output.stderr.is_empty());
    }
    let output = run_with(
        {
            let mut command = broker_command();
            command.env("LOGICONTROL_IPC_INSTANCE", "Bad Name");
            command
        },
        &["status"],
    );
    assert_eq!(code(&output), 2, "{}", text(&output.stderr));
    assert!(text(&output.stderr).contains("LOGICONTROL_IPC_INSTANCE"));
}

#[test]
fn serve_without_fake_hid_refuses_under_the_guard() {
    let temp = tempfile::tempdir().unwrap();
    let data_dir = temp.path().join("data");
    let instance = unique_instance();
    // The guard is set explicitly by broker_command(); this never opens hardware.
    let started = Instant::now();
    let output = run(&[
        "serve",
        "--instance",
        &instance,
        "--data-dir",
        data_dir.to_str().unwrap(),
    ]);
    assert_eq!(code(&output), 6, "{}", text(&output.stderr));
    assert!(started.elapsed() < Duration::from_secs(10));
    let stderr = text(&output.stderr);
    assert!(stderr.contains("LOGICONTROL_FORBID_HID"), "{stderr}");
    assert!(stderr.contains("--fake-hid"), "{stderr}");
    assert!(!data_dir.exists());
    assert!(
        !logicontrol_client::control_pipe_exists(Some(&InstanceName::new(&instance).unwrap()))
            .unwrap()
    );
}

#[test]
fn list_under_the_guard_prints_the_forbidden_message() {
    for args in [vec!["list"], vec!["list", "--json"]] {
        let output = run(&args);
        assert_eq!(code(&output), 6, "{args:?}");
        assert!(output.stdout.is_empty());
        let stderr = text(&output.stderr);
        assert!(stderr.contains("forbidden"), "{stderr}");
        assert!(
            stderr.contains("no HID devices were enumerated"),
            "{stderr}"
        );
    }
}

#[test]
fn bench_runtime_prints_a_report() {
    // Timing goals are not asserted: the machine is shared and loaded.
    let output = run(&["bench-runtime", "--seconds", "1", "--runs", "1"]);
    let exit = code(&output);
    assert!(
        exit == 0 || exit == 9,
        "exit {exit}: {}",
        text(&output.stderr)
    );
    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("Runtime benchmark: 1 run(s) of 1 s"),
        "{stdout}"
    );
    assert!(stdout.contains("Run 1/1"), "{stdout}");
    for metric in [
        "computation p99",
        "wake jitter p99",
        "wake jitter p99.9",
        "command-to-mix p99",
    ] {
        assert!(stdout.contains(metric), "{metric}: {stdout}");
    }
    assert!(stdout.contains("Summary: "), "{stdout}");

    let output = run(&["bench-runtime", "--seconds", "1", "--runs", "1", "--json"]);
    let exit = code(&output);
    assert!(
        exit == 0 || exit == 9,
        "exit {exit}: {}",
        text(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["summary"]["runs"], 1);
    let run = &report["runs"][0];
    assert!(run["ticks"].as_u64().unwrap() > 0, "{run}");
    assert!(run["commands"].as_u64().unwrap() > 0, "{run}");
    assert_eq!(report["goals"]["computationP99Us"], 250);
}
