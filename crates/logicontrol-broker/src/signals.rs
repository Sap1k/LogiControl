// SPDX-License-Identifier: GPL-3.0-or-later

//! Shutdown triggers: console control events, session end, a hidden window's
//! `WM_CLOSE`, a control `Shutdown` request, and panics.
//!
//! Every trigger only *signals* [`SIGNAL`]. The ordered
//! `HostHandle::shutdown()` always runs on the main thread (see
//! `crate::serve`), which then calls [`ShutdownSignal::mark_finished`].
//!
//! Handlers for events after which Windows terminates the process (console
//! close, logoff, system shutdown, `WM_ENDSESSION`) block until the main
//! thread reports the shutdown finished, bounded by [`TERMINATION_GRACE`] so
//! that they return before Windows' own limit (5 s for `CTRL_CLOSE_EVENT`;
//! logoff and shutdown use the system's hung-application timeout, 5 s by
//! default).
//!
//! A console process that loads `user32.dll` (this one does, through the
//! shell and SetupAPI) no longer receives `CTRL_LOGOFF_EVENT` /
//! `CTRL_SHUTDOWN_EVENT` in its console handler; Windows documents a hidden
//! top-level window handling `WM_QUERYENDSESSION` / `WM_ENDSESSION` as the
//! replacement, which [`spawn_session_window`] provides. The console handler
//! still handles both events for the case where they are delivered.

use logicontrol_common::{ignore_poison, lock, panic_text};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// How long a handler for a terminating event waits for the ordered shutdown.
/// Below Windows' 5 s limit for console close (and the default 5 s hung-app
/// timeout at logoff/shutdown), leaving time to return.
pub const TERMINATION_GRACE: Duration = Duration::from_millis(4_500);

/// A console control event.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum ConsoleEvent {
    CtrlC,
    CtrlBreak,
    /// The console window is being closed.
    Close,
    /// The user is logging off.
    Logoff,
    /// The system is shutting down.
    Shutdown,
}

impl ConsoleEvent {
    /// Maps a `CTRL_*_EVENT` value. `None` for values this handler does not own.
    pub fn from_ctrl_type(ctrl_type: u32) -> Option<Self> {
        use windows::Win32::System::Console::{
            CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT,
            CTRL_SHUTDOWN_EVENT,
        };
        match ctrl_type {
            CTRL_C_EVENT => Some(Self::CtrlC),
            CTRL_BREAK_EVENT => Some(Self::CtrlBreak),
            CTRL_CLOSE_EVENT => Some(Self::Close),
            CTRL_LOGOFF_EVENT => Some(Self::Logoff),
            CTRL_SHUTDOWN_EVENT => Some(Self::Shutdown),
            _ => None,
        }
    }

    /// Whether Windows terminates the process once the handler returns, so
    /// the handler must wait for the shutdown to finish.
    pub fn terminates_on_return(self) -> bool {
        matches!(self, Self::Close | Self::Logoff | Self::Shutdown)
    }
}

/// Why the broker is shutting down.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum Trigger {
    /// A control client sent `Shutdown` (with its reason text).
    ControlRequest(String),
    /// A console control event.
    Console(ConsoleEvent),
    /// `WM_ENDSESSION`: the session is ending (logoff, shutdown, restart).
    SessionEnd,
    /// `WM_CLOSE` on the broker's hidden window (for example `taskkill /PID`
    /// without `/F`).
    WindowClose,
    /// A panic anywhere in the process.
    Panic,
}

impl Trigger {
    /// Whether this trigger ends the process with a failure exit code.
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Panic)
    }
}

impl fmt::Display for Trigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ControlRequest(reason) if reason.is_empty() => {
                f.write_str("a control client requested shutdown")
            }
            Self::ControlRequest(reason) => {
                write!(f, "a control client requested shutdown ({reason})")
            }
            Self::Console(ConsoleEvent::CtrlC) => f.write_str("Ctrl+C"),
            Self::Console(ConsoleEvent::CtrlBreak) => f.write_str("Ctrl+Break"),
            Self::Console(ConsoleEvent::Close) => f.write_str("the console is closing"),
            Self::Console(ConsoleEvent::Logoff) => f.write_str("the user is logging off"),
            Self::Console(ConsoleEvent::Shutdown) => f.write_str("the system is shutting down"),
            Self::SessionEnd => f.write_str("the Windows session is ending"),
            Self::WindowClose => f.write_str("the broker window was asked to close"),
            Self::Panic => f.write_str("a panic"),
        }
    }
}

