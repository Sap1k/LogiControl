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
//! - the *notification* thread forwards device-change notifications into
//!   the driver's channel (the notification source sends into a channel of
//!   its own type).
//!
//! The driver never blocks on HID, so a selection, a rescan or shutdown is
//! always processed promptly; it cancels the worker's operation through its
//! cancel token and the open transport's canceller.
//!
//! Shutdown: the machine detaches the wheel (StopAll last) and exits; the
//! driver thread then closes its channel, ends the notification
//! subscription and wakes the forwarder (whose next forward fails), drops the
//! worker's channel (the worker is idle by then: the machine exits only
//! after the last operation ended), and joins both threads.
//! [`DeviceManagerHandle::shutdown`] joins the driver thread, so no device
//! thread outlives it.

use crate::executor::{Executor, HidBackend, OpControl};
use crate::link::{AttachId, OutputLink, WheelConfigResolver};
use crate::machine::{
    DeviceAction, DeviceEvent, DeviceMachine, OpId, ReplyId, ReplyOutcome, SelectResult,
    SettingsOrigin,
};
use crate::options::DeviceOptions;
use crate::router::{Routed, Router};
use crate::snapshot::DeviceSnapshot;
use logicontrol_common::{
    Clock, ConfigurationId, DeviceId, DiagnosticSink, Severity, ignore_poison, lock,
};
use logicontrol_hid::{HidDeviceChange, HidNotificationSource};
use logicontrol_protocol::RuntimeSettings;
use logicontrol_protocol::ipc::ResultCode;
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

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

/// The published snapshot, and a condition variable signalled with every
/// new one.
struct Shared {
    snapshot: Mutex<Arc<DeviceSnapshot>>,
    changed: Condvar,
}

impl Shared {
    fn publish(&self, snapshot: DeviceSnapshot) {
        *lock(&self.snapshot) = Arc::new(snapshot);
        self.changed.notify_all();
    }

    fn current(&self) -> Arc<DeviceSnapshot> {
        Arc::clone(&lock(&self.snapshot))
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
        let Some(driver) = lock(&self.driver).take() else {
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
            snapshot: Mutex::new(Arc::new(DeviceSnapshot::initial())),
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

    /// The current snapshot.
    pub fn snapshot(&self) -> Arc<DeviceSnapshot> {
        self.inner.shared.current()
    }

    /// The current snapshot revision.
    pub fn revision(&self) -> u64 {
        lock(&self.inner.shared.snapshot).revision
    }

    /// Waits up to `timeout` for the revision to exceed `since`; returns the
    /// revision then current.
    pub fn wait_for_change(&self, since: u64, timeout: Duration) -> u64 {
        let shared = &self.inner.shared;
        let (snapshot, _) = ignore_poison(shared.changed.wait_timeout_while(
            lock(&shared.snapshot),
            timeout,
            |snapshot| snapshot.revision <= since,
        ));
        snapshot.revision
    }

    /// Whether a provider may bind to `device_path` (see
    /// [`DeviceStatus::can_bind`](crate::DeviceStatus::can_bind)).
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
        lock(&self.inner.driver)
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
    router: Router,
    diagnostics: Arc<dyn DiagnosticSink>,
    shared: Arc<Shared>,
    replies: HashMap<ReplyId, Sender<ReplyOutcome>>,
    next_reply: u64,
    work: Sender<(DeviceAction, Arc<OpControl>)>,
    operations: HashMap<OpId, Arc<OpControl>>,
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

    // The forwarder blocks on the change channel. It ends when forwarding
    // fails, which happens once the driver has dropped `receiver`; a change
    // sent through `wake_forwarder` after that guarantees it gets there.
    let (change_sender, change_receiver) = mpsc::channel::<HidDeviceChange>();
    let wake_forwarder = change_sender.clone();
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
    let forwarder_input = input.clone();
    let forwarder = std::thread::Builder::new()
        .name("logicontrol-devices-notify".to_owned())
        .spawn(move || {
            for change in change_receiver {
                let event = match change {
                    HidDeviceChange::RescanRequired => DeviceEvent::Rescan,
                };
                if forwarder_input.send(Input::Event(event)).is_err() {
                    break;
                }
            }
        })
        .ok();
    drop(input);

    let mut driver = Driver {
        machine,
        clock: config.clock,
        router: Router::new(config.link, Arc::clone(&config.diagnostics)),
        diagnostics: config.diagnostics,
        shared,
        replies: HashMap::new(),
        next_reply: 1,
        work,
        operations: HashMap::new(),
        exited: false,
    };
    driver.handle(DeviceEvent::ScanNow);
    driver.run(&receiver);

    drop(receiver);
    drop(subscription);
    let _ = wake_forwarder.send(HidDeviceChange::RescanRequired);
    drop(wake_forwarder);
    drop(driver);
    let _ = worker.join();
    if let Some(forwarder) = forwarder {
        let _ = forwarder.join();
    }
}

impl Driver {
    fn run(&mut self, receiver: &Receiver<Input>) {
        while !self.exited {
            let input = match self.router.next_due() {
                Some(at) => {
                    let wait = (at - self.clock.now()).to_duration();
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
                    if let Some(op) = event.completed_operation() {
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
        while !self.exited {
            let Some((timer, _)) = self.router.take_due(self.clock.now()) else {
                return;
            };
            self.handle(DeviceEvent::Timer(timer));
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

    fn execute(&mut self, action: DeviceAction) {
        let Some(routed) = self.router.route(action, self.machine.snapshot()) else {
            return;
        };
        match routed {
            Routed::Reply { reply, outcome } => {
                if let Some(sender) = self.replies.remove(&reply) {
                    let _ = sender.send(outcome);
                }
            }
            Routed::Publish => self.shared.publish(self.machine.snapshot().clone()),
            Routed::Exit => self.exited = true,
            Routed::Cancel(op) => {
                if let Some(control) = self.operations.get(&op) {
                    control.cancel();
                }
            }
            Routed::Start(op, operation) => {
                let control = Arc::new(OpControl::default());
                self.operations.insert(op, Arc::clone(&control));
                if self.work.send((*operation, control)).is_err() {
                    self.operations.remove(&op);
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
