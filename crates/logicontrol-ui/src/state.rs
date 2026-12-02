// SPDX-License-Identifier: GPL-3.0-or-later

//! The control panel's state: plain data, no Slint types, no I/O. The enums
//! that have a generated Slint twin convert to and from it with `From`.
//!
//! Only [`crate::reduce::reduce`] changes it. [`crate::present`] turns it into
//! the values of the Slint globals.

use std::collections::{BTreeMap, BTreeSet};

use logicontrol_client::ClientError;
use logicontrol_common::ConfigurationId;
use logicontrol_protocol::control::{
    BrokerInfo, DiagnosticEventPage, DiagnosticSnapshot, GameProfileInfo, ImportConflictPolicy,
    ImportSummary, InputSnapshot, Overview, ProfileExportDocument, RecentApplicationInfo,
    UpsertProfileRequest, ValidationIssue, WheelControlInfo, WheelProfileSet, WheelTuningSettings,
};
use logicontrol_protocol::model::{ForceTestDirection, WheelIdentityStatus, WheelModel};
use time::{OffsetDateTime, UtcOffset};
use uuid::Uuid;

use crate::input::Observations;
use crate::prefs::Preferences;
use crate::provider::{ChangeGroup, ProviderInfo, SetupAction, SetupOutcome};
use crate::{mirror_enum, ui};

/// Identifies one request sent to a worker. Unique for the lifetime of the
/// state; a completion whose ID is no longer pending is stale and dropped.
pub type RequestId = u64;

/// Maximum profile name length in UTF-16 code units (the broker's limit).
pub const MAX_NAME_UTF16: usize = 128;
/// Diagnostics events shown on the page.
pub const VISIBLE_EVENTS: u32 = 32;
/// Refresh ticks between diagnostics polls while the page is visible.
pub const DIAGNOSTICS_POLL_TICKS: u64 = 2;
/// Unacknowledged force-test renewals after which the UI stops the test itself.
pub const MAX_UNACKED_RENEWALS: u32 = 3;

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
pub enum Page {
    #[default]
    Overview,
    Wheel,
    Profiles,
    InputTest,
    Diagnostics,
    Settings,
}

mirror_enum!(
    Page,
    ui::Page,
    [Overview, Wheel, Profiles, InputTest, Diagnostics, Settings]
);

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum MessageKind {
    Info,
    Success,
    Warning,
    Error,
}

mirror_enum!(
    MessageKind,
    ui::MessageKind,
    [Info, Success, Warning, Error]
);

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum TuningTarget {
    WheelDefault,
    Profile,
}

mirror_enum!(TuningTarget, ui::TuningTarget, [WheelDefault, Profile]);

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum TuningField {
    RangeDegrees,
    MasterPercent,
    IdleCenteringPercent,
    SoftStopPercent,
    PeriodicPercent,
    SpringPercent,
    DamperPercent,
    FrictionPercent,
}

mirror_enum!(
    TuningField,
    ui::TuningField,
    [
        RangeDegrees,
        MasterPercent,
        IdleCenteringPercent,
        SoftStopPercent,
        PeriodicPercent,
        SpringPercent,
        DamperPercent,
        FrictionPercent,
    ]
);

/// Direction of a hold button (the stop direction is never "pressed").
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum HoldDirection {
    Left,
    Right,
}

mirror_enum!(HoldDirection, ui::ForceDirection, [Left, Right]);

impl HoldDirection {
    pub const fn wire(self) -> ForceTestDirection {
        match self {
            Self::Left => ForceTestDirection::Left,
            Self::Right => ForceTestDirection::Right,
        }
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
pub enum SeverityFilter {
    #[default]
    All,
    WarningsAndErrors,
    ErrorsOnly,
}

mirror_enum!(
    SeverityFilter,
    ui::SeverityFilter,
    [All, WarningsAndErrors, ErrorsOnly]
);

// The import conflict policy is the protocol's own type.
mirror_enum!(ImportConflictPolicy, ui::ImportPolicy, [Skip, Replace]);

/// How the control panel relates to the broker.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub enum Connection {
    /// Not known yet (first refresh pending) or a launch is in progress.
    #[default]
    Connecting,
    Connected,
    /// No broker is running and none was seen in this session.
    Stopped,
    /// Was connected; the connection broke (the reason is kept for the text).
    Lost(ClientError),
    /// LogiControl launched the broker and the process failed.
    LaunchFailed(LaunchFailure),
    VersionMismatch {
        major: u16,
        minor: u16,
    },
    /// A broker pipe exists but belongs to another account.
    NotOwnedByUser,
}

impl Connection {
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected)
    }
}