/// What the signal has recorded; it only moves forward.
enum SignalState {
    /// No trigger yet.
    Waiting,
    /// A shutdown was triggered.
    Triggered {
        /// The first trigger; later ones are ignored, except that a panic is
        /// remembered in `later_panic`.
        first: Trigger,
        /// A panic was raised after `first`.
        later_panic: bool,
        /// The ordered shutdown has completed.
        finished: bool,
    },
}

impl SignalState {
    fn trigger(&self) -> Option<&Trigger> {
        match self {
            Self::Waiting => None,
            Self::Triggered { first, .. } => Some(first),
        }
    }

    fn finished(&self) -> bool {
        matches!(self, Self::Triggered { finished: true, .. })
    }
}

/// A one-shot shutdown request plus a "shutdown finished" flag.
pub struct ShutdownSignal {
    state: Mutex<SignalState>,
    changed: Condvar,
}

impl Default for ShutdownSignal {
    fn default() -> Self {
        Self::new()
    }
}

impl ShutdownSignal {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(SignalState::Waiting),
            changed: Condvar::new(),
        }
    }

    /// Records `trigger` if nothing was recorded yet. Returns whether it was the first.
    pub fn raise(&self, trigger: Trigger) -> bool {
        let mut state = lock(&self.state);
        let first = match &mut *state {
            SignalState::Waiting => {
                *state = SignalState::Triggered {
                    first: trigger,
                    later_panic: false,
                    finished: false,
                };
                true
            }
            SignalState::Triggered { later_panic, .. } => {
                *later_panic |= trigger == Trigger::Panic;
                false
            }
        };
        self.changed.notify_all();
        first
    }

    /// The first trigger, if any.
    #[cfg(test)]
    pub fn trigger(&self) -> Option<Trigger> {
        lock(&self.state).trigger().cloned()
    }

    /// Whether any panic was recorded (even after another trigger).
    pub fn panicked(&self) -> bool {
        match &*lock(&self.state) {
            SignalState::Waiting => false,
            SignalState::Triggered {
                first, later_panic, ..
            } => *first == Trigger::Panic || *later_panic,
        }
    }

    /// Blocks until a trigger is recorded and returns the first one.
    pub fn wait(&self) -> Trigger {
        let state = lock(&self.state);
        let state = ignore_poison(
            self.changed
                .wait_while(state, |state| state.trigger().is_none()),
        );
        state.trigger().cloned().unwrap_or(Trigger::Panic)
    }

    /// The ordered shutdown after the first trigger has completed; wakes
    /// [`Self::wait_finished`]. Without a trigger there is nothing to finish.
    pub fn mark_finished(&self) {
        if let SignalState::Triggered { finished, .. } = &mut *lock(&self.state) {
            *finished = true;
        }
        self.changed.notify_all();
    }

    /// Waits up to `timeout` for [`Self::mark_finished`]. Returns whether it happened.
    pub fn wait_finished(&self, timeout: Duration) -> bool {
        let state = lock(&self.state);
        let (state, _) = ignore_poison(
            self.changed
                .wait_timeout_while(state, timeout, |state| !state.finished()),
        );
        state.finished()
    }
}

/// The process-wide signal every trigger raises.
pub static SIGNAL: ShutdownSignal = ShutdownSignal::new();

/// The console handler's logic: signal, and for terminating events wait (up
/// to `grace`) for the main thread to finish the ordered shutdown. Returns
/// whether the event was handled.
pub fn handle_console_event(signal: &ShutdownSignal, ctrl_type: u32, grace: Duration) -> bool {
    let Some(event) = ConsoleEvent::from_ctrl_type(ctrl_type) else {
        return false;
    };
    signal.raise(Trigger::Console(event));
    if event.terminates_on_return() {
        signal.wait_finished(grace);
    }
    true
}

