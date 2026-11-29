// SPDX-License-Identifier: GPL-3.0-or-later

//! Running `LogiControl.Setup.exe` elevated and reading the provider status.
//!
//! [`run_setup`] is the whole procedure against two seams: [`SetupRunner`]
//! (starts the tool elevated and waits; real: `ShellExecuteExW` with the
//! `runas` verb) and the file system for the result document. Tests use a
//! fake runner; nothing here is ever run elevated by a test.
//!
//! [`StatusReader`] reads the read-only status; the real one calls
//! `logicontrol_setup::system_status` in process (registry reads only).

use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::provider::{MAX_RESULT_BYTES, ProviderInfo, SetupAction, SetupOutcome, parse_result};

/// Packaged setup name, next to `LogiControl.exe`.
pub const PACKAGED_SETUP: &str = "LogiControl.Setup.exe";
/// Cargo's name for the setup binary.
pub const CARGO_SETUP: &str = "logicontrol-setup.exe";
/// The longest the UI waits for the tool (it normally takes a second).
pub const SETUP_TIMEOUT: Duration = Duration::from_secs(300);

/// Why an elevated start did not produce an exit code.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum ElevationError {
    /// The user said no to the consent prompt.
    Declined,
    /// Windows could not start the program (the message is technical).
    Failed(String),
}

/// Starts a program elevated and waits for it.
pub trait SetupRunner: Send + Sync {
    /// Runs `exe` with `args` elevated; the process exit code, or `None`
    /// when it did not finish within `timeout`.
    fn run_elevated(
        &self,
        exe: &Path,
        args: &[OsString],
        timeout: Duration,
    ) -> Result<Option<i64>, ElevationError>;
}

/// Reads the provider status (blocking; call off the UI thread).
pub trait StatusReader: Send + Sync {
    fn read(&self) -> ProviderInfo;
}

/// Setup executables next to the UI, packaged name first.
pub fn setup_candidates(exe_dir: &Path) -> Vec<PathBuf> {
    vec![exe_dir.join(PACKAGED_SETUP), exe_dir.join(CARGO_SETUP)]
}

/// A result-file path that does not exist yet, in `temp_dir`.
pub fn fresh_result_path(temp_dir: &Path) -> PathBuf {
    temp_dir.join(format!("logicontrol-setup-{}.json", uuid::Uuid::new_v4()))
}

/// The tool's arguments for `action`.
pub fn setup_args(action: SetupAction, result_file: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = action.args().iter().map(OsString::from).collect();
    args.push("--quiet".into());
    args.push("--result-file".into());
    args.push(result_file.as_os_str().to_owned());
    args
}

/// Runs `action`: finds the tool, starts it elevated, waits, reads and
/// deletes the result document. Blocking: call it on a worker thread.
pub fn run_setup(
    runner: &dyn SetupRunner,
    exe_dir: &Path,
    temp_dir: &Path,
    action: SetupAction,
) -> SetupOutcome {
    let candidates = setup_candidates(exe_dir);
    let Some(exe) = candidates.iter().find(|p| p.is_file()) else {
        return SetupOutcome::NotFound {
            searched: candidates.iter().map(|p| p.display().to_string()).collect(),
        };
    };
    let result_file = fresh_result_path(temp_dir);
    let args = setup_args(action, &result_file);
    let exit_code = match runner.run_elevated(exe, &args, SETUP_TIMEOUT) {
        Ok(code) => code,
        Err(ElevationError::Declined) => return SetupOutcome::Declined,
        Err(ElevationError::Failed(message)) => return SetupOutcome::LaunchFailed(message),
    };
    let read = read_bounded(&result_file);
    let _ = std::fs::remove_file(&result_file);
    match read {
        Ok(bytes) => match parse_result(&bytes) {
            Ok(report) => SetupOutcome::Finished(report),
            Err(error) => SetupOutcome::NoResult { exit_code, error },
        },
        Err(error) => SetupOutcome::NoResult {
            exit_code,
            error: if exit_code.is_none() {
                "Setup did not finish within five minutes.".to_owned()
            } else {
                format!("No result document: {error}")
            },
        },
    }
}

fn read_bounded(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_RESULT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RESULT_BYTES {
        return Err(io::Error::other("the result document is too large"));
    }
    Ok(bytes)
}

