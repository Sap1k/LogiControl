// SPDX-License-Identifier: GPL-3.0-or-later

//! Everything [`crate::host::start`] needs, chosen by the caller.
//!
//! The service never resolves `%LOCALAPPDATA%`, never chooses between real and
//! fake HID, and never reads a production clock on its own: the broker binary
//! (or a test) passes all of that in a [`HostConfig`].

use crate::system_info::{RegistrySystemInfo, SystemInfo};
use logicontrol_common::Clock;
use logicontrol_devices::DeviceOptions;
use logicontrol_hid::{
    HidCalibrationMonitor, HidEnumerator, HidInputReader, HidNotificationSource,
    HidTransportFactory,
};
use logicontrol_ipc::{InstanceName, SessionConfig};
use logicontrol_runtime::TickTimer;
use logicontrol_store::{SystemWallClock, VersionInfoSource, WallClock, Win32VersionInfo};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Where the soft-stop steering feed publishes the attached wheel's steering
/// position. The host always feeds the runtime's own
/// [`logicontrol_runtime::SteeringInput`] (through this trait); a caller may
/// add an observer with [`SoftStop::On`] (tests use a recording sink).
///
/// Both methods are called from the steering feed thread (or the thread
/// stopping it), never from the 500 Hz runtime thread, and must not block.
pub trait SteeringSink: Send + Sync {
    /// A new steering sample on the `0..=16_383` scale (the logical range of
    /// Generic Desktop X normalised; low raw values are the wheel's left end on
    /// the recorded DFGT, which is unverified for force direction).
    fn publish(&self, raw_position: i32);

    /// The steering position is no longer known (detach, fault, shutdown,
    /// reader error, or samples stopped arriving). Any boundary force that
    /// depends on it must be released.
    fn clear(&self);
}

/// The experimental soft stop.
#[derive(Clone, Default)]
pub enum SoftStop {
    /// The range lock is never enabled and no input handle is opened for it.
    #[default]
    Off,
    /// While a wheel is attached, a steering feed publishes its steering
    /// position to the runtime's own steering input and the coordinator's
    /// range lock is on.
    On {
        /// An additional receiver of every steering sample and clear (tests
        /// use a recording sink).
        observer: Option<Arc<dyn SteeringSink>>,
    },
}

impl SoftStop {
    /// Whether the soft stop is on.
    pub fn is_enabled(&self) -> bool {
        matches!(self, Self::On { .. })
    }
}

impl fmt::Debug for SoftStop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Off => f.write_str("Off"),
            Self::On { observer } => f
                .debug_struct("On")
                .field("observer", &observer.is_some())
                .finish(),
        }
    }
}

/// The HID backend as trait objects, so the caller chooses real (`win32`) or
/// fake (`logicontrol_hid::testing`) implementations.
#[derive(Clone)]
pub struct HostHid {
    /// Lists HID interfaces (device lifecycle).
    pub enumerator: Arc<dyn HidEnumerator>,
    /// Opens output transports (device lifecycle, HID output pump).
    pub transports: Arc<dyn HidTransportFactory>,
    /// Waits for power-on calibration of compatibility presentations.
    pub calibration: Arc<dyn HidCalibrationMonitor>,
    /// Opens input streams (input monitor, soft-stop steering feed).
    pub input: Arc<dyn HidInputReader>,
    /// Device-change notifications.
    pub notifications: Arc<dyn HidNotificationSource>,
}

impl fmt::Debug for HostHid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostHid").finish_non_exhaustive()
    }
}

/// How the 500 Hz runtime keeps time.
pub enum RuntimeTiming {
    /// The production `MonotonicClock` and the high-resolution waitable timer.
    Production,
    /// An injected clock and tick timer (tests: a `ManualClock` shared with
    /// [`HostConfig::clock`] and a `ManualTimer` over it).
    Custom {
        /// The runtime's monotonic clock (lease and force-test timing).
        clock: Arc<dyn Clock>,
        /// The runtime thread's blocking primitive.
        timer: Box<dyn TickTimer>,
    },
}

impl fmt::Debug for RuntimeTiming {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Production => f.write_str("Production"),
            Self::Custom { .. } => f.write_str("Custom"),
        }
    }
}