/// Details of a failed broker launch, raised by the host.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct LaunchFailure {
    pub executable_path: String,
    /// Process exit code; `None` when the process never ran.
    pub exit_code: Option<i64>,
    pub error: String,
}

/// Broker process bookkeeping from host events.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub struct HostState {
    /// This UI instance launched the running broker.
    pub started_by_us: bool,
    /// A launch was requested and its outcome is not known yet.
    pub launching: bool,
    /// Launch the broker once when the first refresh finds none.
    pub auto_launch: bool,
    pub auto_launch_done: bool,
    /// The user asked the broker to stop; its disappearance is not a "lost connection".
    pub stopping: bool,
    /// Launch the broker again once the requested stop completes (restart).
    pub restart_after_stop: bool,
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct WindowState {
    pub visible: bool,
    pub active: bool,
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            visible: true,
            active: true,
        }
    }
}

/// A tuning editor's save state.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub enum SaveStatus {
    #[default]
    Idle,
    Saving(RequestId),
    /// Saved; shown until the next edit.
    Saved,
    /// The broker refused the save; the sentence is shown in the editor.
    Failed(String),
}

/// The wheel-default editor of the Wheel page.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct WheelDefaultEditor {
    /// Wheel whose default is loaded; `None` until a profile set arrived.
    pub wheel: Option<ConfigurationId>,
    pub loaded: Option<WheelTuningSettings>,
    pub draft: WheelTuningSettings,
    pub save: SaveStatus,
}

impl WheelDefaultEditor {
    pub fn is_dirty(&self) -> bool {
        self.loaded.is_some_and(|l| l != self.draft)
    }
}

/// Editable fields of a profile.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub struct ProfileDraft {
    pub name: String,
    pub executable_path: String,
    pub product_name: String,
    pub publisher: String,
    pub settings: WheelTuningSettings,
}

impl ProfileDraft {
    pub fn from_profile(p: &GameProfileInfo) -> Self {
        Self {
            name: p.name.clone(),
            executable_path: p.executable_path.clone(),
            product_name: p.product_name.clone(),
            publisher: p.publisher.clone(),
            settings: p.settings,
        }
    }

    pub fn request(&self, wheel: ConfigurationId, id: Option<Uuid>) -> UpsertProfileRequest {
        UpsertProfileRequest {
            wheel_configuration_id: wheel,
            id,
            name: self.name.clone(),
            executable_path: self.executable_path.clone(),
            product_name: self.product_name.clone(),
            publisher: self.publisher.clone(),
            settings: self.settings,
        }
    }
}

/// The profile open in the editor (new or existing).
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct ProfileEditor {
    /// `None` for a profile that was never saved.
    pub id: Option<Uuid>,
    /// The saved version (`None` for a new profile).
    pub base: Option<GameProfileInfo>,
    pub draft: ProfileDraft,
    /// Incremented on every edit; validation results for older revisions are dropped.
    pub revision: u64,
    /// Issues reported by `ValidateProfile` or a failed save, pruned per field on edit.
    pub broker_issues: Vec<ValidationIssue>,
    pub save: SaveStatus,
}

impl ProfileEditor {
    pub fn is_new(&self) -> bool {
        self.id.is_none()
    }

    /// A new profile is unsaved by definition; an existing one when it differs.
    pub fn is_dirty(&self) -> bool {
        match &self.base {
            None => true,
            Some(base) => ProfileDraft::from_profile(base) != self.draft,
        }
    }
}

/// Phase of the import preview dialog.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum ImportPhase {
    DryRun(RequestId),
    Preview,
    Committing(RequestId),
}

#[derive(Clone, Eq, PartialEq, Debug)]
pub struct ImportFlow {
    pub file_name: String,
    pub wheel: ConfigurationId,
    pub document: ProfileExportDocument,
    pub policy: ImportConflictPolicy,
    pub summary: Option<ImportSummary>,
    pub phase: ImportPhase,
    /// Set when the last commit attempt was refused (nothing was written).
    pub error: Option<String>,
}