unsafe extern "system" fn console_handler(ctrl_type: u32) -> windows::core::BOOL {
    // Runs on a thread Windows creates for the event: signal only.
    handle_console_event(&SIGNAL, ctrl_type, TERMINATION_GRACE).into()
}

/// Installs the console control handler (Ctrl+C, Ctrl+Break, close, logoff, shutdown).
pub fn install_console_handler() -> windows::core::Result<()> {
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    // SAFETY: `console_handler` is a valid `extern "system"` function for the
    // whole process lifetime; it only touches the static `SIGNAL`. If the
    // process was started with Ctrl+C disabled (CREATE_NEW_PROCESS_GROUP),
    // the null-handler call re-enables Ctrl+C processing for this process.
    unsafe {
        let _ = SetConsoleCtrlHandler(None, false);
        SetConsoleCtrlHandler(Some(console_handler), true)
    }
}

/// The session-end window's logic for one message. Returns `Some(result)`
/// when the message was handled, `None` to pass it to `DefWindowProcW`.
pub fn handle_window_message(
    signal: &ShutdownSignal,
    message: u32,
    wparam: usize,
    grace: Duration,
) -> Option<isize> {
    use windows::Win32::UI::WindowsAndMessaging::{WM_CLOSE, WM_ENDSESSION, WM_QUERYENDSESSION};
    match message {
        // Never block the session from ending.
        WM_QUERYENDSESSION => Some(1),
        WM_ENDSESSION => {
            if wparam != 0 {
                // The session really ends: the process may be terminated as
                // soon as this returns, so wait for the ordered shutdown.
                signal.raise(Trigger::SessionEnd);
                signal.wait_finished(grace);
            }
            Some(0)
        }
        WM_CLOSE => {
            // Do not destroy the window: shutdown runs on the main thread.
            signal.raise(Trigger::WindowClose);
            Some(0)
        }
        _ => None,
    }
}

unsafe extern "system" fn session_window_proc(
    hwnd: windows::Win32::Foundation::HWND,
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::UI::WindowsAndMessaging::DefWindowProcW;
    match handle_window_message(&SIGNAL, message, wparam.0, TERMINATION_GRACE) {
        Some(result) => LRESULT(result),
        // SAFETY: forwarding the unchanged arguments of a message for our own window.
        None => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

/// Starts a thread owning a hidden top-level window that turns
/// `WM_ENDSESSION` and `WM_CLOSE` into shutdown triggers. The thread runs its
/// message loop until the process exits.
pub fn spawn_session_window() -> std::io::Result<()> {
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("logicontrol-session-window".into())
        .spawn(move || {
            let created = create_session_window();
            let ok = created.is_ok();
            let _ = ready_tx.send(created);
            if ok {
                run_message_loop();
            }
        })?;
    ready_rx
        .recv()
        .map_err(|_| std::io::Error::other("the session window thread exited"))?
        .map_err(|error| std::io::Error::other(error.to_string()))
}

fn create_session_window() -> windows::core::Result<()> {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WNDCLASSW,
    };
    use windows::core::w;

    // SAFETY: a null module name returns this executable's module handle.
    let instance = unsafe { GetModuleHandleW(None) }?;
    let class_name = w!("LogiControl.Broker.SessionWindow");
    let class = WNDCLASSW {
        lpfnWndProc: Some(session_window_proc),
        hInstance: instance.into(),
        lpszClassName: class_name,
        ..Default::default()
    };
    // SAFETY: `class` is fully initialised; the class name and window procedure are static.
    if unsafe { RegisterClassW(&class) } == 0 {
        return Err(windows::core::Error::from_thread());
    }
    // SAFETY: the class was registered above on this module. The window is
    // never shown (no WS_VISIBLE), has no parent and no creation data.
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("LogiControl Broker"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }?;
    Ok(())
}

fn run_message_loop() {
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, MSG};
    let mut message = MSG::default();
    // SAFETY: standard message loop on the thread that owns the window;
    // `message` is a valid out pointer. GetMessageW returns 0 on WM_QUIT and
    // -1 on error, both of which end the loop.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            DispatchMessageW(&message);
        }
    }
}