/// Every timeout and tuning knob of the host, with production defaults.
#[derive(Clone, Debug)]
pub struct HostOptions {
    /// Device lifecycle timings. The default is the legacy set with
    /// `select_timeout` shortened to 4 s so that `SelectWheel` answers within
    /// the control client's 5 s deadline (a longer transition keeps running;
    /// the selection itself is in effect).
    pub device: DeviceOptions,
    /// Per-connection pipe policy (Hello deadline 1 s, three protocol errors,
    /// 5 s payload/reply I/O bound).
    pub session: SessionConfig,
    /// Bound on every runtime command issued for a request (IPC v2: 250 ms).
    pub runtime_invoke_timeout: Duration,
    /// Bound on the Emergency Stop command before escalating to the device layer.
    pub emergency_stop_timeout: Duration,
    /// Bound on clean-up commands (closing a session, detach steps, the
    /// retried Emergency Stop latch). They run after any command that timed
    /// out, because the runtime executes commands in order.
    pub cleanup_timeout: Duration,
    /// Bound on the StopAll drain at shutdown and for a control `Shutdown`.
    pub drain_timeout: Duration,
    /// How long the runtime waits for its own final StopAll at shutdown.
    pub runtime_shutdown_flush_timeout: Duration,
    /// Raise the runtime and HID writer threads' priority (off in tests).
    pub raise_priority: bool,
    /// Bound on one HID output write.
    pub pump_write_timeout: Duration,
    /// How long one input read waits for a report.
    pub input_read_timeout: Duration,
    /// Pause after a read that returned no report at once (keeps scripted
    /// readers from spinning; the real reader waits `input_read_timeout`).
    pub input_idle_pause: Duration,
    /// How long one steering-feed read waits for a report. When it times out
    /// on a healthy handle the last known position is re-published, so the
    /// coordinator (which releases the range lock after 100 ms without a
    /// sample) always sees a sample at least this often. Keep it well below
    /// 100 ms.
    pub steering_read_timeout: Duration,
    /// Delay before retrying after an accept failure.
    pub accept_retry_delay: Duration,
}

impl Default for HostOptions {
    fn default() -> Self {
        Self {
            device: DeviceOptions {
                select_timeout: Duration::from_secs(4),
                ..DeviceOptions::DEFAULT
            },
            session: SessionConfig::default(),
            runtime_invoke_timeout: Duration::from_millis(u64::from(
                logicontrol_protocol::ipc::limits::RUNTIME_INVOKE_TIMEOUT_MS,
            )),
            emergency_stop_timeout: Duration::from_millis(100),
            cleanup_timeout: Duration::from_secs(2),
            drain_timeout: Duration::from_millis(500),
            runtime_shutdown_flush_timeout: logicontrol_runtime::DEFAULT_SHUTDOWN_FLUSH_TIMEOUT,
            raise_priority: true,
            pump_write_timeout: logicontrol_runtime::DEFAULT_WRITE_TIMEOUT,
            input_read_timeout: Duration::from_millis(50),
            input_idle_pause: Duration::from_millis(10),
            steering_read_timeout: Duration::from_millis(25),
            accept_retry_delay: Duration::from_millis(100),
        }
    }
}

/// Everything the host needs. Build with [`HostConfig::new`] and override fields.
pub struct HostConfig {
    /// The HID backend (real or fake).
    pub hid: HostHid,
    /// Reported in `BrokerInfo.fakeHid`.
    pub fake_hid: bool,
    /// IPC instance name; `None` is production (never in tests).
    pub instance: Option<InstanceName>,
    /// Profile store directory (`profiles.v2.json`); logs go to `logs\` under
    /// it. The caller resolves it (normally `%LOCALAPPDATA%\LogiControl`).
    pub data_directory: PathBuf,
    /// The broker's monotonic clock: device lifecycle timers and pump
    /// latency telemetry.
    pub clock: Arc<dyn Clock>,
    /// Wall clock for profile, recent-application and diagnostic timestamps.
    pub wall_clock: Arc<dyn WallClock>,
    /// Product name / publisher lookup for provider executables (called on
    /// the event thread only).
    pub version_info: Arc<dyn VersionInfoSource>,
    /// Operating system and Memory Integrity state for diagnostics.
    pub system_info: Arc<dyn SystemInfo>,
    /// Experimental soft stop (`--enable-soft-stop`); off by default.
    pub soft_stop: SoftStop,
    /// Runtime clock and timer.
    pub runtime_timing: RuntimeTiming,
    /// Git commit of the broker build, for `BrokerInfo.buildId` (may be empty).
    pub build_id: String,
    /// Path reported as `BrokerInfo.executablePath`; defaults to the current executable.
    pub executable_path: Option<PathBuf>,
    /// Timeouts and tuning.
    pub options: HostOptions,
}

impl fmt::Debug for HostConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostConfig")
            .field("fake_hid", &self.fake_hid)
            .field("instance", &self.instance)
            .field("data_directory", &self.data_directory)
            .field("soft_stop", &self.soft_stop)
            .field("runtime_timing", &self.runtime_timing)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl HostConfig {
    /// A production-shaped configuration: system wall clock, Win32 version
    /// lookups, registry system info, production runtime timing, soft stop
    /// off, default options. Tests override the clocks, the system info and
    /// the instance.
    pub fn new(hid: HostHid, data_directory: impl Into<PathBuf>, clock: Arc<dyn Clock>) -> Self {
        Self {
            hid,
            fake_hid: false,
            instance: None,
            data_directory: data_directory.into(),
            clock,
            wall_clock: Arc::new(SystemWallClock),
            version_info: Arc::new(Win32VersionInfo),
            system_info: Arc::new(RegistrySystemInfo),
            soft_stop: SoftStop::Off,
            runtime_timing: RuntimeTiming::Production,
            build_id: String::new(),
            executable_path: None,
            options: HostOptions::default(),
        }
    }
}
