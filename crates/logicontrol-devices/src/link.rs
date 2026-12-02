// SPDX-License-Identifier: GPL-3.0-or-later

//! Consumer-defined traits: what the device lifecycle needs from crates it
//! does not depend on. `logicontrol-service` implements both.
//!
//! - [`OutputLink`]: the output owner (500 Hz runtime, session coordinator and
//!   HID output pump) as seen from here. Replaces the legacy manager's direct
//!   calls into `EffectRuntime`, `BrokerSessionCoordinator` and
//!   `SwitchableForceFeedbackOutputSink`.
//! - [`WheelConfigResolver`]: the profile store as seen from here. Replaces the
//!   legacy `wheelConfigurationResolver`, `defaultSettingsProvider` and the
//!   `removeConfiguration` callback.

use logicontrol_common::{CancelToken, ConfigurationId};
use logicontrol_hid::{HidError, HidTransport};
use logicontrol_protocol::catalog::WheelDefinition;
use logicontrol_protocol::{
    ClassicWheelProtocol, FailureCause, LifecycleReason, RuntimeSettings, WheelModel,
};
use std::fmt;
use std::time::Duration;

/// Identifies one successful attach for the lifetime of the broker process.
///
/// The device manager allocates it; the [`OutputLink`] hands it back in
/// [`DeviceManagerHandle::report_output_fault`](crate::DeviceManagerHandle::report_output_fault)
/// so that a delayed fault of a replaced transport cannot invalidate its
/// replacement (legacy `ReferenceEquals(failedAttachment.Pump, failedPump)`).
#[derive(Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash, Debug)]
pub struct AttachId(pub u64);

impl fmt::Display for AttachId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Failure of an [`OutputLink`] call.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub enum LinkError {
    /// The runtime did not acknowledge within the allowed time.
    Timeout,
    /// The caller's cancel token fired.
    Cancelled,
    /// Writing to the device failed.
    Hid(HidError),
    /// The runtime is gone or refused the request; the text is diagnostic only.
    Unavailable(String),
}

impl LinkError {
    /// The cause carried in a lifecycle reason (`broker-attach-failed:<cause>`).
    pub fn cause(&self) -> FailureCause {
        match self {
            Self::Timeout => FailureCause::Timeout,
            Self::Cancelled => FailureCause::Cancelled,
            Self::Hid(error) => hid_failure_cause(error),
            Self::Unavailable(_) => FailureCause::Unavailable,
        }
    }
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("the effect runtime did not acknowledge in time"),
            Self::Cancelled => f.write_str("the operation was cancelled"),
            Self::Hid(error) => write!(f, "HID output failed: {error}"),
            Self::Unavailable(detail) => write!(f, "the effect runtime is unavailable: {detail}"),
        }
    }
}

impl std::error::Error for LinkError {}

/// The [`FailureCause`] of a HID error, as carried in a lifecycle reason.
pub(crate) fn hid_failure_cause(error: &HidError) -> FailureCause {
    match error {
        HidError::NotConnected => FailureCause::NotConnected,
        HidError::AccessDenied => FailureCause::AccessDenied,
        HidError::Timeout => FailureCause::Timeout,
        HidError::Cancelled => FailureCause::Cancelled,
        HidError::Forbidden => FailureCause::Forbidden,
        HidError::InvalidReportLength { .. } => FailureCause::InvalidReportLength,
        HidError::InvalidData(_) => FailureCause::InvalidData,
        HidError::Io(_) => FailureCause::Io,
    }
}

/// What the device manager needs to know about the output owner's state.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct OutputState {
    /// The settings currently in effect in the coordinator (legacy `coordinator.RuntimeSettings`).
    pub settings: RuntimeSettings,
    /// Emergency Stop is latched (legacy `coordinator.IsEmergencyStopLatched`).
    pub emergency_stop_latched: bool,
}

/// An initialised native transport handed to [`OutputLink::attach`].
pub struct LinkAttachment {
    /// Identifies this attach; the link reports faults with it.
    pub attach: AttachId,
    /// The open, initialised transport. The link owns it from now on.
    pub transport: Box<dyn HidTransport>,
    /// The wheel the transport belongs to.
    pub definition: &'static WheelDefinition,
    /// Encoders for the wheel (the runtime's output policy uses them).
    pub protocol: ClassicWheelProtocol,
    /// The final autocenter report (`14` enable or `F5` disable, framed to the
    /// exact output report length). Must be published as an ordered barrier
    /// after the output policy was reset, and written before `attach` returns `Ok`.
    pub ready_barrier: Vec<u8>,
    /// Upper bound for the whole hand-off, including the ready barrier write.
    pub ready_timeout: Duration,
}

impl fmt::Debug for LinkAttachment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkAttachment")
            .field("attach", &self.attach)
            .field("device", &self.transport.device().path)
            .field("model", &self.definition.model)
            .field("ready_barrier", &self.ready_barrier)
            .field("ready_timeout", &self.ready_timeout)
            .finish()
    }
}

/// A request to give up the attached transport.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct DetachRequest {
    /// The attach being undone.
    pub attach: AttachId,
    /// Why the wheel is detached (`SelectionChanged`, `ReplaceDevice`,
    /// `Shutdown`, `OutputFault`, ...).
    pub reason: LifecycleReason,
    /// When `true`, effect state is reset as for a removed device (legacy
    /// `coordinator.DeviceRemoved()`): every session's effects are dropped, the
    /// owner released and a StopAll barrier requested. `false` only when an
    /// attach that never became visible is rolled back (legacy
    /// `CleanupPartialAttachAsync`, which did not reset effects).
    pub reset_effects: bool,
    /// Upper bound for the StopAll barrier write.
    pub stop_timeout: Duration,
}

