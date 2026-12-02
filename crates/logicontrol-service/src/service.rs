// SPDX-License-Identifier: GPL-3.0-or-later

//! State shared by every service thread.
//!
//! # Cached runtime status
//!
//! `GetOverview` is polled every second and must not cost a runtime command.
//! Every command the service issues goes through [`RuntimeAccess::call`],
//! which captures the coordinator's [`GlobalStatus`], runtime settings and
//! owner executable on the runtime thread in the same command and stores them
//! in a cache (ordered by a sequence number taken on the runtime thread, so an
//! older capture never overwrites a newer one). Changes the coordinator makes
//! on its own (lease expiry, an owner going idle, the force-test lease) emit a
//! `CoordinatorEvent`, and the event thread refreshes the cache after every
//! batch of such events. The overview therefore reads only memory.

use crate::config::HostOptions;
use crate::failure::Failure;
use crate::input::InputMonitor;
use crate::link::RuntimeLink;
use crate::overview::OverviewTracker;
use crate::system_info::SystemInfo;
use crate::threads::{ThreadCounters, ThreadKind};
use logicontrol_common::{DiagnosticSink, Micros, SessionId, Severity, lock, panic_text};
use logicontrol_devices::{DeviceManagerHandle, DeviceSnapshot};
use logicontrol_engine::{Coordinator, GlobalStatus};
use logicontrol_ipc::{ConnectionCanceller, ServerConnection};
use logicontrol_protocol::RuntimeSettings;
use logicontrol_protocol::ipc::Role;
use logicontrol_runtime::{RuntimeError, RuntimeHandle};
use logicontrol_store::{DiagnosticBuffer, ProfileStore, VersionInfoSource, WallClock};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// What the overview needs from the coordinator.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RuntimeView {
    pub status: GlobalStatus,
    pub settings: RuntimeSettings,
    pub owner_executable: Option<String>,
    pub range_lock_enabled: bool,
}

impl RuntimeView {
    fn capture(coordinator: &Coordinator) -> Self {
        Self {
            status: coordinator.global_status(),
            settings: coordinator.runtime_settings(),
            owner_executable: coordinator.owner_executable_path().map(str::to_owned),
            range_lock_enabled: coordinator.is_range_lock_enabled(),
        }
    }

    fn initial() -> Self {
        Self::capture(&Coordinator::default())
    }
}

struct StatusCache {
    sequence: u64,
    view: RuntimeView,
}

/// The runtime handle plus the cached status (see the module docs).
pub(crate) struct RuntimeAccess {
    runtime: RuntimeHandle<Coordinator>,
    sequence: Arc<AtomicU64>,
    cache: Mutex<StatusCache>,
}

impl RuntimeAccess {
    pub fn new(runtime: RuntimeHandle<Coordinator>) -> Self {
        Self {
            runtime,
            sequence: Arc::new(AtomicU64::new(0)),
            cache: Mutex::new(StatusCache {
                sequence: 0,
                view: RuntimeView::initial(),
            }),
        }
    }

    pub fn handle(&self) -> &RuntimeHandle<Coordinator> {
        &self.runtime
    }

    /// Runs `f` on the runtime thread and refreshes the status cache from the
    /// same command.
    pub fn call<R: Send + 'static>(
        &self,
        timeout: Duration,
        f: impl FnOnce(&mut Coordinator, Micros) -> R + Send + 'static,
    ) -> Result<R, RuntimeError> {
        let sequence = Arc::clone(&self.sequence);
        let (result, taken, view) = self.runtime.invoke(
            move |coordinator, now| {
                let result = f(coordinator, now);
                let taken = sequence.fetch_add(1, Ordering::SeqCst) + 1;
                (result, taken, RuntimeView::capture(coordinator))
            },
            timeout,
        )?;
        let mut cache = lock(&self.cache);
        if taken > cache.sequence {
            cache.sequence = taken;
            cache.view = view;
        }
        Ok(result)
    }

    /// Refreshes the cache (event thread, start-up).
    pub fn refresh(&self, timeout: Duration) -> Result<(), RuntimeError> {
        self.call(timeout, |_, _| ())
    }

    pub fn view(&self) -> RuntimeView {
        lock(&self.cache).view.clone()
    }
}

/// The device manager, set once it has been spawned. Reading the snapshot is
/// lock-free, so the settings policy may do it on the runtime thread.
///
/// Set after construction to break a construction cycle: the coordinator's
/// settings policy (and so the runtime, step 4 of `host::start`) needs the
/// device snapshot, while the device manager (step 6) needs an output link
/// to the already running runtime. Until it is set, the snapshot is the
/// initial one and nothing can be bound.
#[derive(Default)]
pub(crate) struct DeviceView(OnceLock<DeviceManagerHandle>);