/// Formats a panic for stderr and the panic log.
pub fn panic_report(thread: Option<&str>, location: Option<String>, payload: &str) -> String {
    format!(
        "LogiControl Broker panicked in thread '{}' at {}: {payload}. Stopping all force output.",
        thread.unwrap_or("<unnamed>"),
        location.as_deref().unwrap_or("<unknown location>")
    )
}

/// File (in the log directory) that panics are appended to. The diagnostic
/// buffer's own `broker.log` belongs to the service, which exposes no way to
/// record an entry from outside, so panics get their own file.
pub const PANIC_LOG_FILE: &str = "panic.log";

/// Installs the panic hook: report to stderr and `<log_dir>\panic.log`, then
/// raise [`Trigger::Panic`] so the main thread runs the ordered shutdown.
pub fn install_panic_hook(log_dir: Option<PathBuf>) {
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()));
        let report = panic_report(thread.name(), location, &panic_text(info.payload()));
        let backtrace = std::backtrace::Backtrace::capture();
        eprintln!("error: {report}");
        if backtrace.status() == std::backtrace::BacktraceStatus::Captured {
            eprintln!("{backtrace}");
        }
        if let Some(dir) = &log_dir {
            append_panic_log(dir, &report);
        }
        SIGNAL.raise(Trigger::Panic);
    }));
}

