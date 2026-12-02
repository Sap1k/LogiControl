// SPDX-License-Identifier: GPL-3.0-or-later

//! Building, running and stopping the broker.
//!
//! # Start order ([`start`])
//!
//! 1. Bind the provider pipe, then the control pipe, each with
//!    `FILE_FLAG_FIRST_PIPE_INSTANCE`. Either failing with "already exists"
//!    is [`StartError::AlreadyRunning`]; nothing else has been touched yet, so
//!    a second broker never opens the store or a HID device.
//! 2. Create the data and log directories; start the diagnostic buffer
//!    (`<data>\logs\broker.log`).
//! 3. Open the profile store (`<data>\profiles.v2.json`).
//! 4. Start the 500 Hz runtime with a `Coordinator` whose settings policy reads
//!    the store. With soft stop enabled, turn the coordinator's range lock on.
//! 5. Start the event thread (runtime and coordinator events).
//! 6. Spawn the device manager with the output link and the store resolver;
//!    its first scan may attach a wheel right away.
//! 7. Start the two accept threads. Clients can connect from here on.
//!
//! # Shutdown order ([`HostHandle::shutdown`])
//!
//! 1. Stop accepting (both accept threads joined, listeners closed).
//! 2. Cancel every open connection and join its thread; each provider
//!    connection closes its coordinator session (StopAll if it owned the
//!    wheel), each control connection releases its force test and monitor.
//! 3. `stop_all_and_drain`: StopAll published and confirmed written.
//! 4. Stop the input monitor and the steering feed (the sink is cleared).
//! 5. `DeviceManagerHandle::shutdown`: detach with effect reset; the runtime's
//!    StopAll barrier, then the pump's final StopAll, then the transport is
//!    closed. Nothing is written after that: the runtime no longer has an output.
//! 6. Join steering-feed threads left behind by a hung reader.
//! 7. `RuntimeHandle::shutdown` (the runtime thread is joined).
//! 8. Stop and join the event thread.
//! 9. Flush the diagnostic log.
//!
//! Shutdown always runs on a dedicated thread (so a control `Shutdown`
//! request, which arrives on a connection thread, can trigger it); callers of
//! [`HostHandle::shutdown`] join that thread. It is idempotent.

use crate::config::{HostConfig, RuntimeTiming, SoftStop, SteeringSink};
use crate::events;
use crate::input::InputMonitor;
use crate::link::{FanOut, RuntimeLink, RuntimeSteering, SteeringSetup, StoreResolver};
use crate::policy::StorePolicy;
use crate::service::{
    BrokerFacts, ConnectionRegistry, ControlSessionIds, DeviceView, RateLimiter, RuntimeAccess,
    Service,
};
use crate::threads::{ThreadCounters, ThreadKind};
use logicontrol_common::{CancelToken, DiagnosticSink, Severity};
use logicontrol_common::{ignore_poison, lock};
use logicontrol_devices::{DeviceManagerConfig, DeviceManagerHandle, DeviceSnapshot, HidBackend};
use logicontrol_engine::{Coordinator, GlobalStatus};
use logicontrol_ipc::{AcceptError, BindError, InstanceName, Listener, PipeName};
use logicontrol_protocol::control::DiagnosticEntry;
use logicontrol_protocol::ipc::Role;
use logicontrol_runtime::{RuntimeError, RuntimeOptions, RuntimeTelemetry};
use logicontrol_store::{
    DiagnosticBuffer, DiagnosticOptions, ProfileStore, RandomIds, StoreError, StoreOptions,
};
use std::fmt;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Why [`start`] failed.
#[derive(Debug)]
pub enum StartError {
    /// Another broker owns one of the pipes (the broker exits with code 3).
    AlreadyRunning,
    /// A pipe could not be named or created.
    Pipe(String),
    /// The data or log directory could not be created.
    DataDirectory(std::io::Error),
    /// The profile store could not be opened without risking data.
    Store(StoreError),
    /// The effect runtime could not start.
    Runtime(RuntimeError),
    /// A thread could not be spawned.
    Thread(std::io::Error),
}