impl DeviceView {
    pub fn set(&self, handle: DeviceManagerHandle) {
        let _ = self.0.set(handle);
    }

    pub fn get(&self) -> Option<&DeviceManagerHandle> {
        self.0.get()
    }

    pub fn snapshot(&self) -> Arc<DeviceSnapshot> {
        match self.0.get() {
            Some(handle) => handle.snapshot(),
            None => Arc::new(DeviceSnapshot::initial()),
        }
    }

    pub fn can_bind(&self, path: &str) -> bool {
        self.0.get().is_some_and(|handle| handle.can_bind(path))
    }
}

/// Work the event thread does on behalf of connection threads (it may block
/// on file I/O; connection threads and the runtime thread must not).
#[derive(Debug)]
pub(crate) enum InternalEvent {
    /// A provider session opened for this (normalised) executable.
    ProviderOpened { executable_path: String },
}

/// Open connections, so shutdown can cancel and join them.
#[derive(Default)]
pub(crate) struct ConnectionRegistry {
    inner: Mutex<RegistryInner>,
}

#[derive(Default)]
struct RegistryInner {
    closing: bool,
    next: u64,
    cancellers: HashMap<u64, (Role, ConnectionCanceller)>,
    threads: Vec<JoinHandle<()>>,
}

impl ConnectionRegistry {
    /// Registers the connection and runs `handler` on its own thread.
    pub fn spawn(
        &self,
        service: &Arc<Service>,
        connection: ServerConnection,
        role: Role,
        handler: fn(&Arc<Service>, ServerConnection),
    ) {
        let mut inner = lock(&self.inner);
        inner.threads.retain(|thread| !thread.is_finished());
        if inner.closing {
            drop(inner);
            drop(connection);
            return;
        }
        inner.next += 1;
        let id = inner.next;
        inner.cancellers.insert(id, (role, connection.canceller()));
        let thread_service = Arc::clone(service);
        let name = format!("logicontrol-{}-{id}", role.pipe_suffix());
        let spawned = service
            .counters
            .spawn(ThreadKind::Connection, &name, move || {
                let service = thread_service;
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    handler(&service, connection)
                }));
                if let Err(payload) = outcome {
                    service.diagnostics.record(
                        Severity::Error,
                        "ipc",
                        format!(
                            "a {} connection handler panicked: {}",
                            role.pipe_suffix(),
                            panic_text(payload.as_ref())
                        ),
                    );
                }
                lock(&service.connections.inner).cancellers.remove(&id);
            });
        match spawned {
            Ok(thread) => inner.threads.push(thread),
            Err(error) => {
                inner.cancellers.remove(&id);
                drop(inner);
                service.diagnostics.record(
                    Severity::Error,
                    "ipc",
                    format!("cannot start a connection thread: {error}"),
                );
            }
        }
    }

    /// Refuses new connections, cancels every open one and joins their threads.
    pub fn close_all(&self) {
        let threads = {
            let mut inner = lock(&self.inner);
            inner.closing = true;
            for (_, canceller) in inner.cancellers.values() {
                canceller.cancel();
            }
            std::mem::take(&mut inner.threads)
        };
        for thread in threads {
            let _ = thread.join();
        }
    }

    /// Cancels every open provider connection without joining (runtime fault).
    pub fn cancel_all_providers(&self) {
        let inner = lock(&self.inner);
        for (role, canceller) in inner.cancellers.values() {
            if *role == Role::Provider {
                canceller.cancel();
            }
        }
    }

    pub fn open_count(&self) -> usize {
        lock(&self.inner).cancellers.len()
    }
}

/// Logs protocol violations at most `LIMIT` times per window.
pub(crate) struct RateLimiter {
    window_start: Instant,
    count: u32,
    suppressed: u64,
}

impl RateLimiter {
    const WINDOW: Duration = Duration::from_secs(10);
    const LIMIT: u32 = 10;

    pub fn new() -> Self {
        Self {
            window_start: Instant::now(),
            count: 0,
            suppressed: 0,
        }
    }

    /// `Some(suppressed since the last logged event)` when this event may be logged.
    pub fn admit(&mut self) -> Option<u64> {
        if self.window_start.elapsed() >= Self::WINDOW {
            self.window_start = Instant::now();
            self.count = 0;
        }
        if self.count < Self::LIMIT {
            self.count += 1;
            Some(std::mem::take(&mut self.suppressed))
        } else {
            self.suppressed += 1;
            None
        }
    }
}

/// Static facts for `GetBrokerInfo`.
#[derive(Clone, Debug)]
pub(crate) struct BrokerFacts {
    pub executable_path: String,
    pub profile_store_path: String,
    pub log_directory: String,
    pub build_id: String,
    pub fake_hid: bool,
    pub soft_stop_enabled: bool,
}

