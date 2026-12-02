// SPDX-License-Identifier: GPL-3.0-or-later

//! The effects the state machine asks for: broker requests and their
//! replies, timers and host work.

use super::*;

/// A control request for the main worker. One variant per `ControlApi` call used.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum Request {
    Overview {
        if_changed_since: Option<u64>,
    },
    /// `None` selects automatic mode.
    SelectWheel {
        device: Option<DeviceId>,
    },
    Profiles {
        wheel: ConfigurationId,
    },
    ValidateProfile(UpsertProfileRequest),
    UpsertProfile(UpsertProfileRequest),
    DeleteProfile(DeleteProfileRequest),
    SetWheelDefault(SetWheelDefaultRequest),
    ImportProfiles(ImportRequest),
    RemoveWheelConfiguration {
        wheel: ConfigurationId,
    },
    RecentApplications,
    StartInputMonitor,
    InputSnapshot {
        after_sequence: u64,
    },
    StopInputMonitor,
    Diagnostics,
    DiagnosticEvents(DiagnosticPageRequest),
    ResetEmergencyStop,
    BrokerInfo,
}

/// A request for the safety worker (its own connection, latest-wins mailbox
/// in which Stop and Emergency Stop pre-empt anything queued).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum SafetyRequest {
    EmergencyStop,
    ForceTest(ForceTestRequest),
}

impl SafetyRequest {
    /// Stop and Emergency Stop pre-empt queued start/renew requests.
    pub fn is_stop(&self) -> bool {
        match self {
            Self::EmergencyStop => true,
            Self::ForceTest(r) => r.direction == ForceTestDirection::Stop,
        }
    }
}

/// A successful reply, matching the request variant.
#[derive(Clone, PartialEq, Debug)]
pub enum Response {
    Overview(Option<Overview>),
    SelectWheel(Overview),
    Profiles(WheelProfileSet),
    ValidateProfile(ValidationReport),
    UpsertProfile(GameProfileInfo),
    DeleteProfile,
    SetWheelDefault(WheelProfileSet),
    ImportProfiles(ImportSummary),
    RemoveWheelConfiguration,
    RecentApplications(Vec<RecentApplicationInfo>),
    StartInputMonitor,
    InputSnapshot(Option<InputSnapshot>),
    StopInputMonitor,
    Diagnostics(DiagnosticSnapshot),
    DiagnosticEvents(DiagnosticEventPage),
    ResetEmergencyStop,
    BrokerInfo(BrokerInfo),
    EmergencyStop,
    ForceTest(ForceTestLease),
}

/// Work for the outside world.
#[derive(Clone, PartialEq, Debug)]
pub enum Effect {
    /// Send on the main worker; answer with [`UiEvent::Completed`].
    Request {
        id: RequestId,
        request: Request,
    },
    /// Send on the safety worker; answer with `Completed` or `Superseded`.
    Safety {
        id: RequestId,
        request: SafetyRequest,
    },
    /// (Re)start a timer with its [`TimerId::interval`], repeating when
    /// [`TimerId::repeats`]; fire [`UiEvent::Timer`]. Restarting resets its
    /// phase.
    StartTimer(TimerId),
    StopTimer(TimerId),
    /// Show an open-file dialog off the UI thread; answer with `FilePicked`.
    PickFile {
        token: u64,
        kind: PickKind,
    },
    /// Show a save dialog with `suggested_name` and write `bytes`; answer with `FileSaved`.
    SaveFile {
        token: u64,
        kind: SaveFileKind,
        suggested_name: String,
        bytes: Vec<u8>,
    },
    CopyToClipboard(String),
    OpenUrl(String),
    /// Start the broker (or attach to a running one); answer with
    /// [`HostEvent`]s. `soft_stop` adds `--enable-soft-stop` to a launch.
    LaunchBroker {
        soft_stop: bool,
    },
    /// Ask the broker to shut down; answer with `HostEvent::BrokerExited`.
    StopBroker,
    SetLaunchAtSignIn(bool),
    /// Write `ui.v1.json`.
    PersistPreferences(Preferences),
    ShowWindow,
    HideWindow,
    /// Leave the process (after stopping the broker when asked).
    Exit {
        stop_broker: bool,
    },
    /// Read the provider status off the UI thread; answer with
    /// [`UiEvent::ProviderStatusRead`].
    ReadProviderStatus,
    /// Run the setup tool elevated and wait for it off the UI thread; answer
    /// with [`UiEvent::SetupFinished`].
    RunSetup(SetupAction),
}