impl fmt::Display for StartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("another LogiControl broker is already running"),
            Self::Pipe(detail) => write!(f, "the broker pipes could not be created: {detail}"),
            Self::DataDirectory(error) => {
                write!(f, "the data directory could not be created: {error}")
            }
            Self::Store(error) => write!(f, "the profile store could not be opened: {error}"),
            Self::Runtime(error) => write!(f, "the effect runtime could not start: {error}"),
            Self::Thread(error) => write!(f, "a broker thread could not start: {error}"),
        }
    }
}

impl std::error::Error for StartError {}

/// Why the host is shutting down.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ShutdownReason {
    /// [`HostHandle::shutdown`] was called (or the handle dropped).
    Requested,
    /// A control client sent `Shutdown` with this reason text.
    ControlRequest(String),
}

/// Thread counters (spawned and exited) for the threads this crate owns.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ThreadStats {
    pub accept_spawned: u64,
    pub accept_exited: u64,
    pub connection_spawned: u64,
    pub connection_exited: u64,
    pub event_spawned: u64,
    pub event_exited: u64,
    pub input_monitor_spawned: u64,
    pub input_monitor_exited: u64,
    pub steering_feed_spawned: u64,
    pub steering_feed_exited: u64,
}

impl ThreadStats {
    /// Threads spawned and not yet exited (the shutdown thread excluded).
    pub fn live(&self) -> u64 {
        (self.accept_spawned
            + self.connection_spawned
            + self.event_spawned
            + self.input_monitor_spawned
            + self.steering_feed_spawned)
            .saturating_sub(
                self.accept_exited
                    + self.connection_exited
                    + self.event_exited
                    + self.input_monitor_exited
                    + self.steering_feed_exited,
            )
    }
}

/// Where the host is in its life; it only moves forward.
enum ShutdownState {
    /// No shutdown was requested.
    Running,
    /// The ordered shutdown is running.
    ShuttingDown {
        reason: ShutdownReason,
        /// The shutdown thread, until a caller of `shutdown_and_join` takes
        /// it to join it; `None` when the shutdown runs inline.
        worker: Option<JoinHandle<()>>,
    },
    /// The ordered shutdown has completed.
    Stopped {
        reason: ShutdownReason,
        /// As in `ShuttingDown`: the thread may still be finishing.
        worker: Option<JoinHandle<()>>,
    },
}

impl ShutdownState {
    /// Why the shutdown was requested; `None` while running.
    fn reason(&self) -> Option<&ShutdownReason> {
        match self {
            Self::Running => None,
            Self::ShuttingDown { reason, .. } | Self::Stopped { reason, .. } => Some(reason),
        }
    }

    fn is_stopped(&self) -> bool {
        matches!(self, Self::Stopped { .. })
    }

    /// Takes the shutdown thread's handle, to join it.
    fn take_worker(&mut self) -> Option<JoinHandle<()>> {
        match self {
            Self::Running => None,
            Self::ShuttingDown { worker, .. } | Self::Stopped { worker, .. } => worker.take(),
        }
    }
}

struct HostInner {
    service: Arc<Service>,
    devices: DeviceManagerHandle,
    provider_pipe: PipeName,
    control_pipe: PipeName,
    accept_token: CancelToken,
    accept_threads: Mutex<Vec<JoinHandle<()>>>,
    event_stop: CancelToken,
    event_thread: Mutex<Option<JoinHandle<()>>>,
    shutdown: Mutex<ShutdownState>,
    shutdown_changed: Condvar,
}

impl HostInner {
    /// Records the request and starts the shutdown thread (once).
    fn request_shutdown(self: &Arc<Self>, reason: ShutdownReason) {
        let mut state = lock(&self.shutdown);
        if !matches!(*state, ShutdownState::Running) {
            return;
        }
        *state = ShutdownState::ShuttingDown {
            reason,
            worker: None,
        };
        self.shutdown_changed.notify_all();
        let inner = Arc::clone(self);
        let spawned =
            self.service
                .counters
                .spawn(ThreadKind::Shutdown, "logicontrol-shutdown", move || {
                    inner.run_shutdown()
                });
        match spawned {
            Ok(thread) => {
                if let ShutdownState::ShuttingDown { worker, .. } = &mut *state {
                    *worker = Some(thread);
                }
            }
            Err(error) => {
                // Run it here rather than not at all.
                drop(state);
                self.service.log(
                    Severity::Error,
                    "lifecycle",
                    format!("the shutdown thread could not start ({error}); shutting down inline"),
                );
                self.run_shutdown();
            }
        }
    }