/// Control session IDs live in their own range so they never collide with
/// provider session IDs (which the coordinator allocates from 1).
const CONTROL_SESSION_BASE: u64 = 1 << 62;

/// Issues control session IDs: `CONTROL_SESSION_BASE + 1` upwards, never
/// zero, never reused.
pub(crate) struct ControlSessionIds(AtomicU64);

impl Default for ControlSessionIds {
    fn default() -> Self {
        Self(AtomicU64::new(CONTROL_SESSION_BASE))
    }
}

impl ControlSessionIds {
    /// The next ID; `None` once the range is used up (the connection is
    /// then refused).
    pub fn next(&self) -> Option<SessionId> {
        let previous = self
            .0
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |last| {
                last.checked_add(1)
            })
            .ok()?;
        SessionId::new(previous.checked_add(1)?)
    }
}

/// Everything the connection, event and monitor threads share. Built once by
/// `host::start`.
pub(crate) struct Service {
    pub runtime: Arc<RuntimeAccess>,
    pub devices: Arc<DeviceView>,
    pub store: Arc<ProfileStore>,
    pub diagnostics: Arc<DiagnosticBuffer>,
    pub link: Arc<RuntimeLink>,
    pub monitor: InputMonitor,
    pub wall_clock: Arc<dyn WallClock>,
    pub version_info: Arc<dyn VersionInfoSource>,
    pub system_info: Arc<dyn SystemInfo>,
    pub options: HostOptions,
    pub facts: BrokerFacts,
    pub counters: Arc<ThreadCounters>,
    pub connections: ConnectionRegistry,
    pub overview: Mutex<OverviewTracker>,
    /// Product names of provider executables, keyed by normalised path
    /// (filled by the event thread).
    pub application_names: Mutex<HashMap<String, String>>,
    /// Why the runtime faulted; set once by the event thread on
    /// `RuntimeFaulted` and read lock-free by every connection.
    pub fault: OnceLock<String>,
    /// Emergency Stop requested but not confirmed by the runtime; treated as
    /// latched until a confirmed reset.
    pub host_latched: AtomicBool,
    /// Work for the event thread; taken (closed) at shutdown.
    pub internal: Mutex<Option<Sender<InternalEvent>>>,
    pub violations: Mutex<RateLimiter>,
    pub control_sessions: ControlSessionIds,
    /// Called (once) when a control `Shutdown` asks the host to stop. Set by
    /// `host::start` after the host itself exists, because the hook needs a
    /// (weak) reference to the host that owns this service.
    pub shutdown_hook: OnceLock<Box<dyn Fn(String) + Send + Sync>>,
}

impl Service {
    pub fn log(&self, severity: Severity, area: &'static str, message: impl Into<String>) {
        self.diagnostics.record(severity, area, message.into());
    }

    /// Whether the runtime has faulted (see [`Self::fault`]).
    pub fn is_faulted(&self) -> bool {
        self.fault.get().is_some()
    }

    pub fn post(&self, event: InternalEvent) {
        if let Some(sender) = lock(&self.internal).as_ref() {
            let _ = sender.send(event);
        }
    }

    /// Runs a command for a request with the request timeout.
    pub fn call<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Coordinator, Micros) -> R + Send + 'static,
    ) -> Result<R, Failure> {
        self.runtime
            .call(self.options.runtime_invoke_timeout, f)
            .map_err(|error| Failure::runtime(&error))
    }

    /// Runs a clean-up command with the clean-up timeout; failures are logged.
    pub fn cleanup(&self, what: &str, f: impl FnOnce(&mut Coordinator, Micros) + Send + 'static) {
        if let Err(error) = self.runtime.call(self.options.cleanup_timeout, f)
            && !self.is_faulted()
            && error != RuntimeError::Stopped
        {
            self.log(
                Severity::Warning,
                "runtime",
                format!("{what} did not complete: {error}"),
            );
        }
    }

    /// Logs a protocol violation, rate-limited across all connections.
    pub fn log_violation(&self, message: String) {
        let admitted = lock(&self.violations).admit();
        if let Some(suppressed) = admitted {
            let message = if suppressed > 0 {
                format!("{message} ({suppressed} similar events suppressed)")
            } else {
                message
            };
            self.log(Severity::Warning, "ipc", message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_session_ids_start_above_the_base_and_run_out_without_wrapping() {
        let ids = ControlSessionIds::default();
        assert_eq!(
            ids.next().map(SessionId::get),
            Some(CONTROL_SESSION_BASE + 1)
        );
        assert_eq!(
            ids.next().map(SessionId::get),
            Some(CONTROL_SESSION_BASE + 2)
        );
        let ids = ControlSessionIds(AtomicU64::new(u64::MAX - 1));
        assert_eq!(ids.next().map(SessionId::get), Some(u64::MAX));
        assert_eq!(ids.next(), None);
        assert_eq!(ids.next(), None);
    }
}
