// SPDX-License-Identifier: GPL-3.0-or-later

//! The thin threaded driver and [`DeviceManagerHandle`], the thread-safe
//! façade the service uses.
//!
//! Threads:
//! - the *driver* thread owns the [`DeviceMachine`] and the clock, runs
//!   timers, executes the quick actions (settings, replies, snapshot
//!   publication) and dispatches operations;
//! - the *HID worker* executes one operation at a time (enumerate, calibrate,
//!   mode switch, open + initialise + attach, detach) and reports its end;
//! - the *notification* thread forwards device-change notifications.
//!
//! The driver never blocks on HID, so a selection, a rescan or shutdown is
//! always processed promptly; it cancels the worker's operation through its
//! cancel token and the open transport's canceller.

use crate::executor::{Executor, HidBackend, OpControl};
use crate::link::{AttachId, OutputLink, WheelConfigResolver};
use crate::machine::{
    DeviceAction, DeviceEvent, DeviceMachine, ReplyId, ReplyOutcome, SelectResult, SettingsOrigin,
    TimerId,
};
use crate::options::DeviceOptions;
use crate::snapshot::DeviceSnapshot;
use arc_swap::ArcSwap;
use logicontrol_common::{Clock, ConfigurationId, DeviceId, DiagnosticSink, Micros, Severity};
use logicontrol_hid::{HidDeviceChange, HidNotificationSource};
use logicontrol_protocol::RuntimeSettings;
use logicontrol_protocol::ipc::ResultCode;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// How often the notification forwarder checks whether it should stop.
const FORWARDER_POLL: Duration = Duration::from_millis(50);

/// Everything the device manager needs.
pub struct DeviceManagerConfig {
    /// Timings.
    pub options: DeviceOptions,
    /// HID enumeration, transports and calibration.
    pub backend: HidBackend,
    /// Device-change notifications.
    pub notifications: Arc<dyn HidNotificationSource>,
    /// The output owner.
    pub link: Arc<dyn OutputLink>,
    /// The profile store.
    pub resolver: Arc<dyn WheelConfigResolver>,
    /// Diagnostics.
    pub diagnostics: Arc<dyn DiagnosticSink>,
    /// The broker's monotonic clock.
    pub clock: Arc<dyn Clock>,
}

/// Why [`DeviceManagerHandle::select`] did not apply a selection.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum SelectError {
    /// No present wheel has that ID.
    UnknownDevice,
    /// The transition did not finish within `select_timeout`; the selection
    /// itself is in effect.
    Timeout,
    /// The device manager has shut down.
    ShutDown,
}

enum Request {
    Select(Option<DeviceId>),
    SetSettings(RuntimeSettings, SettingsOrigin),
    Remove(ConfigurationId),
    Shutdown,
}

enum Input {
    Request(Request, Sender<ReplyOutcome>),
    Event(DeviceEvent),
    Completed(DeviceEvent),
    Wake,
}

struct Shared {
    snapshot: ArcSwap<DeviceSnapshot>,
    revision: Mutex<u64>,
    changed: Condvar,
}

impl Shared {
    /// Stores the snapshot and its revision together (under the revision
    /// lock), so a reader never sees a revision that disagrees with the
    /// snapshot, then wakes the waiters.
    fn publish(&self, snapshot: DeviceSnapshot) {
        let mut revision = self.revision.lock().unwrap_or_else(|e| e.into_inner());
        *revision = snapshot.revision;
        self.snapshot.store(Arc::new(snapshot));
        drop(revision);
        self.changed.notify_all();
    }
}

struct Inner {
    input: Sender<Input>,
    shared: Arc<Shared>,
    options: DeviceOptions,
    driver: Mutex<Option<JoinHandle<()>>>,
}

impl Inner {
    fn request(&self, request: Request, timeout: Option<Duration>) -> Option<ReplyOutcome> {
        let (reply, answer) = mpsc::channel();
        self.input.send(Input::Request(request, reply)).ok()?;
        match timeout {
            Some(timeout) => answer.recv_timeout(timeout).ok(),
            None => answer.recv().ok(),
        }
    }