    fn run_shutdown(&self) {
        let service = &self.service;
        service.log(Severity::Info, "lifecycle", "broker shutting down");
        // 1. Stop accepting.
        self.accept_token.cancel();
        for thread in std::mem::take(&mut *lock(&self.accept_threads)) {
            let _ = thread.join();
        }
        // 2. End every connection (sessions closed, force tests released).
        service.connections.close_all();
        // 3. StopAll, confirmed.
        if !service.is_faulted() {
            match service
                .runtime
                .handle()
                .stop_all_and_drain(service.options.drain_timeout)
            {
                Ok(outcome) => service.log(
                    Severity::Info,
                    "lifecycle",
                    format!("output drained: {outcome:?}"),
                ),
                Err(error) => service.log(
                    Severity::Warning,
                    "lifecycle",
                    format!("the StopAll drain did not complete: {error}"),
                ),
            }
        }
        // 4. Input readers.
        service.monitor.stop_all();
        service.link.stop_steering_feed();
        // 5. Detach (StopAll last, transport closed).
        self.devices.shutdown();
        // 6. Readers left behind by a hung read.
        service.link.join_orphans();
        // 7. The runtime thread.
        let outcome = service.runtime.handle().shutdown();
        service.log(
            Severity::Info,
            "lifecycle",
            format!("effect runtime stopped: {outcome:?}"),
        );
        // 8. The event thread.
        self.event_stop.cancel();
        if let Some(thread) = lock(&self.event_thread).take() {
            let _ = thread.join();
        }
        lock(&service.internal).take();
        // 9. Diagnostics.
        service.log(Severity::Info, "lifecycle", "broker stopped");
        let _ = service.diagnostics.flush();
        let mut state = lock(&self.shutdown);
        if let ShutdownState::ShuttingDown { reason, worker } =
            std::mem::replace(&mut *state, ShutdownState::Running)
        {
            *state = ShutdownState::Stopped { reason, worker };
        }
        self.shutdown_changed.notify_all();
    }

    fn shutdown_and_join(self: &Arc<Self>) {
        self.request_shutdown(ShutdownReason::Requested);
        let worker = lock(&self.shutdown).take_worker();
        if let Some(worker) = worker {
            let _ = worker.join();
        }
        let state = lock(&self.shutdown);
        drop(ignore_poison(
            self.shutdown_changed
                .wait_while(state, |state| !state.is_stopped()),
        ));
    }
}

/// The running broker. Dropping it shuts it down.
pub struct HostHandle {
    inner: Arc<HostInner>,
}

impl fmt::Debug for HostHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostHandle")
            .field("provider_pipe", &self.inner.provider_pipe.as_str())
            .field("control_pipe", &self.inner.control_pipe.as_str())
            .finish_non_exhaustive()
    }
}

impl HostHandle {
    /// Ordered shutdown (see the module docs). Idempotent; returns when every
    /// thread has been joined.
    pub fn shutdown(&self) {
        self.inner.shutdown_and_join();
    }

    /// Blocks until shutdown is requested (a control `Shutdown` or
    /// [`Self::shutdown`]) and returns why. Call [`Self::shutdown`] afterwards
    /// to wait for it to finish.
    pub fn wait(&self) -> ShutdownReason {
        let state = lock(&self.inner.shutdown);
        let state = ignore_poison(
            self.inner
                .shutdown_changed
                .wait_while(state, |state| state.reason().is_none()),
        );
        state.reason().cloned().unwrap_or(ShutdownReason::Requested)
    }

    /// As [`Self::wait`], giving up after `timeout`.
    pub fn wait_timeout(&self, timeout: Duration) -> Option<ShutdownReason> {
        let state = lock(&self.inner.shutdown);
        let (state, _) = ignore_poison(self.inner.shutdown_changed.wait_timeout_while(
            state,
            timeout,
            |state| state.reason().is_none(),
        ));
        state.reason().cloned()
    }

    /// Whether the ordered shutdown has completed.
    pub fn is_shut_down(&self) -> bool {
        lock(&self.inner.shutdown).is_stopped()
    }