/// Input monitor lifecycle.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub enum MonitorPhase {
    #[default]
    Stopped,
    Starting(RequestId),
    Running,
    Stopping(RequestId),
    /// Starting failed; no automatic retry until the page is entered again.
    Failed(String),
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct InputTest {
    pub monitor: MonitorPhase,
    pub poll_in_flight: Option<RequestId>,
    pub last_sequence: u64,
    pub snapshot: Option<InputSnapshot>,
    pub observations: Observations,
    pub button_count: u16,
    /// The monitor may be (re)started: cleared after a failure, set again on page entry.
    pub start_allowed: bool,
    /// The 60 Hz poll timer is running.
    pub poll_timer_on: bool,
}

/// Wheel identity shown on the force-test card and echoed to the broker.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct ForceTarget {
    pub wheel: ConfigurationId,
    pub model: WheelModel,
    pub vendor_id: u16,
    pub product_id: u16,
    pub revision: u16,
}

impl ForceTarget {
    pub fn of(wheel: &WheelControlInfo) -> Self {
        Self {
            wheel: wheel.configuration_id,
            model: wheel.model,
            vendor_id: wheel.vendor_id,
            product_id: wheel.presented_product_id,
            revision: wheel.version_number,
        }
    }
}

/// The hold-to-run force test.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub struct ForceTest {
    /// Incremented on every new hold; requests carry it.
    pub generation: u64,
    pub held: Option<Hold>,
    /// Incremented to force both hold buttons back to released.
    pub release_epoch: i32,
    /// Why the last hold ended unexpectedly (shown until the next press).
    pub last_error: Option<String>,
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct Hold {
    pub direction: HoldDirection,
    pub target: ForceTarget,
    /// Index of the last request sent for this hold (0 = the start).
    pub last_sent: u32,
    /// Index of the last acknowledged request, if any.
    pub last_acked: Option<u32>,
}

/// What a pending request is for.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum Purpose {
    Refresh,
    SelectWheel,
    LoadProfiles(ConfigurationId),
    RecentApplications,
    BrokerInfo,
    Validate { revision: u64 },
    SaveProfile,
    SaveWheelDefault(ConfigurationId),
    DeleteProfile(Uuid),
    RemoveWheel(ConfigurationId),
    ImportDryRun,
    ImportCommit,
    Export { include_paths: bool },
    StartMonitor,
    InputPoll,
    StopMonitor,
    Diagnostics,
    DiagnosticEvents,
    BundleDiagnostics { include_private: bool },
    BundleEvents { include_private: bool },
    ResetEmergencyStop,
    EmergencyStop,
    ForceTest { generation: u64, index: u32 },
    ForceStop,
}

impl Purpose {
    /// Background polling does not show the busy line.
    pub fn is_background(&self) -> bool {
        matches!(
            self,
            Self::Refresh
                | Self::InputPoll
                | Self::Validate { .. }
                | Self::Diagnostics
                | Self::DiagnosticEvents
                | Self::BrokerInfo
                | Self::RecentApplications
                | Self::ForceTest { .. }
                | Self::ForceStop
                | Self::StopMonitor
        )
    }
}

/// An info-bar message.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct Message {
    pub key: String,
    pub kind: MessageKind,
    pub title: String,
    pub text: String,
    pub action: Option<MessageAction>,
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum MessageAction {
    RetryLaunch,
    StartBroker,
    OpenDiagnostics,
    /// Opens the force-feedback provider details (after a setup run).
    SetupDetails,
}

/// What to do once unsaved changes are resolved.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum Continuation {
    Navigate(Page),
    /// Change the wheel being edited (Wheel page list or Profiles selector).
    EditWheel(ConfigurationId),
    SelectProfile(Uuid),
    NewProfile,
    AddRecent(String),
    Duplicate,
    Import,
    CloseWindow,
    Exit,
}

/// Which editor has unsaved changes.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum EditorKind {
    WheelDefault,
    Profile,
}