/// Quotes one argument for a Windows command line (the rules
/// `CommandLineToArgvW` and the MSVC runtime parse).
pub fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '"']) {
        return arg.to_owned();
    }
    let mut out = String::from('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            c => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// The real runner: `ShellExecuteExW` with `runas` (the normal consent
/// prompt), then a bounded wait on the process.
pub struct ElevatedRunner;

impl SetupRunner for ElevatedRunner {
    fn run_elevated(
        &self,
        exe: &Path,
        args: &[OsString],
        timeout: Duration,
    ) -> Result<Option<i64>, ElevationError> {
        use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, WAIT_OBJECT_0};
        use windows::Win32::System::Com::{
            COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
        };
        use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
        use windows::Win32::UI::Shell::{
            SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
        };
        use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
        use windows::core::{HSTRING, w};

        let parameters = args
            .iter()
            .map(|a| quote_arg(&a.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" ");
        let file = HSTRING::from(exe.as_os_str());
        let parameters = HSTRING::from(parameters);
        let directory = HSTRING::from(exe.parent().unwrap_or(Path::new(".")).as_os_str());
        // SAFETY: COM is initialised for this worker thread only and balanced
        // below; ShellExecuteExW gets a fully initialised structure whose
        // strings outlive the call; the process handle is closed once.
        unsafe {
            let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
            let mut info = SHELLEXECUTEINFOW {
                cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
                lpVerb: w!("runas"),
                lpFile: windows::core::PCWSTR(file.as_ptr()),
                lpParameters: windows::core::PCWSTR(parameters.as_ptr()),
                lpDirectory: windows::core::PCWSTR(directory.as_ptr()),
                nShow: SW_HIDE.0,
                ..Default::default()
            };
            let started = ShellExecuteExW(&mut info);
            // Copy the handle out: on x86 the struct is packed, so its fields
            // cannot be borrowed in place.
            let process = info.hProcess;
            let result = match started {
                Err(error) if error.code() == ERROR_CANCELLED.to_hresult() => {
                    Err(ElevationError::Declined)
                }
                Err(error) => Err(ElevationError::Failed(error.message())),
                Ok(()) if process.is_invalid() => Err(ElevationError::Failed(
                    "Windows did not return the setup process.".to_owned(),
                )),
                Ok(()) => {
                    let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
                    let waited = WaitForSingleObject(process, millis);
                    let mut code = 0u32;
                    let outcome = if waited == WAIT_OBJECT_0
                        && GetExitCodeProcess(process, &mut code).is_ok()
                    {
                        Ok(Some(i64::from(code as i32)))
                    } else {
                        Ok(None)
                    };
                    let _ = CloseHandle(process);
                    outcome
                }
            };
            if com.is_ok() {
                CoUninitialize();
            }
            result
        }
    }
}

/// The real status reader for the folder the UI runs from.
pub struct SystemStatusReader {
    pub app_dir: PathBuf,
}

impl StatusReader for SystemStatusReader {
    fn read(&self) -> ProviderInfo {
        ProviderInfo::from_report(&logicontrol_setup::system_status(Some(&self.app_dir)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::SetupExit;
    use std::sync::Mutex;

    /// Records the call and plays the tool: writes `document` to the
    /// `--result-file` path (unless `None`) and returns `answer`.
    struct FakeRunner {
        document: Option<Vec<u8>>,
        answer: Result<Option<i64>, ElevationError>,
        calls: Mutex<Vec<(PathBuf, Vec<OsString>)>>,
    }

    impl FakeRunner {
        fn new(document: Option<&str>, answer: Result<Option<i64>, ElevationError>) -> Self {
            Self {
                document: document.map(|d| d.as_bytes().to_vec()),
                answer,
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl SetupRunner for FakeRunner {
        fn run_elevated(
            &self,
            exe: &Path,
            args: &[OsString],
            _: Duration,
        ) -> Result<Option<i64>, ElevationError> {
            self.calls
                .lock()
                .unwrap()
                .push((exe.to_owned(), args.to_vec()));
            let path = args
                .iter()
                .skip_while(|a| *a != "--result-file")
                .nth(1)
                .map(PathBuf::from)
                .unwrap();
            assert!(!path.exists(), "the result path must be fresh");
            if let Some(doc) = &self.document {
                std::fs::write(&path, doc).unwrap();
            }
            self.answer.clone()
        }
    }

    fn doc(code: i64, summary: &str) -> String {
        format!(
            r#"{{"format":"logicontrol-setup.result","formatVersion":1,"command":"install","exitCode":{code},"summary":"{summary}","messages":["Backed up first."]}}"#
        )
    }

    struct Dirs {
        app: tempfile::TempDir,
        temp: tempfile::TempDir,
    }

    fn dirs(with_tool: Option<&str>) -> Dirs {
        let d = Dirs {
            app: tempfile::tempdir().unwrap(),
            temp: tempfile::tempdir().unwrap(),
        };
        if let Some(name) = with_tool {
            std::fs::write(d.app.path().join(name), b"MZ").unwrap();
        }
        d
    }

    fn temp_is_empty(d: &Dirs) -> bool {
        std::fs::read_dir(d.temp.path()).unwrap().next().is_none()
    }

    #[test]
    fn arguments_and_fresh_result_path() {
        let temp = Path::new(r"C:\Users\A B\AppData\Local\Temp");
        let a = fresh_result_path(temp);
        let b = fresh_result_path(temp);
        assert_ne!(a, b);
        assert!(a.starts_with(temp));
        let args = setup_args(SetupAction::Replace, &a);
        assert_eq!(
            args[..4],
            [
                "install",
                "--replace-existing-provider",
                "--quiet",
                "--result-file"
            ]
            .map(OsString::from)
        );
        assert_eq!(args[4], a.as_os_str());
        assert_eq!(setup_args(SetupAction::Uninstall, &a)[0], "uninstall");
    }

    #[test]
    fn quoting_follows_windows_rules() {
        assert_eq!(quote_arg("install"), "install");
        assert_eq!(quote_arg(r"C:\A B\x.json"), r#""C:\A B\x.json""#);
        assert_eq!(quote_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_arg(r"C:\A B\"), r#""C:\A B\\""#);
        assert_eq!(quote_arg(""), r#""""#);
    }

    #[test]
    fn success_is_read_and_the_result_file_deleted() {
        let d = dirs(Some(PACKAGED_SETUP));
        let runner = FakeRunner::new(Some(&doc(0, "Installed.")), Ok(Some(0)));
        let outcome = run_setup(&runner, d.app.path(), d.temp.path(), SetupAction::Install);
        let SetupOutcome::Finished(report) = outcome else {
            panic!("{outcome:?}")
        };
        assert_eq!(report.exit, SetupExit::Success);
        assert_eq!(report.messages, vec!["Backed up first."]);
        assert!(temp_is_empty(&d), "result file deleted");
        assert_eq!(
            runner.calls.lock().unwrap()[0].0,
            d.app.path().join(PACKAGED_SETUP)
        );
    }

    #[test]
    fn cargo_name_is_the_fallback() {
        let d = dirs(Some(CARGO_SETUP));
        let runner = FakeRunner::new(Some(&doc(0, "x")), Ok(Some(0)));
        run_setup(&runner, d.app.path(), d.temp.path(), SetupAction::Repair);
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls[0].0, d.app.path().join(CARGO_SETUP));
        assert_eq!(calls[0].1[0], "repair");
    }

    #[test]
    fn each_exit_code_maps_to_its_outcome() {
        for (code, exit) in [
            (1, SetupExit::Failure),
            (3, SetupExit::NotElevated),
            (4, SetupExit::Conflict),
            (5, SetupExit::ValidationError),
            (6, SetupExit::RolledBack),
            (7, SetupExit::RollbackFailed),
            (8, SetupExit::StateError),
        ] {
            let d = dirs(Some(PACKAGED_SETUP));
            let runner = FakeRunner::new(Some(&doc(code, "s")), Ok(Some(code)));
            match run_setup(&runner, d.app.path(), d.temp.path(), SetupAction::Install) {
                SetupOutcome::Finished(r) => assert_eq!(r.exit, exit),
                other => panic!("{other:?}"),
            }
            assert!(temp_is_empty(&d));
        }
    }

    #[test]
    fn declined_consent_is_its_own_outcome() {
        let d = dirs(Some(PACKAGED_SETUP));
        let runner = FakeRunner::new(None, Err(ElevationError::Declined));
        assert_eq!(
            run_setup(&runner, d.app.path(), d.temp.path(), SetupAction::Install),
            SetupOutcome::Declined
        );
    }

    #[test]
    fn launch_error_is_reported() {
        let d = dirs(Some(PACKAGED_SETUP));
        let runner = FakeRunner::new(None, Err(ElevationError::Failed("bad image".into())));
        assert_eq!(
            run_setup(&runner, d.app.path(), d.temp.path(), SetupAction::Install),
            SetupOutcome::LaunchFailed("bad image".into())
        );
    }

    #[test]
    fn missing_setup_executable_lists_where_it_looked() {
        let d = dirs(None);
        let runner = FakeRunner::new(None, Ok(Some(0)));
        let SetupOutcome::NotFound { searched } =
            run_setup(&runner, d.app.path(), d.temp.path(), SetupAction::Install)
        else {
            panic!("expected NotFound")
        };
        assert_eq!(searched.len(), 2);
        assert!(searched[0].ends_with(PACKAGED_SETUP));
        assert!(runner.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn missing_or_malformed_result_file() {
        let d = dirs(Some(PACKAGED_SETUP));
        let runner = FakeRunner::new(None, Ok(Some(1)));
        assert!(matches!(
            run_setup(&runner, d.app.path(), d.temp.path(), SetupAction::Install),
            SetupOutcome::NoResult {
                exit_code: Some(1),
                ..
            }
        ));
        let runner = FakeRunner::new(Some("{ broken"), Ok(Some(0)));
        assert!(matches!(
            run_setup(&runner, d.app.path(), d.temp.path(), SetupAction::Install),
            SetupOutcome::NoResult {
                exit_code: Some(0),
                ..
            }
        ));
        assert!(temp_is_empty(&d), "malformed result file deleted too");
    }
}