    pub fn provider_pipe(&self) -> &PipeName {
        &self.inner.provider_pipe
    }

    pub fn control_pipe(&self) -> &PipeName {
        &self.inner.control_pipe
    }

    /// The IPC instance name, if any.
    pub fn instance(&self) -> Option<&InstanceName> {
        self.inner.provider_pipe.instance()
    }

    /// The diagnostic buffer, newest first.
    pub fn diagnostics(&self) -> Vec<DiagnosticEntry> {
        self.inner.service.diagnostics.snapshot()
    }

    /// The profile store (read-only use in tests and the broker binary).
    pub fn profile_store(&self) -> &ProfileStore {
        &self.inner.service.store
    }

    /// The current device snapshot.
    pub fn device_snapshot(&self) -> Arc<DeviceSnapshot> {
        self.inner.devices.snapshot()
    }

    /// Waits up to `timeout` until `predicate` holds for the device snapshot.
    pub fn wait_for_devices(
        &self,
        timeout: Duration,
        mut predicate: impl FnMut(&DeviceSnapshot) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let snapshot = self.inner.devices.snapshot();
            if predicate(&snapshot) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            self.inner
                .devices
                .wait_for_change(snapshot.revision, remaining);
        }
    }

    /// The cached coordinator status (what `GetOverview` reports).
    pub fn cached_status(&self) -> GlobalStatus {
        self.inner.service.runtime.view().status
    }

    /// Runs a read-only query on the coordinator (runtime thread).
    pub fn query_coordinator<R: Send + 'static>(
        &self,
        query: impl FnOnce(&Coordinator) -> R + Send + 'static,
    ) -> Result<R, RuntimeError> {
        self.inner
            .service
            .runtime
            .call(self.inner.service.options.cleanup_timeout, move |c, _| {
                query(c)
            })
    }

    /// Runtime counters.
    pub fn runtime_telemetry(&self) -> RuntimeTelemetry {
        self.inner.service.runtime.handle().telemetry()
    }

    /// Whether the runtime has faulted (new provider sessions are refused).
    pub fn is_runtime_faulted(&self) -> bool {
        self.inner.service.is_faulted()
    }

    /// Thread counters for the threads this crate owns.
    pub fn thread_stats(&self) -> ThreadStats {
        let counters = &self.inner.service.counters;
        ThreadStats {
            accept_spawned: counters.spawned(ThreadKind::Accept),
            accept_exited: counters.exited(ThreadKind::Accept),
            connection_spawned: counters.spawned(ThreadKind::Connection),
            connection_exited: counters.exited(ThreadKind::Connection),
            event_spawned: counters.spawned(ThreadKind::Event),
            event_exited: counters.exited(ThreadKind::Event),
            input_monitor_spawned: counters.spawned(ThreadKind::InputMonitor),
            input_monitor_exited: counters.exited(ThreadKind::InputMonitor),
            steering_feed_spawned: counters.spawned(ThreadKind::SteeringFeed),
            steering_feed_exited: counters.exited(ThreadKind::SteeringFeed),
        }
    }

    /// Open pipe connections.
    pub fn open_connections(&self) -> usize {
        self.inner.service.connections.open_count()
    }

    /// Test-only: makes the runtime thread panic inside a command, which is
    /// the runtime's internal-failure path (fail-safe StopAll, `RuntimeFaulted`).
    #[doc(hidden)]
    pub fn inject_runtime_panic(&self) {
        let _ = self.inner.service.runtime.handle().invoke(
            |_: &mut Coordinator, _| -> () { panic!("injected runtime fault (test hook)") },
            Duration::from_secs(5),
        );
    }
}

impl Drop for HostHandle {
    fn drop(&mut self) {
        self.inner.shutdown_and_join();
    }
}

fn bind(name: &PipeName) -> Result<Listener, StartError> {
    Listener::bind_first(name).map_err(|error| match error {
        BindError::AlreadyRunning => StartError::AlreadyRunning,
        BindError::Io(error) => StartError::Pipe(error.to_string()),
    })
}