/// What a confirmation dialog confirms.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum ConfirmSubject {
    ResetEmergencyStop,
    DeleteProfile {
        wheel: ConfigurationId,
        profile: Uuid,
        name: String,
    },
    RemoveWheel {
        wheel: ConfigurationId,
        name: String,
    },
    StopBroker,
    /// Run the setup tool (install, repair, replace or uninstall).
    Setup(SetupAction),
    /// Restart a broker this UI started so a changed launch option applies.
    RestartBroker {
        active_effects: bool,
    },
    UnsavedChanges {
        editor: EditorKind,
        then: Continuation,
    },
}

#[derive(Clone, Eq, PartialEq, Debug)]
pub struct Confirmation {
    pub token: String,
    pub subject: ConfirmSubject,
    /// The "What will change" section of the dialog is open. Starts closed
    /// for every new confirmation.
    pub details_expanded: bool,
}

/// Diagnostics page data.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub struct Diagnostics {
    pub snapshot: Option<DiagnosticSnapshot>,
    pub events: Option<DiagnosticEventPage>,
    pub filter: SeverityFilter,
    pub snapshot_in_flight: Option<RequestId>,
    pub events_in_flight: Option<RequestId>,
    /// `events` were fetched with a previous filter and the page for the
    /// current one is in flight. They stay on screen meanwhile (dimmed), so
    /// the list keeps its height and the page its scroll position.
    pub events_stale: bool,
    /// Snapshot fetched for a support bundle, waiting for its events.
    pub bundle_snapshot: Option<DiagnosticSnapshot>,
    pub bundle_busy: bool,
    /// Transient UI expanders.
    pub counters_expanded: bool,
}

/// Pending file dialog requested from the host.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum PickPurpose {
    /// Executable for the open profile draft.
    Executable,
    ImportFile,
}

/// Pending file save requested from the host.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum SaveKind {
    ExportProfiles { count: usize },
    SupportBundle { events: usize },
}

#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub struct Workspace {
    /// The wheel being edited on the Wheel and Profiles pages. Local
    /// selection: it never changes which wheel the broker drives.
    pub wheel: Option<ConfigurationId>,
    pub set: Option<WheelProfileSet>,
    pub set_loading: Option<RequestId>,
    /// The user switched from a wheel whose set was shown to `wheel`, whose
    /// set is loading: the Profiles page stays (with empty lists) instead of
    /// being replaced by its loading state.
    pub switching: bool,
    pub selected_profile: Option<Uuid>,
    pub recent: Vec<RecentApplicationInfo>,
    pub recent_search: String,
    pub recent_selected: Option<String>,
    pub details_expanded: bool,
}

/// The force-feedback provider: last status read and the setup flow.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub struct ProviderFlow {
    /// `None` until the first status read finished.
    pub status: Option<ProviderInfo>,
    /// A status read is in flight (single-flight).
    pub reading: bool,
    /// Read again when the current read finishes.
    pub reread: bool,
    /// The setup action in flight, if any; no other action starts meanwhile.
    pub running: Option<SetupAction>,
    /// The last finished action and how it ended (details view).
    pub last: Option<(SetupAction, SetupOutcome)>,
    /// The provider details view is open.
    pub details_open: bool,
    /// Change groups of the last setup run whose item lists are open.
    pub open_groups: BTreeSet<ChangeGroup>,
    /// The "Technical log" section of the details view is open.
    pub log_expanded: bool,
}

/// Launch-at-sign-in setting as reported by the host.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub struct LaunchAtSignIn {
    pub enabled: bool,
    pub error: Option<String>,
}