    fn shutdown(&self) {
        let Some(driver) = self.driver.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let _ = self.request(Request::Shutdown, None);
        let _ = driver.join();
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The thread-safe façade over the device manager. Cheap to clone; the
/// driver shuts down (detaching with StopAll) when [`shutdown`](Self::shutdown)
/// is called or the last clone is dropped.
#[derive(Clone)]
pub struct DeviceManagerHandle {
    inner: Arc<Inner>,
}

impl DeviceManagerHandle {
    /// Starts the driver, the HID worker and the notification forwarder, and
    /// scans once.
    pub fn spawn(config: DeviceManagerConfig) -> std::io::Result<Self> {
        let (input, receiver) = mpsc::channel();
        let shared = Arc::new(Shared {
            snapshot: ArcSwap::from_pointee(DeviceSnapshot::initial()),
            revision: Mutex::new(1),
            changed: Condvar::new(),
        });
        let options = config.options;
        let driver_shared = Arc::clone(&shared);
        let driver_input = input.clone();
        let driver = std::thread::Builder::new()
            .name("logicontrol-devices".to_owned())
            .spawn(move || run_driver(config, driver_shared, driver_input, receiver))?;
        Ok(Self {
            inner: Arc::new(Inner {
                input,
                shared,
                options,
                driver: Mutex::new(Some(driver)),
            }),
        })
    }

    fn short_timeout(&self) -> Duration {
        self.inner
            .options
            .output_ready_timeout
            .saturating_mul(2)
            .max(Duration::from_secs(1))
    }

    /// Pins a wheel (`None` for automatic selection) and
    /// waits until the transition it causes has ended (attached, faulted,
    /// waiting for power, or superseded), at most `select_timeout`.
    pub fn select(&self, device: Option<DeviceId>) -> Result<(), SelectError> {
        let timeout = self.inner.options.select_timeout;
        match self.inner.request(Request::Select(device), Some(timeout)) {
            Some(ReplyOutcome::Select(SelectResult::Applied)) => Ok(()),
            Some(ReplyOutcome::Select(SelectResult::UnknownDevice)) => {
                Err(SelectError::UnknownDevice)
            }
            Some(_) => Err(SelectError::ShutDown),
            None if self.is_running() => Err(SelectError::Timeout),
            None => Err(SelectError::ShutDown),
        }
    }

    /// Validates the wheel's own runtime settings (range support per wheel:
    /// the Driving Force Pro accepts only 200 and 900), remembers them for the
    /// selected wheel's next attach and applies them through the link. The
    /// runtime sends the range to an attached wheel itself.
    ///
    /// Must not be called from the runtime thread (see [`OutputLink`]).
    pub fn set_settings(&self, settings: RuntimeSettings) -> Result<(), ResultCode> {
        self.set_settings_from(settings, SettingsOrigin::Wheel)
    }

    /// Like [`set_settings`](Self::set_settings) for a game profile's
    /// settings: validated and applied, but never remembered for the wheel,
    /// so a profile's range cannot become what the wheel re-attaches with.
    pub fn apply_profile_settings(&self, settings: RuntimeSettings) -> Result<(), ResultCode> {
        self.set_settings_from(settings, SettingsOrigin::Profile)
    }

    fn set_settings_from(
        &self,
        settings: RuntimeSettings,
        origin: SettingsOrigin,
    ) -> Result<(), ResultCode> {
        match self.inner.request(
            Request::SetSettings(settings, origin),
            Some(self.short_timeout()),
        ) {
            Some(ReplyOutcome::Settings(result)) => result,
            Some(_) => Err(ResultCode::InternalError),
            None => Err(ResultCode::Timeout),
        }
    }

    /// Forgets a disconnected wheel's saved configuration. A request made
    /// while a transition runs (for example the detach of the wheel that just
    /// left) is decided when it ends, at most `select_timeout` later. Refused
    /// (`InvalidArgument`) while the wheel is present or attached, during
    /// shutdown, or when the store refuses.
    pub fn remove_configuration(&self, configuration: ConfigurationId) -> Result<(), ResultCode> {
        let timeout = self.inner.options.select_timeout;
        match self
            .inner
            .request(Request::Remove(configuration), Some(timeout))
        {
            Some(ReplyOutcome::Removal(result)) => result,
            Some(_) => Err(ResultCode::InternalError),
            None => Err(ResultCode::Timeout),
        }
    }

    /// The current snapshot (lock-free).
    pub fn snapshot(&self) -> Arc<DeviceSnapshot> {
        self.inner.shared.snapshot.load_full()
    }

    /// The current snapshot revision.
    pub fn revision(&self) -> u64 {
        self.inner.shared.snapshot.load().revision
    }

    /// Waits up to `timeout` for the revision to exceed `since`; returns the
    /// revision then current.
    pub fn wait_for_change(&self, since: u64, timeout: Duration) -> u64 {
        let guard = self
            .inner
            .shared
            .revision
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (guard, _) = self
            .inner
            .shared
            .changed
            .wait_timeout_while(guard, timeout, |revision| *revision <= since)
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }

    /// Whether a provider may bind to `device_path` (see [`DeviceSnapshot::can_bind`]).
    pub fn can_bind(&self, device_path: &str) -> bool {
        self.snapshot().can_bind(device_path)
    }

    /// Requests a rescan (after the debounce), as a device notification does.
    pub fn request_rescan(&self) {
        let _ = self.inner.input.send(Input::Event(DeviceEvent::Rescan));
    }

    /// The output link reports that the pump of `attach` failed.
    pub fn report_output_fault(&self, attach: AttachId) {
        let _ = self
            .inner
            .input
            .send(Input::Event(DeviceEvent::OutputFault { attach }));
    }

    /// Makes the driver re-read its clock and fire due timers now (useful
    /// after moving a manual clock).
    pub fn wake(&self) {
        let _ = self.inner.input.send(Input::Wake);
    }

    /// Whether the driver thread is still running.
    pub fn is_running(&self) -> bool {
        self.inner
            .driver
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|driver| !driver.is_finished())
    }

    /// Detaches the wheel (StopAll is the last report written), stops every
    /// thread and joins them. Idempotent. Blocks until an in-flight operation
    /// noticed its cancellation.
    pub fn shutdown(&self) {
        self.inner.shutdown();
    }
}

struct Driver {
    machine: DeviceMachine,
    clock: Arc<dyn Clock>,
    link: Arc<dyn OutputLink>,
    diagnostics: Arc<dyn DiagnosticSink>,
    shared: Arc<Shared>,
    timers: BTreeMap<TimerId, Micros>,
    replies: HashMap<ReplyId, Sender<ReplyOutcome>>,
    next_reply: u64,
    work: Sender<(DeviceAction, Arc<OpControl>)>,
    operations: HashMap<u64, Arc<OpControl>>,
    last_ready: bool,
    exited: bool,
}

fn run_driver(
    config: DeviceManagerConfig,
    shared: Arc<Shared>,
    input: Sender<Input>,
    receiver: Receiver<Input>,
) {
    let machine = DeviceMachine::new(
        config.options,
        Arc::clone(&config.resolver),
        Arc::clone(&config.diagnostics),
    );
    let executor = Executor {
        backend: config.backend.clone(),
        link: Arc::clone(&config.link),
        options: *machine.options(),
    };
    let (work, work_receiver) = mpsc::channel::<(DeviceAction, Arc<OpControl>)>();
    let worker_input = input.clone();
    let worker = std::thread::Builder::new()
        .name("logicontrol-devices-hid".to_owned())
        .spawn(move || {
            for (action, control) in work_receiver {
                if let Some(event) = executor.execute(action, &control)
                    && worker_input.send(Input::Completed(event)).is_err()
                {
                    break;
                }
            }
        });
    let worker = match worker {
        Ok(worker) => worker,
        Err(error) => {
            config.diagnostics.record(
                Severity::Error,
                "wheel-lifecycle",
                format!("the HID worker thread could not start: {error}"),
            );
            return;
        }
    };

    let stop = Arc::new(AtomicBool::new(false));
    let (change_sender, change_receiver) = mpsc::channel::<HidDeviceChange>();
    let subscription = match config.notifications.subscribe(change_sender) {
        Ok(guard) => Some(guard),
        Err(error) => {
            config.diagnostics.record(
                Severity::Warning,
                "wheel-lifecycle",
                format!("device notifications are unavailable: {error}"),
            );
            None
        }
    };
    let forwarder_stop = Arc::clone(&stop);
    let forwarder_input = input.clone();
    let forwarder = std::thread::Builder::new()
        .name("logicontrol-devices-notify".to_owned())
        .spawn(move || {
            while !forwarder_stop.load(Ordering::SeqCst) {
                match change_receiver.recv_timeout(FORWARDER_POLL) {
                    Ok(HidDeviceChange::RescanRequired) => {
                        if forwarder_input
                            .send(Input::Event(DeviceEvent::Rescan))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .ok();
    drop(input);

    let mut driver = Driver {
        machine,
        clock: config.clock,
        link: config.link,
        diagnostics: config.diagnostics,
        shared,
        timers: BTreeMap::new(),
        replies: HashMap::new(),
        next_reply: 1,
        work,
        operations: HashMap::new(),
        last_ready: false,
        exited: false,
    };
    driver.handle(DeviceEvent::ScanNow);
    driver.run(&receiver);

    stop.store(true, Ordering::SeqCst);
    drop(subscription);
    drop(driver);
    let _ = worker.join();
    if let Some(forwarder) = forwarder {
        let _ = forwarder.join();
    }
}

impl Driver {
    fn run(&mut self, receiver: &Receiver<Input>) {
        while !self.exited {
            let next = self.timers.values().min().copied();
            let input = match next {
                Some(at) => {
                    let wait = at.saturating_since(self.clock.now()).to_duration();
                    match receiver.recv_timeout(wait) {
                        Ok(input) => Some(input),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
                None => match receiver.recv() {
                    Ok(input) => Some(input),
                    Err(_) => break,
                },
            };
            match input {
                Some(Input::Request(request, reply)) => self.request(request, reply),
                Some(Input::Event(event)) => self.handle(event),
                Some(Input::Completed(event)) => {
                    if let Some(op) = completed_op(&event) {
                        self.operations.remove(&op);
                    }
                    self.handle(event);
                }
                Some(Input::Wake) | None => {}
            }
            self.fire_due();
        }
    }

    fn fire_due(&mut self) {
        loop {
            let now = self.clock.now();
            let due = self
                .timers
                .iter()
                .filter(|(_, at)| **at <= now)
                .min_by_key(|(id, at)| (**at, **id))
                .map(|(id, _)| *id);
            let Some(timer) = due else {
                return;
            };
            self.timers.remove(&timer);
            self.handle(DeviceEvent::Timer(timer));
            if self.exited {
                return;
            }
        }
    }

    fn request(&mut self, request: Request, reply: Sender<ReplyOutcome>) {
        let id = ReplyId(self.next_reply);
        self.next_reply += 1;
        self.replies.insert(id, reply);
        let event = match request {
            Request::Select(device) => DeviceEvent::Select { device, reply: id },
            Request::SetSettings(settings, origin) => DeviceEvent::SetSettings {
                origin,
                settings,
                reply: id,
            },
            Request::Remove(configuration) => DeviceEvent::RemoveConfiguration {
                configuration,
                reply: id,
            },
            Request::Shutdown => DeviceEvent::Shutdown { reply: id },
        };
        self.handle(event);
    }

    fn handle(&mut self, event: DeviceEvent) {
        let actions = self.machine.handle(self.clock.now(), event);
        for action in actions {
            self.execute(action);
        }
    }

    fn answer(&mut self, reply: ReplyId, outcome: ReplyOutcome) {
        if let Some(sender) = self.replies.remove(&reply) {
            let _ = sender.send(outcome);
        }
    }

    fn execute(&mut self, action: DeviceAction) {
        match action {
            DeviceAction::Schedule { timer, at } => {
                self.timers.insert(timer, at);
            }
            DeviceAction::CancelTimer { timer } => {
                self.timers.remove(&timer);
            }
            DeviceAction::CancelOperation { op } => {
                if let Some(control) = self.operations.get(&op.0) {
                    control.cancel();
                }
            }
            DeviceAction::ApplySettings { settings, reply } => {
                let outcome = self.link.apply_settings(&settings).map_err(|error| {
                    self.diagnostics.record(
                        Severity::Warning,
                        "wheel-lifecycle",
                        format!("runtime settings were not applied: {error}"),
                    );
                    ResultCode::Timeout
                });
                self.answer(reply, ReplyOutcome::Settings(outcome));
            }
            DeviceAction::Reply { reply, outcome } => self.answer(reply, outcome),
            DeviceAction::Publish => {
                let snapshot = self.machine.snapshot().clone();
                let ready = snapshot.ready;
                // The link learns about readiness before anyone can observe it
                // in the snapshot (and so before any reply that follows).
                if ready != self.last_ready {
                    self.last_ready = ready;
                    self.link.device_ready_changed(ready);
                }
                self.shared.publish(snapshot);
            }
            DeviceAction::Exit => self.exited = true,
            operation => {
                let Some(op) = operation.operation() else {
                    return;
                };
                let control = Arc::new(OpControl::default());
                self.operations.insert(op.0, Arc::clone(&control));
                if self.work.send((operation, control)).is_err() {
                    self.operations.remove(&op.0);
                    self.diagnostics.record(
                        Severity::Error,
                        "wheel-lifecycle",
                        "the HID worker thread has stopped".to_owned(),
                    );
                }
            }
        }
    }
}

fn completed_op(event: &DeviceEvent) -> Option<u64> {
    match event {
        DeviceEvent::Scanned { op, .. }
        | DeviceEvent::CalibrationDone { op, .. }
        | DeviceEvent::ModeSwitchDone { op, .. }
        | DeviceEvent::AttachDone { op, .. }
        | DeviceEvent::DetachDone { op, .. } => Some(op.0),
        _ => None,
    }
}