fn accept_loop(service: Arc<Service>, mut listener: Listener, role: Role, token: CancelToken) {
    let handler: fn(&Arc<Service>, logicontrol_ipc::ServerConnection) = match role {
        Role::Provider => crate::provider::run,
        Role::Control => crate::control::run,
    };
    loop {
        match listener.accept(&token) {
            Ok(connection) => service
                .connections
                .spawn(&service, connection, role, handler),
            Err(AcceptError::Cancelled) => return,
            Err(AcceptError::Io(error)) => {
                service.log_violation(format!(
                    "accepting on the {} pipe failed: {error}",
                    role.pipe_suffix()
                ));
                if token.wait_timeout(service.options.accept_retry_delay) {
                    return;
                }
            }
        }
    }
}

/// Builds and starts the broker (see the module docs for the order).
pub fn start(config: HostConfig) -> Result<HostHandle, StartError> {
    let HostConfig {
        hid,
        fake_hid,
        instance,
        data_directory,
        clock,
        wall_clock,
        version_info,
        system_info,
        soft_stop,
        runtime_timing,
        build_id,
        executable_path,
        options,
    } = config;
    let soft_stop_enabled = soft_stop.is_enabled();

    // 1. Single-instance guard: both pipes before anything else.
    let provider_pipe = PipeName::for_current_user(Role::Provider, instance.as_ref())
        .map_err(|e| StartError::Pipe(e.to_string()))?;
    let control_pipe = PipeName::for_current_user(Role::Control, instance.as_ref())
        .map_err(|e| StartError::Pipe(e.to_string()))?;
    let provider_listener = bind(&provider_pipe)?;
    let control_listener = bind(&control_pipe)?;

    // 2. Directories and diagnostics.
    let log_directory: PathBuf = data_directory.join("logs");
    std::fs::create_dir_all(&log_directory).map_err(StartError::DataDirectory)?;
    let diagnostics = Arc::new(DiagnosticBuffer::new(DiagnosticOptions::new(
        Some(log_directory.clone()),
        Arc::clone(&wall_clock),
    )));
    let sink: Arc<dyn DiagnosticSink> = diagnostics.clone();

    // 3. Profile store.
    let store = Arc::new(
        ProfileStore::open(
            &data_directory,
            StoreOptions {
                clock: Arc::clone(&wall_clock),
                ids: Arc::new(RandomIds),
                diagnostics: Arc::clone(&sink),
            },
        )
        .map_err(StartError::Store)?,
    );

    // 4. Runtime.
    let devices_view = Arc::new(DeviceView::default());
    let coordinator = Coordinator::new(Box::new(StorePolicy::new(
        Arc::clone(&store),
        Arc::clone(&devices_view),
    )));
    let runtime_options = RuntimeOptions {
        raise_priority: options.raise_priority,
        shutdown_flush_timeout: options.runtime_shutdown_flush_timeout,
        ..RuntimeOptions::default()
    };
    let runtime = match runtime_timing {
        RuntimeTiming::Production => {
            logicontrol_runtime::start_default(coordinator, runtime_options)
        }
        RuntimeTiming::Custom { clock, timer } => {
            logicontrol_runtime::start(coordinator, clock, timer, runtime_options)
        }
    }
    .map_err(StartError::Runtime)?;
    let runtime = Arc::new(RuntimeAccess::new(runtime));
    let started = if soft_stop_enabled {
        runtime.call(options.cleanup_timeout, |c, _| {
            c.set_range_lock_enabled(true)
        })
    } else {
        runtime.refresh(options.cleanup_timeout)
    };
    if let Err(error) = started {
        runtime.handle().shutdown();
        return Err(StartError::Runtime(error));
    }

    let counters = Arc::new(ThreadCounters::default());
    let steering = match soft_stop {
        SoftStop::Off => None,
        SoftStop::On { observer } => {
            let mut sinks: Vec<Arc<dyn SteeringSink>> =
                vec![Arc::new(RuntimeSteering(runtime.handle().steering_input()))];
            sinks.extend(observer);
            Some(SteeringSetup {
                reader: Arc::clone(&hid.input),
                sink: Arc::new(FanOut(sinks)),
            })
        }
    };
    let link = Arc::new(RuntimeLink::new(
        Arc::clone(&runtime),
        Arc::clone(&clock),
        Arc::clone(&diagnostics),
        Arc::clone(&counters),
        &options,
        steering,
    ));
    let monitor = InputMonitor::new(
        Arc::clone(&hid.input),
        options.input_read_timeout,
        options.input_idle_pause,
    );
    let facts = BrokerFacts {
        executable_path: executable_path
            .or_else(|| std::env::current_exe().ok())
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        profile_store_path: store.storage_path().display().to_string(),
        log_directory: log_directory.display().to_string(),
        build_id,
        fake_hid,
        soft_stop_enabled,
    };
    let (internal_sender, internal_receiver) = mpsc::channel();
    let device_options = options.device;
    let service = Arc::new(Service {
        runtime: Arc::clone(&runtime),
        devices: Arc::clone(&devices_view),
        store: Arc::clone(&store),
        diagnostics: Arc::clone(&diagnostics),
        link: Arc::clone(&link),
        monitor,
        wall_clock,
        version_info,
        system_info,
        options,
        facts,
        counters: Arc::clone(&counters),
        connections: ConnectionRegistry::default(),
        overview: Mutex::default(),
        application_names: Mutex::default(),
        fault: OnceLock::new(),
        host_latched: AtomicBool::new(false),
        internal: Mutex::new(Some(internal_sender)),
        violations: Mutex::new(RateLimiter::new()),
        control_sessions: ControlSessionIds::default(),
        shutdown_hook: OnceLock::new(),
    });

    // 5. Event thread.
    let event_stop = CancelToken::new();
    let event_thread = {
        let service = Arc::clone(&service);
        let events = runtime.handle().events();
        let stop = event_stop.clone();
        counters.spawn(ThreadKind::Event, "logicontrol-events", move || {
            events::run(service, events, internal_receiver, stop)
        })
    };
    let event_thread = match event_thread {
        Ok(thread) => thread,
        Err(error) => {
            runtime.handle().shutdown();
            return Err(StartError::Thread(error));
        }
    };

    // 6. Device manager.
    let devices = DeviceManagerHandle::spawn(DeviceManagerConfig {
        options: device_options,
        backend: HidBackend {
            enumerator: hid.enumerator,
            transports: hid.transports,
            calibration: hid.calibration,
        },
        notifications: hid.notifications,
        link: link.clone(),
        resolver: Arc::new(StoreResolver::new(
            Arc::clone(&store),
            Arc::clone(&diagnostics),
        )),
        diagnostics: sink,
        clock,
    });
    let devices = match devices {
        Ok(devices) => devices,
        Err(error) => {
            runtime.handle().shutdown();
            event_stop.cancel();
            let _ = event_thread.join();
            return Err(StartError::Thread(error));
        }
    };
    devices_view.set(devices.clone());

    let inner = Arc::new(HostInner {
        service: Arc::clone(&service),
        devices,
        provider_pipe,
        control_pipe,
        accept_token: CancelToken::new(),
        accept_threads: Mutex::new(Vec::new()),
        event_stop,
        event_thread: Mutex::new(Some(event_thread)),
        shutdown: Mutex::new(ShutdownState::Running),
        shutdown_changed: Condvar::new(),
    });
    let weak: Weak<HostInner> = Arc::downgrade(&inner);
    let _ = service.shutdown_hook.set(Box::new(move |reason| {
        if let Some(inner) = weak.upgrade() {
            inner.request_shutdown(ShutdownReason::ControlRequest(reason));
        }
    }));
    let handle = HostHandle { inner };

    // 7. Accept threads.
    for (listener, role) in [
        (provider_listener, Role::Provider),
        (control_listener, Role::Control),
    ] {
        let service = Arc::clone(&service);
        let token = handle.inner.accept_token.clone();
        let name = format!("logicontrol-accept-{}", role.pipe_suffix());
        match counters.spawn(ThreadKind::Accept, &name, move || {
            accept_loop(service, listener, role, token)
        }) {
            Ok(thread) => lock(&handle.inner.accept_threads).push(thread),
            // Dropping the handle shuts everything started so far down.
            Err(error) => return Err(StartError::Thread(error)),
        }
    }
    service.log(
        Severity::Info,
        "lifecycle",
        format!(
            "broker {} started (fake HID: {fake_hid}, soft stop: {soft_stop_enabled})",
            env!("CARGO_PKG_VERSION")
        ),
    );
    Ok(handle)
}