/// The whole control panel state.
#[derive(Clone, PartialEq, Debug)]
pub struct AppState {
    pub started: bool,
    /// Wall clock of the last timer event (UTC).
    pub now: OffsetDateTime,
    pub utc_offset: UtcOffset,
    /// Windows user name, used to redact support bundles.
    pub user_name: String,
    pub preferences: Preferences,
    pub window: WindowState,
    pub page: Page,
    pub connection: Connection,
    pub host: HostState,
    pub overview: Option<Overview>,
    pub broker_info: Option<BrokerInfo>,
    pub refresh_in_flight: Option<RequestId>,
    pub refresh_ticks: u64,
    pub workspace: Workspace,
    pub wheel_editor: WheelDefaultEditor,
    pub profile_editor: Option<ProfileEditor>,
    pub import: Option<ImportFlow>,
    pub export_busy: bool,
    pub pick: Option<(u64, PickPurpose)>,
    pub saving_file: Option<(u64, SaveKind)>,
    pub input: InputTest,
    pub force: ForceTest,
    pub diagnostics: Diagnostics,
    pub messages: Vec<Message>,
    pub confirm: Option<Confirmation>,
    /// Run after the save started from an unsaved-changes prompt succeeds.
    pub after_save: Option<Continuation>,
    pub pending: BTreeMap<RequestId, Purpose>,
    pub next_id: u64,
    pub launch_at_sign_in: LaunchAtSignIn,
    pub raw_expanded: bool,
    pub provider: ProviderFlow,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            started: false,
            now: OffsetDateTime::UNIX_EPOCH,
            utc_offset: UtcOffset::UTC,
            user_name: String::new(),
            preferences: Preferences::default(),
            window: WindowState::default(),
            page: Page::Overview,
            connection: Connection::Connecting,
            host: HostState::default(),
            overview: None,
            broker_info: None,
            refresh_in_flight: None,
            refresh_ticks: 0,
            workspace: Workspace::default(),
            wheel_editor: WheelDefaultEditor::default(),
            profile_editor: None,
            import: None,
            export_busy: false,
            pick: None,
            saving_file: None,
            input: InputTest::default(),
            force: ForceTest::default(),
            diagnostics: Diagnostics::default(),
            messages: Vec::new(),
            confirm: None,
            after_save: None,
            pending: BTreeMap::new(),
            next_id: 1,
            launch_at_sign_in: LaunchAtSignIn::default(),
            raw_expanded: false,
            provider: ProviderFlow::default(),
        }
    }
}

impl AppState {
    /// Allocates a request ID and records its purpose.
    pub fn begin(&mut self, purpose: Purpose) -> RequestId {
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(id, purpose);
        id
    }

    pub fn wheels(&self) -> &[WheelControlInfo] {
        self.overview.as_ref().map_or(&[], |o| o.wheels.as_slice())
    }

    pub fn wheel(&self, id: ConfigurationId) -> Option<&WheelControlInfo> {
        self.wheels().iter().find(|w| w.configuration_id == id)
    }

    /// The wheel the broker currently drives.
    pub fn selected_wheel(&self) -> Option<&WheelControlInfo> {
        self.wheels().iter().find(|w| w.is_selected)
    }

    /// The wheel being edited.
    pub fn edited_wheel(&self) -> Option<&WheelControlInfo> {
        self.workspace.wheel.and_then(|id| self.wheel(id))
    }

    /// The loaded profile set, if it belongs to the edited wheel.
    pub fn profile_set(&self) -> Option<&WheelProfileSet> {
        self.workspace
            .set
            .as_ref()
            .filter(|s| Some(s.wheel_configuration_id) == self.workspace.wheel)
    }

    pub fn any_dirty(&self) -> bool {
        self.wheel_editor.is_dirty() || self.profile_editor.as_ref().is_some_and(|e| e.is_dirty())
    }

    pub fn is_busy(&self) -> bool {
        self.pending.values().any(|p| !p.is_background())
    }

    /// Why the force test is unavailable, or `None` when it may run.
    pub fn force_block(&self) -> Option<ForceBlock> {
        if !self.connection.is_connected() {
            return Some(ForceBlock::NotConnected);
        }
        let Some(overview) = &self.overview else {
            return Some(ForceBlock::NotConnected);
        };
        if overview.emergency_stop_latched {
            return Some(ForceBlock::EmergencyStop);
        }
        let Some(wheel) = self.selected_wheel() else {
            return Some(ForceBlock::NoWheel);
        };
        if wheel.identity_status != WheelIdentityStatus::Confirmed {
            return Some(ForceBlock::IdentityConflict);
        }
        if !wheel.is_ready || !overview.device_ready {
            return Some(ForceBlock::NotReady);
        }
        if overview.provider_session_count > 0 {
            return Some(ForceBlock::GameConnected);
        }
        None
    }
}

/// Reasons the force test is disabled, each with its own text.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum ForceBlock {
    NotConnected,
    NoWheel,
    NotReady,
    IdentityConflict,
    GameConnected,
    EmergencyStop,
}
