// SPDX-License-Identifier: GPL-3.0-or-later

//! The events the state machine takes.

use super::*;

/// Timers the reducer starts and stops through [`Effect::StartTimer`].
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Ord, PartialOrd)]
pub enum TimerId {
    /// 1 s overview poll; paused while the window is hidden.
    Refresh,
    /// ~60 Hz input snapshot poll while the input monitor runs.
    InputPoll,
    /// 100 ms force-test lease renewal while a hold button is held.
    ForceRenew,
    /// 300 ms debounce before `ValidateProfile`.
    Validate,
    /// 500 ms debounce before persisting preferences.
    PersistPreferences,
}

impl TimerId {
    pub const fn interval(self) -> Duration {
        match self {
            Self::Refresh => Duration::from_secs(1),
            Self::InputPoll => Duration::from_millis(16),
            Self::ForceRenew => Duration::from_millis(limits::FORCE_TEST_RENEW_MS as u64),
            Self::Validate => Duration::from_millis(300),
            Self::PersistPreferences => Duration::from_millis(500),
        }
    }

    pub const fn repeats(self) -> bool {
        matches!(self, Self::Refresh | Self::InputPoll | Self::ForceRenew)
    }
}

/// Startup parameters supplied by the host.
#[derive(Clone, Debug)]
pub struct Startup {
    pub now: OffsetDateTime,
    pub utc_offset: UtcOffset,
    pub user_name: String,
    pub preferences: Preferences,
    pub window_visible: bool,
    pub launch_at_sign_in: bool,
    /// Launch the broker once if the first refresh finds none.
    pub auto_launch: bool,
}

/// Broker process and tray events raised by the host.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum HostEvent {
    /// A broker process is up (launched by us or found running).
    BrokerStarted { started_by_us: bool },
    /// The broker process ended.
    BrokerExited { exit_code: Option<i64> },
    /// Launching failed; the details are shown with a Retry action.
    BrokerLaunchFailed(LaunchFailure),
    /// A broker this UI started ignored Shutdown past the timeout and was
    /// ended forcibly (`BrokerExited` follows).
    BrokerStopForced,
    /// Slint could not create the notification-area icon (its own error,
    /// technical text): the window stays reachable and says so.
    TrayUnavailable(String),
    /// Stopping failed (the broker refused Shutdown, or a broker started by
    /// something else did not exit in time; it is never killed). The text is
    /// a technical detail.
    BrokerStopFailed(String),
}

/// Result of [`Effect::PickFile`].
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum PickOutcome {
    Cancelled,
    /// An executable chose for a profile, with its version resource read off the UI thread.
    Executable {
        path: String,
        product_name: Option<String>,
        publisher: Option<String>,
    },
    /// An import file's content. The host reads at most
    /// [`document::MAX_IMPORT_BYTES`] + 1 bytes.
    ImportFile {
        file_name: String,
        bytes: Vec<u8>,
    },
    Failed(String),
}

/// Kind of file the host should let the user pick.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum PickKind {
    /// A game executable (`*.exe`).
    Executable,
    /// A profile export (`*.json`).
    ImportFile,
}

/// Kind of file being saved.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum SaveFileKind {
    /// Profile export (`*.json`).
    ExportFile,
    /// Support bundle destination (`*.zip`).
    SupportBundle,
}

/// One input to the state machine.
// Events are short-lived values moved straight into `reduce`; boxing the
// large completion payloads would only add allocations.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum UiEvent {
    // ---- lifecycle and plumbing ----
    Started(Startup),
    Timer {
        id: TimerId,
        now: OffsetDateTime,
    },
    Completed {
        id: RequestId,
        result: Result<Response, ClientError>,
    },
    /// A safety request was replaced in the mailbox before it was sent.
    Superseded {
        id: RequestId,
    },
    Host(HostEvent),
    FilePicked {
        token: u64,
        outcome: PickOutcome,
    },
    /// Result of [`Effect::SaveFile`]: the saved path or an error sentence.
    FileSaved {
        token: u64,
        outcome: Result<String, String>,
    },
    /// The host's launch-at-sign-in state after [`Effect::SetLaunchAtSignIn`].
    LaunchAtSignInResult {
        enabled: bool,
        error: Option<String>,
    },
    /// Answer to [`Effect::ReadProviderStatus`] (read errors arrive as
    /// [`ProviderState::Unknown`](crate::provider::ProviderState::Unknown)).
    ProviderStatusRead(ProviderInfo),
    /// Answer to [`Effect::RunSetup`].
    SetupFinished(SetupOutcome),

    // ---- provider ----
    /// Install, Repair, Replace or Uninstall clicked: asks for confirmation.
    ProviderAction(SetupAction),
    /// Retry after an unreadable status.
    ProviderRetry,
    /// Opens (true) or closes (false) the provider details view.
    ProviderDetailsOpen(bool),
    /// Opens or closes the item list of a change group in the details view
    /// (by [crate::provider::ChangeGroup::key]).
    ProviderGroupToggled(String),
    ProviderLogExpanded(bool),

    // ---- window ----
    WindowVisibilityChanged(bool),
    WindowActiveChanged(bool),
    WindowCloseRequested,
    /// Open the window (tray icon, tray menu, a second launch).
    ShowRequested,
    ExitRequested,
    WindowPlacementChanged(WindowPlacement),

    // ---- AppState ----
    Navigate(Page),
    EmergencyStop,
    ResetEmergencyStopRequested,
    DismissMessage(String),
    MessageAction(String),
    ConfirmAccepted(String),
    /// The third button of a confirmation ("Discard" in the unsaved-changes prompt).
    ConfirmAlternate(String),
    ConfirmCancelled(String),
    /// The "What will change" section of the open confirmation.
    ConfirmDetailsExpanded(bool),
    NavCollapsedChanged(bool),
    CopyText(String),
    OpenLink(String),

    // ---- Overview ----
    StartBroker,
    RetryLaunch,
    RefreshRequested,

    // ---- Wheel ----
    EditWheel(String),
    UseThisWheel(String),
    UseAutomaticSelection,
    RemoveSavedWheel(String),
    WheelDetailsExpanded(bool),
    AdvancedExpanded(bool),

    // ---- TuningActions ----
    TuningValueChanged(TuningTarget, TuningField, i32),
    SoftStopToggled(TuningTarget, bool),
    Save(TuningTarget),
    Revert(TuningTarget),

    // ---- Profiles ----
    ProfilesWheelSelected(i32),
    RecentSearchChanged(String),
    RecentSelected(String),
    AddRecentApp(String),
    ExportIncludePathsChanged(bool),
    NewProfile,
    ImportProfiles,
    ExportProfiles(bool),
    SelectProfile(String),
    NameEdited(String),
    BrowseExecutable,
    DuplicateProfile,
    DeleteProfile,
    ImportPolicyChanged(ImportConflictPolicy),
    ImportConfirm,
    ImportCancel,

    // ---- Input test ----
    ResetObservations,
    ForceTestPressed(HoldDirection, bool),
    RawExpanded(bool),

    // ---- Diagnostics ----
    ExportSupportBundle(bool),
    BundleIncludePrivateChanged(bool),
    SeverityFilterChanged(SeverityFilter),
    DiagnosticsRefresh,
    CountersExpanded(bool),

    // ---- Settings ----
    LaunchAtSignInChanged(bool),
    StopBroker,
    StopBrokerOnExitChanged(bool),
    ThemeModeChanged(ThemeMode),
    /// "Enable experimental soft stop" switched.
    SoftStopPreferenceChanged(bool),
}