/// The output owner as seen from the device lifecycle.
///
/// # Threads
///
/// Every method is called from a device-manager thread (the driver thread or
/// its HID worker), never from the runtime thread. Implementations may block
/// for a bounded time (the device manager passes its `output_ready_timeout`)
/// waiting for the runtime thread. Consequently the runtime thread must never
/// call into [`DeviceManagerHandle`](crate::DeviceManagerHandle) synchronously.
///
/// # Ordering guarantees the device manager relies on
///
/// 1. At most one transport is attached at a time. The device manager never
///    calls `attach` while a previous attach has not been undone with `detach`.
/// 2. `attach` returns `Ok` only after the transport is owned by the output
///    pump, the runtime's output policy was reset for the new wheel (legacy
///    `ResetOutputPolicyForAttach`: applied range and idle autocenter
///    forgotten, so the runtime re-sends them) and `ready_barrier` was
///    written to the device. On `Err` the link has already stopped using the
///    transport, attempted a StopAll write unless the transport had failed,
///    and dropped it. When `cancel` fires the link may give up waiting and
///    return [`LinkError::Cancelled`] with the same cleanup.
/// 3. `detach` returns only after: effect state was reset if
///    `reset_effects` (before the transport is released, so the runtime stops
///    publishing force), the pump no longer accepts reports, a StopAll report
///    was written as the last report unless the transport had already failed
///    (bounded by `stop_timeout`), and the transport was dropped. It returns
///    the settings the wheel should be re-attached with: the wheel's own
///    settings, never a game profile's (for example the settings in effect
///    after the effect reset released the owner and its profile), or `None`
///    when nothing was attached. The device manager remembers them for the
///    wheel and applies them at its next attach.
/// 4. When the pump fails while attached, the implementer stops publishing to
///    it immediately and calls
///    [`DeviceManagerHandle::report_output_fault`](crate::DeviceManagerHandle::report_output_fault)
///    with the attach's [`AttachId`]. The device manager then calls `detach`
///    (with `reset_effects`), which must not write StopAll to the failed transport.
/// 5. A settings change ([`apply_settings`](Self::apply_settings)) is
///    reflected on an attached wheel by the runtime itself (range and
///    autocenter republished in order with rendering); the device manager
///    sends no report for it.
pub trait OutputLink: Send + Sync {
    /// Applies settings to the coordinator (legacy `coordinator.SetRuntimeSettings`
    /// through `runtime.Invoke`). The settings were validated already.
    fn apply_settings(&self, settings: &RuntimeSettings) -> Result<(), LinkError>;

    /// The coordinator's current settings and Emergency Stop latch.
    fn output_state(&self) -> Result<OutputState, LinkError>;

    /// Takes ownership of an initialised transport (see the ordering guarantees).
    fn attach(&self, attachment: LinkAttachment, cancel: &CancelToken) -> Result<(), LinkError>;

    /// Gives up the attached transport (see the ordering guarantees).
    fn detach(&self, request: &DetachRequest) -> Option<RuntimeSettings>;

    /// The device became ready for effect output (`true`) or stopped being
    /// ready (`false`). Called just before the snapshot that says so is
    /// published, so the link never lags what readers of the snapshot see.
    fn device_ready_changed(&self, ready: bool);
}

/// What the device manager tells the store about a newly seen physical wheel.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct WheelIdentityRequest {
    /// The identified model.
    pub model: WheelModel,
    /// USB `bcdDevice` of the first presentation.
    pub revision: u16,
    /// Catalog display name.
    pub display_name: &'static str,
    /// Connection evidence of the wheel as stable alias strings. The store
    /// format is a clean break from the .NET broker, so this format is
    /// defined here (not legacy-bound):
    ///
    /// - `container:<uuid>`: lowercase hyphenated container ID, one per presentation that has one;
    /// - `location:<path>`: each USB location path, exactly as reported by the device;
    /// - `parent:<instance id>`: each non-blank parent devnode instance ID, as reported.
    ///
    /// Order: container and location aliases per presentation, then the
    /// parent aliases. Duplicates that differ only in case are removed (the
    /// first spelling is kept). The values are not case-normalised; the
    /// resolver should normalise (for example upper-case) and may hash them.
    /// Which evidence identifies the same physical wheel is decided by this
    /// crate, not by the resolver.
    pub aliases: Vec<String>,
}

/// The store's answer for a newly seen physical wheel.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct WheelConfigResolution {
    /// The persistent configuration of this wheel (new or saved).
    pub configuration: ConfigurationId,
    /// The aliases matched more than one saved configuration: the wheel stays
    /// read-only ("ambiguous-physical-correlation") until the conflict is resolved.
    pub conflict: bool,
}

/// The profile store as seen from the device lifecycle. Called from the
/// device-manager driver thread; must not block for long.
pub trait WheelConfigResolver: Send + Sync {
    /// Resolves (and if needed creates) the persistent configuration of a wheel.
    fn resolve(&self, request: &WheelIdentityRequest) -> WheelConfigResolution;

    /// The wheel's saved default settings (legacy `GetDefaultRuntimeSettings`).
    fn default_settings(
        &self,
        configuration: ConfigurationId,
        model: WheelModel,
        display_name: &str,
    ) -> RuntimeSettings;

    /// Removes a saved wheel configuration. Returns `false` when it could not
    /// be removed (unknown, or the store refused).
    fn remove_configuration(&self, configuration: ConfigurationId) -> bool;
}
