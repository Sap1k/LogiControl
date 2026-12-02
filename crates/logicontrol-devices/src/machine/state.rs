// SPDX-License-Identifier: GPL-3.0-or-later

//! The machine's private state: what it knows about each wheel and where the
//! running transition is.

use super::events::{OpId, ReplyId, TimerId};
use crate::correlation::PhysicalWheelRecord;
use crate::link::AttachId;
use logicontrol_common::{ConfigurationId, DeviceId, Micros};
use logicontrol_hid::HidDeviceInfo;
use logicontrol_protocol::catalog::WheelIdentity;
use logicontrol_protocol::{ClassicWheelProtocol, LifecycleReason};

/// A present physical wheel, represented by one of its presentations.
#[derive(Clone, Debug)]
pub(super) struct Candidate {
    pub(super) id: DeviceId,
    /// The wheel's saved configuration (from its registry record).
    pub(super) configuration: ConfigurationId,
    /// The representative presentation.
    pub(super) device: HidDeviceInfo,
    pub(super) identity: WheelIdentity,
    /// The evidence matched several wheels or saved configurations: the
    /// wheel is listed but stays read-only.
    pub(super) ambiguous: bool,
}

impl Candidate {
    pub(super) fn wheel_target(&self) -> PartialTarget {
        PartialTarget {
            wheel: self.id,
            device: self.device.clone(),
            identity: self.identity,
        }
    }
}

/// What the machine remembers about a physical wheel it has seen.
#[derive(Clone, Debug)]
pub(super) struct WheelRecord {
    pub(super) configuration: ConfigurationId,
    pub(super) evidence: PhysicalWheelRecord,
}

/// The transport the output link holds for the current attach.
#[derive(Clone, Debug)]
pub(super) struct Attachment {
    pub(super) device: DeviceId,
    pub(super) path: String,
    pub(super) attach: AttachId,
    /// Ready for effect output. Cleared as soon as the attach is going away.
    pub(super) ready: bool,
}

/// How far the switch to the native presentation got for a present wheel.
/// Forgotten when the wheel disappears, so that a re-plug starts over.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub(super) enum Attempt {
    Calibrating,
    /// The calibration timed out: wheel power is absent until `retry_after`.
    WaitingForPower {
        retry_after: Micros,
    },
    /// The switch was committed (and possibly sent): never sent again.
    ModeSwitchCommitted,
    Attached,
}

/// A compatibility presentation being switched to its native one.
#[derive(Debug)]
pub(super) struct SwitchTarget {
    pub(super) wheel: DeviceId,
    pub(super) source: HidDeviceInfo,
    pub(super) identity: WheelIdentity,
}

/// A native presentation before its protocol was checked.
pub(super) struct PartialTarget {
    pub(super) wheel: DeviceId,
    pub(super) device: HidDeviceInfo,
    pub(super) identity: WheelIdentity,
}

/// A native presentation about to be opened.
#[derive(Debug)]
pub(super) struct NativeTarget {
    pub(super) wheel: DeviceId,
    pub(super) device: HidDeviceInfo,
    pub(super) identity: WheelIdentity,
    pub(super) protocol: ClassicWheelProtocol,
}

/// What a transition does once its detach has ended.
#[derive(Debug)]
pub(super) enum AfterDetach {
    Scan,
    NoSelection { automatic: bool, count: usize },
    Ambiguous,
    ContinueWith(Candidate),
    Replace(NativeTarget),
    Shutdown,
    Fault,
}

/// Where the running transition is.
#[derive(Debug)]
pub(super) enum Step {
    Scanning,
    Detaching(AfterDetach),
    Calibrating(SwitchTarget),
    Switching(SwitchTarget),
    AwaitingNative {
        target: SwitchTarget,
        started: Micros,
        /// An enumeration is outstanding (the poll timer is not armed).
        polling: bool,
    },
    Settling(NativeTarget),
    Attaching(NativeTarget),
}

/// A scan, switch, attach or detach in progress.
#[derive(Debug)]
pub(super) struct Transition {
    /// A selection change or shutdown may cancel it.
    pub(super) supersedable: bool,
    /// Selections answered when it ends.
    pub(super) replies: Vec<ReplyId>,
    pub(super) step: Step,
}

/// The outstanding operation's kind, with what its completion needs.
#[derive(Clone, Eq, PartialEq, Debug)]
pub(super) enum OpKind {
    Enumerate,
    Calibrate,
    ModeSwitch,
    /// Opening the native presentation of `wheel` at `path` as `attach`.
    Attach {
        attach: AttachId,
        wheel: DeviceId,
        path: String,
    },
    /// Detaching; `reason` becomes the lifecycle reason once it ended.
    Detach {
        reason: LifecycleReason,
    },
}

/// The outstanding operation.
#[derive(Debug)]
pub(super) struct InFlight {
    pub(super) id: OpId,
    pub(super) kind: OpKind,
    /// Its transition was superseded: its result is ignored.
    pub(super) superseded: bool,
}

/// Work queued until the running transition ends.
#[derive(Default, Debug)]
pub(super) struct Pending {
    pub(super) scan: bool,
    /// A selection changed: detach the attached wheel before scanning.
    pub(super) selection_detach: bool,
    /// Selections answered when the queued transition ends.
    pub(super) replies: Vec<ReplyId>,
    pub(super) fault: Option<AttachId>,
    pub(super) removals: Vec<(ConfigurationId, ReplyId)>,
}

impl Pending {
    pub(super) fn is_empty(&self) -> bool {
        !self.scan
            && !self.selection_detach
            && self.replies.is_empty()
            && self.fault.is_none()
            && self.removals.is_empty()
    }
}

/// The armed timers.
#[derive(Default, Debug)]
pub(super) struct Timers {
    pub(super) debounce: Option<TimerId>,
    pub(super) power_retry: Option<TimerId>,
    /// The native-mode poll or settle timer of the running transition.
    pub(super) transition: Option<TimerId>,
}

/// Whether the machine is running, shutting down or done.
#[derive(Debug)]
pub(super) enum Run {
    Running,
    /// Detaching before exit; `replies` are answered once nothing is attached.
    ShuttingDown {
        replies: Vec<ReplyId>,
    },
    /// [`DeviceAction::Exit`](super::DeviceAction::Exit) was emitted.
    Exited,
}