fn append_panic_log(dir: &std::path::Path, report: &str) {
    use std::io::Write;
    let timestamp = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let _ = std::fs::create_dir_all(dir);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(PANIC_LOG_FILE))
    {
        let _ = writeln!(file, "{timestamp} {report}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Instant;
    use windows::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        WM_CLOSE, WM_ENDSESSION, WM_PAINT, WM_QUERYENDSESSION,
    };

    #[test]
    fn first_trigger_wins_and_panics_are_remembered() {
        let signal = ShutdownSignal::new();
        assert!(signal.raise(Trigger::Console(ConsoleEvent::CtrlC)));
        assert!(!signal.raise(Trigger::Panic));
        assert_eq!(
            signal.trigger(),
            Some(Trigger::Console(ConsoleEvent::CtrlC))
        );
        assert!(signal.panicked());
        assert_eq!(signal.wait(), Trigger::Console(ConsoleEvent::CtrlC));
    }

    #[test]
    fn only_a_triggered_shutdown_can_finish() {
        let signal = ShutdownSignal::new();
        signal.mark_finished();
        assert!(!signal.wait_finished(Duration::ZERO));
        assert!(signal.raise(Trigger::WindowClose));
        assert!(!signal.wait_finished(Duration::ZERO));
        signal.mark_finished();
        assert!(signal.wait_finished(Duration::ZERO));
        assert!(!signal.panicked());
        assert!(!signal.raise(Trigger::Panic));
        assert!(signal.panicked());
        assert_eq!(signal.trigger(), Some(Trigger::WindowClose));
    }

    #[test]
    fn ctrl_c_and_break_signal_without_waiting() {
        for (ctrl, event) in [
            (CTRL_C_EVENT, ConsoleEvent::CtrlC),
            (CTRL_BREAK_EVENT, ConsoleEvent::CtrlBreak),
        ] {
            let signal = ShutdownSignal::new();
            let started = Instant::now();
            assert!(handle_console_event(&signal, ctrl, Duration::from_secs(30)));
            assert!(started.elapsed() < Duration::from_secs(5), "must not wait");
            assert_eq!(signal.trigger(), Some(Trigger::Console(event)));
            assert!(!signal.panicked());
        }
    }

    #[test]
    fn terminating_events_wait_for_the_shutdown_to_finish() {
        for (ctrl, event) in [
            (CTRL_CLOSE_EVENT, ConsoleEvent::Close),
            (CTRL_LOGOFF_EVENT, ConsoleEvent::Logoff),
            (CTRL_SHUTDOWN_EVENT, ConsoleEvent::Shutdown),
        ] {
            let signal = Arc::new(ShutdownSignal::new());
            let main = {
                let signal = Arc::clone(&signal);
                std::thread::spawn(move || {
                    // The "main thread": waits for the trigger, shuts down, reports.
                    let trigger = signal.wait();
                    signal.mark_finished();
                    trigger
                })
            };
            assert!(handle_console_event(&signal, ctrl, Duration::from_secs(30)));
            // Returned only after the main thread finished.
            assert!(signal.wait_finished(Duration::ZERO));
            assert_eq!(main.join().unwrap(), Trigger::Console(event));
        }
    }

    #[test]
    fn terminating_events_give_up_after_the_grace_period() {
        let signal = ShutdownSignal::new();
        let started = Instant::now();
        assert!(handle_console_event(
            &signal,
            CTRL_CLOSE_EVENT,
            Duration::from_millis(50)
        ));
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert!(TERMINATION_GRACE < Duration::from_secs(5));
    }

    #[test]
    fn unknown_console_events_are_not_handled() {
        let signal = ShutdownSignal::new();
        assert!(!handle_console_event(&signal, 3, Duration::ZERO));
        assert!(!handle_console_event(&signal, 99, Duration::ZERO));
        assert_eq!(signal.trigger(), None);
    }

    #[test]
    fn window_messages_map_to_triggers() {
        let signal = ShutdownSignal::new();
        assert_eq!(
            handle_window_message(&signal, WM_QUERYENDSESSION, 0, Duration::ZERO),
            Some(1)
        );
        assert_eq!(
            handle_window_message(&signal, WM_ENDSESSION, 0, Duration::ZERO),
            Some(0)
        );
        assert_eq!(signal.trigger(), None, "a cancelled session end is ignored");
        assert_eq!(
            handle_window_message(&signal, WM_PAINT, 0, Duration::ZERO),
            None
        );
        // Nothing marks the shutdown finished here, so the handler waits
        // only for its (zero) grace period.
        assert_eq!(
            handle_window_message(&signal, WM_ENDSESSION, 1, Duration::ZERO),
            Some(0)
        );
        assert_eq!(signal.trigger(), Some(Trigger::SessionEnd));

        let signal = ShutdownSignal::new();
        assert_eq!(
            handle_window_message(&signal, WM_CLOSE, 0, Duration::ZERO),
            Some(0)
        );
        assert_eq!(signal.trigger(), Some(Trigger::WindowClose));
    }

    #[test]
    fn only_panics_are_failures() {
        assert!(Trigger::Panic.is_failure());
        assert!(!Trigger::ControlRequest(String::new()).is_failure());
        assert!(!Trigger::Console(ConsoleEvent::Close).is_failure());
        assert!(!Trigger::SessionEnd.is_failure());
        assert_eq!(
            Trigger::ControlRequest("cli".into()).to_string(),
            "a control client requested shutdown (cli)"
        );
    }

    #[test]
    fn panic_reports_name_thread_location_and_payload() {
        let text = panic_report(Some("worker"), Some("src/x.rs:1:2".into()), "boom");
        assert!(text.contains("'worker'"));
        assert!(text.contains("src/x.rs:1:2"));
        assert!(text.contains("boom"));
        assert!(panic_report(None, None, "x").contains("<unnamed>"));
        let payload: Box<dyn std::any::Any + Send> = Box::new(String::from("owned"));
        assert_eq!(panic_text(payload.as_ref()), "owned");
        let payload: Box<dyn std::any::Any + Send> = Box::new(5u8);
        assert_eq!(panic_text(payload.as_ref()), "non-string panic payload");
    }

    #[test]
    fn panic_log_is_appended() {
        let dir = tempfile::tempdir().unwrap();
        append_panic_log(dir.path(), "first");
        append_panic_log(dir.path(), "second");
        let text = std::fs::read_to_string(dir.path().join(PANIC_LOG_FILE)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ends_with(" first") && lines[1].ends_with(" second"));
    }
}
