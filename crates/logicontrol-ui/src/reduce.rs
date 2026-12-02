// SPDX-License-Identifier: GPL-3.0-or-later

//! The state machine: [`reduce`] is the only function that changes
//! [`AppState`]. It takes one [`UiEvent`] and returns the [`Effect`]s the
//! outside world must perform (broker requests, timers, dialogs, ...).
//! Completed requests come back as [`UiEvent::Completed`] with the
//! [`RequestId`] the effect carried; a completion whose ID is no longer
//! pending is stale and is dropped.
//!
//! After every event [`reconcile`] re-derives what must be running (input
//! monitor, polling timer) and stops the force test whenever it is no longer
//! allowed, so no single event handler can forget a stop path.

use std::time::Duration;

use logicontrol_client::ClientError;
use logicontrol_common::{ConfigurationId, DeviceId, Severity};
use logicontrol_protocol::catalog;
use logicontrol_protocol::control::{
    BrokerInfo, DeleteProfileRequest, DiagnosticEventPage, DiagnosticPageRequest,
    DiagnosticSnapshot, ForceTestLease, ForceTestRequest, GameProfileInfo, ImportConflictPolicy,
    ImportRequest, ImportSummary, InputSnapshot, Overview, RecentApplicationInfo,
    SetWheelDefaultRequest, UpsertProfileRequest, ValidationIssue, ValidationReport,
    WheelProfileSet, WheelTuningSettings, validate_tuning,
};
use logicontrol_protocol::ipc::{ErrorKind, limits};
use logicontrol_protocol::model::ForceTestDirection;
use time::{OffsetDateTime, UtcOffset};
use uuid::Uuid;

use crate::document;
use crate::input;
use crate::prefs::{Preferences, StopBrokerOnExit, ThemeMode, WindowPlacement};
use crate::provider::{ChangeGroup, ProviderInfo, ProviderState, SetupAction, SetupOutcome};
use crate::state::*;
use crate::strings;

// ============================================================================
// Events
// ============================================================================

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
    /// Shown while the broker is stopped (e.g. "this build has no real broker").
    pub note: Option<String>,
}

/// Broker process events raised by the host (E3).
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

/// Host features that a build may not implement yet.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum Feature {
    FilePicker,
    FileSave,
    Clipboard,
    OpenLink,
    BrokerLaunch,
    BrokerStop,
    LaunchAtSignIn,
    Persistence,
    WindowControl,
    ProviderSetup,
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
    /// The host cannot perform an effect in this build.
    EffectUnavailable(Feature),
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

// ============================================================================
// Effects
// ============================================================================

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
    /// (Re)start a timer; fire [`UiEvent::Timer`]. Restarting resets its phase.
    StartTimer {
        timer: TimerId,
        interval: Duration,
        repeat: bool,
    },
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

type Fx = Vec<Effect>;

// ============================================================================
// Entry point
// ============================================================================

/// Applies one event. The only place [`AppState`] changes.
pub fn reduce(s: &mut AppState, event: UiEvent) -> Vec<Effect> {
    let mut fx = Vec::new();
    handle(s, event, &mut fx);
    reconcile(s, &mut fx);
    fx
}

fn handle(s: &mut AppState, event: UiEvent, fx: &mut Fx) {
    use UiEvent as E;
    match event {
        E::Started(startup) => started(s, startup, fx),
        E::Timer { id, now } => {
            s.now = now;
            timer(s, id, fx);
        }
        E::Completed { id, result } => {
            if let Some(purpose) = s.pending.remove(&id) {
                completed(s, purpose, result, fx);
            }
        }
        E::Superseded { id } => {
            s.pending.remove(&id);
        }
        E::Host(event) => host_event(s, event, fx),
        E::FilePicked { token, outcome } => file_picked(s, token, outcome, fx),
        E::FileSaved { token, outcome } => file_saved(s, token, outcome),
        E::LaunchAtSignInResult { enabled, error } => {
            s.launch_at_sign_in = LaunchAtSignIn { enabled, error };
        }
        E::EffectUnavailable(feature) => unavailable(s, feature),
        E::ProviderStatusRead(info) => {
            s.provider.reading = false;
            s.provider.status = Some(info);
            if std::mem::take(&mut s.provider.reread) {
                read_provider(s, fx);
            }
        }
        E::SetupFinished(outcome) => setup_finished(s, outcome, fx),
        E::ProviderAction(action) => {
            if s.provider.running.is_none() && action_allowed(s, action) {
                ask(s, ConfirmSubject::Setup(action));
            }
        }
        E::ProviderRetry => read_provider(s, fx),
        E::ProviderDetailsOpen(open) => s.provider.details_open = open,
        E::ProviderGroupToggled(key) => {
            if let Some(group) = ChangeGroup::from_key(&key)
                && !s.provider.open_groups.remove(&group)
            {
                s.provider.open_groups.insert(group);
            }
        }
        E::ProviderLogExpanded(open) => s.provider.log_expanded = open,

        E::WindowVisibilityChanged(visible) => window_visible(s, visible, fx),
        E::WindowActiveChanged(active) => s.window.active = active,
        E::WindowCloseRequested => guard(s, Continuation::CloseWindow, fx),
        E::ShowRequested => fx.push(Effect::ShowWindow),
        E::ExitRequested => guard(s, Continuation::Exit, fx),
        E::WindowPlacementChanged(placement) => {
            s.preferences.window = placement;
            persist(fx);
        }

        E::Navigate(page) => {
            if page != s.page {
                guard(s, Continuation::Navigate(page), fx);
            }
        }
        E::EmergencyStop => emergency_stop(s, fx),
        E::ResetEmergencyStopRequested => {
            if s.connection.is_connected()
                && s.overview
                    .as_ref()
                    .is_some_and(|o| o.emergency_stop_latched)
            {
                ask(s, ConfirmSubject::ResetEmergencyStop);
            }
        }
        E::DismissMessage(key) => dismiss(s, &key),
        E::MessageAction(key) => {
            let action = s
                .messages
                .iter()
                .find(|m| m.key == key)
                .and_then(|m| m.action);
            match action {
                Some(MessageAction::RetryLaunch | MessageAction::StartBroker) => {
                    launch_broker(s, fx)
                }
                Some(MessageAction::OpenDiagnostics) => {
                    guard(s, Continuation::Navigate(Page::Diagnostics), fx)
                }
                Some(MessageAction::SetupDetails) => s.provider.details_open = true,
                None => {}
            }
        }
        E::ConfirmDetailsExpanded(open) => {
            if let Some(c) = &mut s.confirm {
                c.details_expanded = open;
            }
        }
        E::ConfirmAccepted(token) => confirm_answer(s, &token, Answer::Accept, fx),
        E::ConfirmAlternate(token) => confirm_answer(s, &token, Answer::Alternate, fx),
        E::ConfirmCancelled(token) => confirm_answer(s, &token, Answer::Cancel, fx),
        E::NavCollapsedChanged(collapsed) => {
            s.preferences.nav_collapsed = collapsed;
            persist(fx);
        }
        E::CopyText(text) => fx.push(Effect::CopyToClipboard(text)),
        E::OpenLink(url) => fx.push(Effect::OpenUrl(url)),

        E::StartBroker | E::RetryLaunch => launch_broker(s, fx),
        E::RefreshRequested => refresh_now(s, fx),

        E::EditWheel(key) => {
            if let Some(id) = parse_config(&key)
                && s.wheel(id).is_some()
                && s.workspace.wheel != Some(id)
            {
                guard(s, Continuation::EditWheel(id), fx);
            }
        }
        E::ProfilesWheelSelected(index) => {
            let id = usize::try_from(index)
                .ok()
                .and_then(|i| s.wheels().get(i))
                .map(|w| w.configuration_id);
            if let Some(id) = id
                && s.workspace.wheel != Some(id)
            {
                guard(s, Continuation::EditWheel(id), fx);
            }
        }
        E::UseThisWheel(key) => use_wheel(s, parse_config(&key), fx),
        E::UseAutomaticSelection => {
            if s.connection.is_connected() {
                force_stop(s, None, fx);
                send(
                    s,
                    fx,
                    Purpose::SelectWheel,
                    Request::SelectWheel { device: None },
                );
            }
        }
        E::RemoveSavedWheel(key) => {
            if let Some(id) = parse_config(&key)
                && s.connection.is_connected()
                && let Some(w) = s.wheel(id)
                && w.device_id.is_none()
            {
                let name = w.display_name.clone();
                ask(s, ConfirmSubject::RemoveWheel { wheel: id, name });
            }
        }
        E::WheelDetailsExpanded(v) => s.workspace.details_expanded = v,
        E::AdvancedExpanded(v) => {
            s.preferences.advanced_expanded = v;
            persist(fx);
        }

        E::TuningValueChanged(target, field, value) => tuning_edit(s, target, fx, |t| {
            apply_field(t, field, value);
        }),
        E::SoftStopToggled(target, on) => tuning_edit(s, target, fx, |t| t.soft_stop_enabled = on),
        E::Save(TuningTarget::WheelDefault) => {
            save_wheel_default(s, fx);
        }
        E::Save(TuningTarget::Profile) => {
            save_profile(s, fx);
        }
        E::Revert(TuningTarget::WheelDefault) => discard(s, EditorKind::WheelDefault),
        E::Revert(TuningTarget::Profile) => discard(s, EditorKind::Profile),

        E::RecentSearchChanged(text) => s.workspace.recent_search = text,
        E::RecentSelected(key) => s.workspace.recent_selected = Some(key),
        E::AddRecentApp(key) => guard(s, Continuation::AddRecent(key), fx),
        E::ExportIncludePathsChanged(v) => {
            s.preferences.export_include_paths = v;
            persist(fx);
        }
        E::NewProfile => guard(s, Continuation::NewProfile, fx),
        E::ImportProfiles => guard(s, Continuation::Import, fx),
        E::ExportProfiles(include_paths) => export_profiles(s, include_paths, fx),
        E::SelectProfile(key) => {
            if let Ok(id) = Uuid::parse_str(&key)
                && s.profile_editor.as_ref().and_then(|e| e.id) != Some(id)
            {
                guard(s, Continuation::SelectProfile(id), fx);
            }
        }
        E::NameEdited(text) => profile_edit(s, fx, "name", |d| d.name = text),
        E::BrowseExecutable => {
            if s.profile_editor.is_some() {
                pick(s, PickPurpose::Executable, fx);
            }
        }
        E::DuplicateProfile => {
            if s.profile_editor.as_ref().is_some_and(|e| !e.is_new()) {
                guard(s, Continuation::Duplicate, fx);
            }
        }
        E::DeleteProfile => {
            if s.connection.is_connected()
                && let (Some(wheel), Some(editor)) = (s.workspace.wheel, &s.profile_editor)
                && let (Some(id), Some(base)) = (editor.id, &editor.base)
            {
                let name = base.name.clone();
                ask(
                    s,
                    ConfirmSubject::DeleteProfile {
                        wheel,
                        profile: id,
                        name,
                    },
                );
            }
        }
        E::ImportPolicyChanged(policy) => {
            if let Some(flow) = &mut s.import
                && flow.policy != policy
                && !matches!(flow.phase, ImportPhase::Committing(_))
            {
                flow.policy = policy;
                dry_run(s, fx);
            }
        }
        E::ImportConfirm => import_commit(s, fx),
        E::ImportCancel => {
            if let Some(flow) = s.import.take()
                && let ImportPhase::DryRun(id) | ImportPhase::Committing(id) = flow.phase
            {
                s.pending.remove(&id);
            }
        }

        E::ResetObservations => s.input.observations.clear(),
        E::ForceTestPressed(direction, true) => force_press(s, direction, fx),
        E::ForceTestPressed(direction, false) => {
            if s.force.held.is_some_and(|h| h.direction == direction) {
                force_stop(s, None, fx);
            }
        }
        E::RawExpanded(v) => s.raw_expanded = v,

        E::ExportSupportBundle(include_private) => {
            s.preferences.bundle_include_private = include_private;
            persist(fx);
            if s.connection.is_connected() && !s.diagnostics.bundle_busy {
                s.diagnostics.bundle_busy = true;
                send(
                    s,
                    fx,
                    Purpose::BundleDiagnostics { include_private },
                    Request::Diagnostics,
                );
            }
        }
        E::BundleIncludePrivateChanged(v) => {
            s.preferences.bundle_include_private = v;
            persist(fx);
        }
        E::SeverityFilterChanged(filter) => {
            if s.diagnostics.filter != filter {
                s.diagnostics.filter = filter;
                if let Some(id) = s.diagnostics.events_in_flight.take() {
                    s.pending.remove(&id);
                }
                // Keep the old rows until the new page arrives: emptying the
                // list would collapse the page's height while the request is
                // in flight, and the page would lose its scroll position.
                fetch_diagnostics(s, fx);
                if s.diagnostics.events_in_flight.is_some() {
                    s.diagnostics.events_stale = s.diagnostics.events.is_some();
                } else {
                    s.diagnostics.events = None;
                    s.diagnostics.events_stale = false;
                }
            }
        }
        E::DiagnosticsRefresh => fetch_diagnostics(s, fx),
        E::CountersExpanded(v) => s.diagnostics.counters_expanded = v,

        E::LaunchAtSignInChanged(enabled) => {
            s.launch_at_sign_in = LaunchAtSignIn {
                enabled,
                error: None,
            };
            fx.push(Effect::SetLaunchAtSignIn(enabled));
        }
        E::StopBroker => {
            if s.overview.as_ref().is_some_and(|o| o.has_active_effects) {
                ask(s, ConfirmSubject::StopBroker);
            } else {
                stop_broker(s, fx);
            }
        }
        E::StopBrokerOnExitChanged(only_if_started) => {
            s.preferences.stop_broker_on_exit = if only_if_started {
                StopBrokerOnExit::OnlyIfStarted
            } else {
                StopBrokerOnExit::Always
            };
            persist(fx);
        }
        E::ThemeModeChanged(mode) => {
            s.preferences.theme_mode = mode;
            persist(fx);
        }
        E::SoftStopPreferenceChanged(enabled) => {
            if s.preferences.enable_soft_stop == enabled {
                return;
            }
            s.preferences.enable_soft_stop = enabled;
            persist(fx);
            // Offer to restart a broker this UI started; an external broker
            // keeps its own options.
            let differs = s
                .broker_info
                .as_ref()
                .is_some_and(|i| i.soft_stop_enabled != enabled);
            if s.connection.is_connected() && s.host.started_by_us && differs {
                let active_effects = s.overview.as_ref().is_some_and(|o| o.has_active_effects);
                ask(s, ConfirmSubject::RestartBroker { active_effects });
            }
        }
    }
}

// ============================================================================
// Provider
// ============================================================================

/// Single-flight provider status read.
fn read_provider(s: &mut AppState, fx: &mut Fx) {
    if s.provider.reading {
        s.provider.reread = true;
        return;
    }
    s.provider.reading = true;
    fx.push(Effect::ReadProviderStatus);
}

/// Which actions the current status offers.
pub fn action_allowed(s: &AppState, action: SetupAction) -> bool {
    let Some(state) = s.provider.status.as_ref().map(|p| p.state) else {
        return false;
    };
    match action {
        SetupAction::Install => state == ProviderState::NotInstalled,
        SetupAction::Repair => {
            matches!(state, ProviderState::NeedsRepair | ProviderState::Installed)
        }
        SetupAction::Replace => state == ProviderState::ForeignProvider,
        SetupAction::Uninstall => {
            matches!(state, ProviderState::Installed | ProviderState::NeedsRepair)
        }
    }
}

fn setup_finished(s: &mut AppState, outcome: SetupOutcome, fx: &mut Fx) {
    let Some(action) = s.provider.running.take() else {
        return;
    };
    let (kind, text) = strings::setup_headline(action, &outcome);
    // A declined prompt changed nothing and has nothing more to show.
    let details = (outcome != SetupOutcome::Declined).then_some(MessageAction::SetupDetails);
    post(s, "setup", kind, "", &text, details);
    s.provider.last = Some((action, outcome));
    s.provider.open_groups.clear();
    s.provider.log_expanded = false;
    read_provider(s, fx);
}

// ============================================================================
// Helpers
// ============================================================================

fn parse_config(key: &str) -> Option<ConfigurationId> {
    Uuid::parse_str(key).ok().map(ConfigurationId)
}

fn send(s: &mut AppState, fx: &mut Fx, purpose: Purpose, request: Request) -> RequestId {
    let id = s.begin(purpose);
    fx.push(Effect::Request { id, request });
    id
}

fn send_safety(s: &mut AppState, fx: &mut Fx, purpose: Purpose, request: SafetyRequest) {
    let id = s.begin(purpose);
    fx.push(Effect::Safety { id, request });
}

fn start_timer(fx: &mut Fx, timer: TimerId) {
    fx.push(Effect::StartTimer {
        timer,
        interval: timer.interval(),
        repeat: timer.repeats(),
    });
}

fn persist(fx: &mut Fx) {
    start_timer(fx, TimerId::PersistPreferences);
}

/// Posts (or replaces) an info-bar message, newest first.
pub fn post(
    s: &mut AppState,
    key: &str,
    kind: MessageKind,
    title: &str,
    text: &str,
    action: Option<MessageAction>,
) {
    dismiss(s, key);
    s.messages.insert(
        0,
        Message {
            key: key.to_owned(),
            kind,
            title: title.to_owned(),
            text: text.to_owned(),
            action,
        },
    );
}

fn dismiss(s: &mut AppState, key: &str) {
    s.messages.retain(|m| m.key != key);
}

fn ask(s: &mut AppState, subject: ConfirmSubject) {
    let token = format!("confirm-{}", s.next_id);
    s.next_id += 1;
    s.confirm = Some(Confirmation {
        token,
        subject,
        details_expanded: false,
    });
}

fn pick(s: &mut AppState, purpose: PickPurpose, fx: &mut Fx) {
    let token = s.next_id;
    s.next_id += 1;
    let kind = match purpose {
        PickPurpose::Executable => PickKind::Executable,
        PickPurpose::ImportFile => PickKind::ImportFile,
    };
    s.pick = Some((token, purpose));
    fx.push(Effect::PickFile { token, kind });
}

fn save_file(s: &mut AppState, kind: SaveKind, name: String, bytes: Vec<u8>, fx: &mut Fx) {
    let token = s.next_id;
    s.next_id += 1;
    s.saving_file = Some((token, kind));
    fx.push(Effect::SaveFile {
        token,
        kind: match kind {
            SaveKind::ExportProfiles { .. } => SaveFileKind::ExportFile,
            SaveKind::SupportBundle { .. } => SaveFileKind::SupportBundle,
        },
        suggested_name: name,
        bytes,
    });
}

fn apply_field(t: &mut WheelTuningSettings, field: TuningField, value: i32) {
    match field {
        TuningField::RangeDegrees => t.range_degrees = value,
        TuningField::MasterPercent => t.master_percent = value,
        TuningField::IdleCenteringPercent => t.idle_autocenter_percent = value,
        TuningField::SoftStopPercent => t.soft_stop_percent = value,
        TuningField::PeriodicPercent => t.periodic_percent = value,
        TuningField::SpringPercent => t.spring_percent = value,
        TuningField::DamperPercent => t.damper_percent = value,
        TuningField::FrictionPercent => t.friction_percent = value,
    }
}

/// Where a broker field name is shown in the profile editor.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum FieldTarget {
    Name,
    Executable,
    Settings,
    Other,
}

pub fn field_target(field: &str) -> FieldTarget {
    match field {
        "name" => FieldTarget::Name,
        "executablePath" => FieldTarget::Executable,
        f if f == "settings" || f.starts_with("settings.") => FieldTarget::Settings,
        _ => FieldTarget::Other,
    }
}

fn issue(field: &str, kind: ErrorKind) -> ValidationIssue {
    ValidationIssue {
        field: field.to_owned(),
        kind,
        message: String::new(),
    }
}

/// Checks a tuning against the wheel model's catalog entry.
pub fn tuning_issue(
    tuning: &WheelTuningSettings,
    model: logicontrol_protocol::model::WheelModel,
) -> Option<ValidationIssue> {
    validate_tuning(tuning, catalog::definition(model))
        .err()
        .map(|e| match e.error_kind() {
            ErrorKind::RangeUnsupported => {
                issue("settings.rangeDegrees", ErrorKind::RangeUnsupported)
            }
            kind => issue("settings", kind),
        })
}

/// All issues of the open profile: local checks (immediate) merged with the
/// broker's last validation, without duplicates.
pub fn profile_issues(s: &AppState) -> Vec<ValidationIssue> {
    let Some(editor) = &s.profile_editor else {
        return Vec::new();
    };
    let d = &editor.draft;
    let mut issues = Vec::new();
    if d.name.trim().is_empty() {
        issues.push(issue("name", ErrorKind::NameRequired));
    } else if d.name.encode_utf16().count() > MAX_NAME_UTF16 {
        issues.push(issue("name", ErrorKind::TextTooLong));
    }
    let exe = d.executable_path.trim();
    if exe.is_empty() {
        issues.push(issue("executablePath", ErrorKind::PathRequired));
    } else if !exe.to_ascii_lowercase().ends_with(".exe") {
        issues.push(issue("executablePath", ErrorKind::PathNotExecutable));
    } else if s.profile_set().is_some_and(|set| {
        set.profiles
            .iter()
            .any(|p| Some(p.id) != editor.id && p.executable_path.eq_ignore_ascii_case(exe))
    }) {
        issues.push(issue("executablePath", ErrorKind::DuplicateExecutable));
    }
    if let Some(set) = s.profile_set()
        && let Some(i) = tuning_issue(&d.settings, set.model)
    {
        issues.push(i);
    }
    for b in &editor.broker_issues {
        // One message per editor field: a local check for the same field wins.
        let target = field_target(&b.field);
        if !issues.iter().any(|i| field_target(&i.field) == target) {
            issues.push(b.clone());
        }
    }
    issues
}

/// Whether the open profile can be saved now.
pub fn can_save_profile(s: &AppState) -> bool {
    s.connection.is_connected()
        && s.profile_editor
            .as_ref()
            .is_some_and(|e| !matches!(e.save, SaveStatus::Saving(_)) && e.is_dirty())
        && profile_issues(s).is_empty()
}

/// Validation problem of the wheel-default draft, if any.
pub fn wheel_default_issue(s: &AppState) -> Option<ValidationIssue> {
    let model = s.edited_wheel()?.model;
    tuning_issue(&s.wheel_editor.draft, model)
}

// ============================================================================
// Lifecycle, timers, connection
// ============================================================================

fn started(s: &mut AppState, startup: Startup, fx: &mut Fx) {
    s.started = true;
    s.now = startup.now;
    s.utc_offset = startup.utc_offset;
    s.user_name = startup.user_name;
    s.preferences = startup.preferences;
    s.window.visible = startup.window_visible;
    s.launch_at_sign_in.enabled = startup.launch_at_sign_in;
    s.host.auto_launch = startup.auto_launch;
    s.host.note = startup.note;
    if let Some(note) = s.host.note.clone() {
        post(
            s,
            "build-note",
            MessageKind::Info,
            strings::MSG_BUILD_NOTE_TITLE,
            &note,
            None,
        );
    }
    read_provider(s, fx);
    if s.window.visible {
        start_timer(fx, TimerId::Refresh);
        refresh_now(s, fx);
    }
}

fn timer(s: &mut AppState, id: TimerId, fx: &mut Fx) {
    match id {
        TimerId::Refresh => {
            if !s.window.visible {
                fx.push(Effect::StopTimer(TimerId::Refresh));
                return;
            }
            s.refresh_ticks += 1;
            refresh_now(s, fx);
            if s.page == Page::Diagnostics && s.refresh_ticks.is_multiple_of(DIAGNOSTICS_POLL_TICKS)
            {
                fetch_diagnostics(s, fx);
            }
        }
        TimerId::InputPoll => {
            if s.input.monitor == MonitorPhase::Running
                && s.input.poll_in_flight.is_none()
                && s.connection.is_connected()
            {
                let after_sequence = s.input.last_sequence;
                let id = send(
                    s,
                    fx,
                    Purpose::InputPoll,
                    Request::InputSnapshot { after_sequence },
                );
                s.input.poll_in_flight = Some(id);
            }
        }
        TimerId::ForceRenew => force_renew(s, fx),
        TimerId::Validate => {
            if s.connection.is_connected()
                && let (Some(wheel), Some(editor)) = (s.workspace.wheel, &s.profile_editor)
            {
                let revision = editor.revision;
                let request = editor.draft.request(wheel, editor.id);
                send(
                    s,
                    fx,
                    Purpose::Validate { revision },
                    Request::ValidateProfile(request),
                );
            }
        }
        TimerId::PersistPreferences => fx.push(Effect::PersistPreferences(s.preferences.clone())),
    }
}

/// Single-flight overview poll. Passes the known revision so an unchanged
/// broker answers "not modified" and nothing is rebuilt.
fn refresh_now(s: &mut AppState, fx: &mut Fx) {
    if s.refresh_in_flight.is_some() || !s.window.visible {
        return;
    }
    let if_changed_since = if s.connection.is_connected() {
        s.overview.as_ref().map(|o| o.revision)
    } else {
        None
    };
    let id = send(
        s,
        fx,
        Purpose::Refresh,
        Request::Overview { if_changed_since },
    );
    s.refresh_in_flight = Some(id);
}

fn window_visible(s: &mut AppState, visible: bool, fx: &mut Fx) {
    let was = s.window.visible;
    s.window.visible = visible;
    if visible && !was {
        start_timer(fx, TimerId::Refresh);
        refresh_now(s, fx);
        read_provider(s, fx);
        if s.page == Page::Diagnostics {
            fetch_diagnostics(s, fx);
        }
    } else if !visible && was {
        fx.push(Effect::StopTimer(TimerId::Refresh));
    }
}

fn is_transport(error: &ClientError) -> bool {
    !matches!(error, ClientError::Broker { .. })
}

/// Marks the broker reachable; on a re-attach reloads what the page shows.
fn on_connected(s: &mut AppState, fx: &mut Fx) {
    if s.connection.is_connected() {
        return;
    }
    let was_lost = matches!(
        s.connection,
        Connection::Lost(_) | Connection::LaunchFailed(_)
    );
    s.connection = Connection::Connected;
    s.host.launching = false;
    s.host.stopping = false;
    s.input.start_allowed = true;
    dismiss(s, "connection");
    dismiss(s, "build-note");
    if was_lost {
        post(
            s,
            "connection",
            MessageKind::Success,
            "",
            strings::MSG_RECONNECTED,
            None,
        );
    }
    send(s, fx, Purpose::BrokerInfo, Request::BrokerInfo);
    match s.page {
        Page::Wheel | Page::Profiles => {
            load_profiles(s, fx);
            if s.page == Page::Profiles {
                send(
                    s,
                    fx,
                    Purpose::RecentApplications,
                    Request::RecentApplications,
                );
            }
        }
        Page::Diagnostics => fetch_diagnostics(s, fx),
        _ => {}
    }
}

/// Handles a transport failure. Reports each change of connection state once.
fn connection_failed(s: &mut AppState, error: ClientError, fx: &mut Fx) {
    let next = match &error {
        ClientError::NotRunning => match &s.connection {
            _ if s.host.stopping => Connection::Stopped,
            Connection::LaunchFailed(f) => Connection::LaunchFailed(f.clone()),
            Connection::Connecting if s.host.launching => Connection::Connecting,
            Connection::Connected | Connection::Lost(_) => Connection::Lost(error.clone()),
            _ => Connection::Stopped,
        },
        ClientError::VersionMismatch {
            broker_major,
            broker_minor,
        } => Connection::VersionMismatch {
            major: *broker_major,
            minor: *broker_minor,
        },
        ClientError::ServerNotOwnedByUser => Connection::NotOwnedByUser,
        ClientError::Timeout | ClientError::Disconnected | ClientError::Protocol(_) => {
            match &s.connection {
                Connection::Lost(previous) => Connection::Lost(previous.clone()),
                _ => Connection::Lost(error.clone()),
            }
        }
        ClientError::Broker { .. } => return,
    };
    let changed = std::mem::discriminant(&next) != std::mem::discriminant(&s.connection);
    let was_connected = s.connection.is_connected();
    s.connection = next;
    if was_connected {
        teardown(s, fx);
    }
    if changed {
        match &s.connection {
            Connection::Lost(e) => {
                // Shown when the window is opened; while it is hidden the tray
                // tooltip and menu status line show the lost connection.
                let detail = strings::connection_lost_detail(e);
                post(
                    s,
                    "connection",
                    MessageKind::Error,
                    strings::STATUS_CONNECTION_LOST,
                    &detail,
                    None,
                )
            }
            Connection::VersionMismatch { major, minor } => post(
                s,
                "connection",
                MessageKind::Error,
                strings::STATUS_VERSION_MISMATCH,
                &strings::version_mismatch(*major, *minor),
                None,
            ),
            Connection::NotOwnedByUser => post(
                s,
                "connection",
                MessageKind::Error,
                strings::STATUS_NOT_OWNED,
                strings::STATUS_NOT_OWNED_DETAIL,
                None,
            ),
            Connection::Stopped => dismiss(s, "connection"),
            _ => {}
        }
    }
    if matches!(s.connection, Connection::Stopped) {
        s.host.stopping = false;
        if std::mem::take(&mut s.host.restart_after_stop) {
            launch_broker(s, fx);
        } else if s.host.auto_launch && !s.host.auto_launch_done {
            s.host.auto_launch_done = true;
            launch_broker(s, fx);
        }
    }
}

/// Everything that depended on the live connection ends.
fn teardown(s: &mut AppState, fx: &mut Fx) {
    s.pending.clear();
    s.refresh_in_flight = None;
    s.workspace.set_loading = None;
    s.input.monitor = MonitorPhase::Stopped;
    s.input.poll_in_flight = None;
    s.diagnostics.snapshot_in_flight = None;
    s.diagnostics.events_in_flight = None;
    if std::mem::take(&mut s.diagnostics.events_stale) {
        s.diagnostics.events = None;
    }
    s.diagnostics.bundle_busy = false;
    s.diagnostics.bundle_snapshot = None;
    s.export_busy = false;
    s.after_save = None;
    s.confirm = None;
    let lost = strings::client_error(&ClientError::Disconnected).to_owned();
    if matches!(s.wheel_editor.save, SaveStatus::Saving(_)) {
        s.wheel_editor.save = SaveStatus::Failed(lost.clone());
    }
    if let Some(e) = &mut s.profile_editor
        && matches!(e.save, SaveStatus::Saving(_))
    {
        e.save = SaveStatus::Failed(lost.clone());
    }
    if let Some(flow) = &mut s.import
        && !matches!(flow.phase, ImportPhase::Preview)
    {
        flow.phase = ImportPhase::Preview;
        flow.error = Some(lost);
    }
    // The broker's lease ends the test anyway; still send the stop, it is harmless.
    force_stop(s, None, fx);
}

fn launch_broker(s: &mut AppState, fx: &mut Fx) {
    if s.connection.is_connected() || s.host.launching {
        return;
    }
    s.host.launching = true;
    s.connection = Connection::Connecting;
    dismiss(s, "connection");
    dismiss(s, "launch");
    fx.push(Effect::LaunchBroker {
        soft_stop: s.preferences.enable_soft_stop,
    });
}

fn stop_broker(s: &mut AppState, fx: &mut Fx) {
    if !s.connection.is_connected() {
        return;
    }
    force_stop(s, None, fx);
    s.host.stopping = true;
    fx.push(Effect::StopBroker);
}

fn host_event(s: &mut AppState, event: HostEvent, fx: &mut Fx) {
    match event {
        HostEvent::BrokerStarted { started_by_us } => {
            s.host.launching = false;
            s.host.started_by_us = started_by_us;
            if !s.connection.is_connected() {
                s.connection = Connection::Connecting;
            }
            refresh_now(s, fx);
        }
        HostEvent::BrokerExited { .. } => {
            s.host.launching = false;
            s.host.started_by_us = false;
            connection_failed(s, ClientError::NotRunning, fx);
        }
        HostEvent::BrokerLaunchFailed(failure) => {
            s.host.launching = false;
            let was_connected = s.connection.is_connected();
            s.connection = Connection::LaunchFailed(failure);
            if was_connected {
                teardown(s, fx);
            }
            post(
                s,
                "launch",
                MessageKind::Error,
                strings::STATUS_LAUNCH_FAILED,
                strings::STATUS_LAUNCH_FAILED_DETAIL,
                Some(MessageAction::RetryLaunch),
            );
        }
        HostEvent::TrayUnavailable(detail) => post(
            s,
            "tray",
            MessageKind::Warning,
            strings::MSG_TRAY_UNAVAILABLE_TITLE,
            &strings::tray_unavailable(&detail),
            None,
        ),
        HostEvent::BrokerStopForced => post(
            s,
            "broker-stop",
            MessageKind::Warning,
            "",
            strings::MSG_BROKER_STOP_FORCED,
            None,
        ),
        HostEvent::BrokerStopFailed(detail) => {
            s.host.stopping = false;
            s.host.restart_after_stop = false;
            post(
                s,
                "broker-stop",
                MessageKind::Error,
                strings::MSG_BROKER_STOP_FAILED_TITLE,
                &strings::broker_stop_failed(&detail),
                None,
            );
        }
    }
}

fn unavailable(s: &mut AppState, feature: Feature) {
    match feature {
        Feature::FilePicker => s.pick = None,
        Feature::FileSave => s.saving_file = None,
        Feature::BrokerLaunch => {
            s.host.launching = false;
            if matches!(s.connection, Connection::Connecting) {
                s.connection = Connection::Stopped;
            }
        }
        Feature::BrokerStop => {
            s.host.stopping = false;
            s.host.restart_after_stop = false;
        }
        Feature::ProviderSetup => s.provider.running = None,
        _ => {}
    }
    post(
        s,
        "unavailable",
        MessageKind::Info,
        "",
        &strings::not_available(feature),
        None,
    );
}

// ============================================================================
// Completions
// ============================================================================

fn completed(
    s: &mut AppState,
    purpose: Purpose,
    result: Result<Response, ClientError>,
    fx: &mut Fx,
) {
    // A transport failure first updates the connection; the purpose then
    // cleans up its own state below.
    if let Err(e) = &result
        && is_transport(e)
    {
        connection_failed(s, e.clone(), fx);
    } else if result.is_ok() && !matches!(purpose, Purpose::EmergencyStop | Purpose::ForceStop) {
        on_connected(s, fx);
    }
    match (purpose, result) {
        (Purpose::Refresh, r) => {
            s.refresh_in_flight = None;
            if let Ok(Response::Overview(Some(overview))) = r {
                apply_overview(s, overview, fx);
            }
        }
        (Purpose::SelectWheel, Ok(Response::SelectWheel(overview))) => {
            apply_overview(s, overview, fx);
        }
        (Purpose::LoadProfiles(wheel), r) => {
            if s.workspace
                .set_loading
                .is_some_and(|id| !s.pending.contains_key(&id))
            {
                s.workspace.set_loading = None;
            }
            match r {
                Ok(Response::Profiles(set)) if Some(wheel) == s.workspace.wheel => {
                    install_set(s, set)
                }
                Err(e) if !is_transport(&e) => report_error(s, "profiles", &e),
                _ => {}
            }
        }
        (Purpose::RecentApplications, Ok(Response::RecentApplications(list))) => {
            s.workspace.recent = list;
        }
        (Purpose::BrokerInfo, Ok(Response::BrokerInfo(info))) => s.broker_info = Some(info),
        (Purpose::Validate { revision }, Ok(Response::ValidateProfile(report))) => {
            if let Some(editor) = &mut s.profile_editor
                && editor.revision == revision
            {
                editor.broker_issues = report.issues;
            }
        }
        (Purpose::SaveProfile, r) => profile_saved(s, r, fx),
        (Purpose::SaveWheelDefault(wheel), r) => wheel_default_saved(s, wheel, r, fx),
        (Purpose::DeleteProfile(id), r) => match r {
            Ok(_) => {
                if let Some(set) = &mut s.workspace.set {
                    set.profiles.retain(|p| p.id != id);
                }
                if s.profile_editor.as_ref().and_then(|e| e.id) == Some(id) {
                    s.profile_editor = None;
                    s.workspace.selected_profile = None;
                    open_default_profile(s);
                }
                post(
                    s,
                    "profiles",
                    MessageKind::Success,
                    "",
                    strings::MSG_PROFILE_DELETED,
                    None,
                );
                load_profiles(s, fx);
            }
            Err(e) if !is_transport(&e) => report_error(s, "profiles", &e),
            Err(_) => {}
        },
        (Purpose::RemoveWheel(wheel), r) => match r {
            Ok(_) => {
                if s.workspace.wheel == Some(wheel) {
                    clear_workspace(s);
                }
                if let Some(o) = &mut s.overview {
                    o.wheels.retain(|w| w.configuration_id != wheel);
                }
                post(
                    s,
                    "wheel",
                    MessageKind::Success,
                    "",
                    strings::MSG_WHEEL_REMOVED,
                    None,
                );
                pick_workspace_wheel(s, fx);
                refresh_now(s, fx);
            }
            Err(e) if !is_transport(&e) => report_error(s, "wheel", &e),
            Err(_) => {}
        },
        (Purpose::ImportDryRun, r) => {
            if let Some(flow) = &mut s.import {
                match r {
                    Ok(Response::ImportProfiles(summary)) => {
                        flow.summary = Some(summary);
                        flow.phase = ImportPhase::Preview;
                        flow.error = None;
                    }
                    Err(e) if !is_transport(&e) => {
                        s.import = None;
                        report_error(s, "import", &e);
                    }
                    _ => {}
                }
            }
        }
        (Purpose::ImportCommit, r) => import_committed(s, r, fx),
        (Purpose::Export { include_paths }, r) => {
            s.export_busy = false;
            match r {
                Ok(Response::Profiles(set)) => {
                    let doc = document::build_export(set.model, &set.profiles, include_paths);
                    let count = doc.profiles.len();
                    save_file(
                        s,
                        SaveKind::ExportProfiles { count },
                        document::export_file_name(set.model),
                        document::export_bytes(&doc),
                        fx,
                    );
                }
                Err(e) if !is_transport(&e) => report_error(s, "export", &e),
                _ => {}
            }
        }
        (Purpose::StartMonitor, r) => match r {
            Ok(_) => {
                if matches!(s.input.monitor, MonitorPhase::Starting(_)) {
                    s.input.monitor = MonitorPhase::Running;
                }
            }
            Err(e) => {
                s.input.monitor = if is_transport(&e) {
                    MonitorPhase::Stopped
                } else {
                    MonitorPhase::Failed(strings::client_error(&e).to_owned())
                };
                s.input.start_allowed = false;
            }
        },
        (Purpose::StopMonitor, _) => {
            if matches!(s.input.monitor, MonitorPhase::Stopping(_)) {
                s.input.monitor = MonitorPhase::Stopped;
            }
        }
        (Purpose::InputPoll, r) => {
            s.input.poll_in_flight = None;
            match r {
                Ok(Response::InputSnapshot(Some(snapshot))) => {
                    if s.input.monitor == MonitorPhase::Running {
                        apply_snapshot(s, snapshot);
                    }
                }
                Err(e) if !is_transport(&e) => {
                    s.input.monitor = MonitorPhase::Failed(strings::client_error(&e).to_owned());
                    s.input.start_allowed = false;
                }
                _ => {}
            }
        }
        (Purpose::Diagnostics, r) => {
            s.diagnostics.snapshot_in_flight = None;
            if let Ok(Response::Diagnostics(snapshot)) = r {
                s.diagnostics.snapshot = Some(snapshot);
            }
        }
        (Purpose::DiagnosticEvents, r) => {
            s.diagnostics.events_in_flight = None;
            if let Ok(Response::DiagnosticEvents(page)) = r {
                s.diagnostics.events = Some(page);
            } else if s.diagnostics.events_stale {
                // Rows of another filter must not stay as if they matched.
                s.diagnostics.events = None;
            }
            s.diagnostics.events_stale = false;
        }
        (Purpose::BundleDiagnostics { include_private }, r) => match r {
            Ok(Response::Diagnostics(snapshot)) => {
                s.diagnostics.bundle_snapshot = Some(snapshot);
                send(
                    s,
                    fx,
                    Purpose::BundleEvents { include_private },
                    Request::DiagnosticEvents(DiagnosticPageRequest {
                        offset: 0,
                        count: crate::bundle::MAX_BUNDLE_EVENTS as u32,
                        min_severity: None,
                    }),
                );
            }
            Err(e) => {
                s.diagnostics.bundle_busy = false;
                if !is_transport(&e) {
                    report_error(s, "bundle", &e);
                }
            }
            _ => s.diagnostics.bundle_busy = false,
        },
        (Purpose::BundleEvents { include_private }, r) => {
            s.diagnostics.bundle_busy = false;
            let snapshot = s.diagnostics.bundle_snapshot.take();
            match (r, snapshot) {
                (Ok(Response::DiagnosticEvents(page)), Some(snapshot)) => {
                    match crate::bundle::build_support_bundle(
                        &snapshot,
                        &page.entries,
                        include_private,
                        &s.user_name,
                        s.now.to_offset(s.utc_offset),
                    ) {
                        Ok(bundle) => save_file(
                            s,
                            SaveKind::SupportBundle {
                                events: bundle.event_count,
                            },
                            bundle.file_name,
                            bundle.bytes,
                            fx,
                        ),
                        Err(e) => post(
                            s,
                            "bundle",
                            MessageKind::Error,
                            "",
                            &strings::bundle_failed(&e.0),
                            None,
                        ),
                    }
                }
                (Err(e), _) if !is_transport(&e) => report_error(s, "bundle", &e),
                _ => {}
            }
        }
        (Purpose::ResetEmergencyStop, r) => match r {
            Ok(_) => {
                dismiss(s, "estop");
                refresh_now(s, fx);
            }
            Err(e) if !is_transport(&e) => report_error(s, "estop", &e),
            Err(_) => {}
        },
        (Purpose::EmergencyStop, r) => match r {
            Ok(_) => {
                if let Some(o) = &mut s.overview {
                    o.emergency_stop_latched = true;
                }
                refresh_now(s, fx);
            }
            Err(e) => post(
                s,
                "estop",
                MessageKind::Error,
                strings::MSG_EMERGENCY_FAILED_TITLE,
                &strings::emergency_failed(&e),
                None,
            ),
        },
        (Purpose::ForceTest { generation, index }, r) => force_result(s, generation, index, r, fx),
        (Purpose::ForceStop | Purpose::Validate { .. }, _) => {}
        (_, Err(e)) if !is_transport(&e) => report_error(s, "error", &e),
        _ => {}
    }
}

/// Shows a broker refusal as a specific sentence in the info bar.
fn report_error(s: &mut AppState, key: &str, error: &ClientError) {
    post(
        s,
        key,
        MessageKind::Error,
        "",
        strings::client_error(error),
        None,
    );
}

// ============================================================================
// Overview
// ============================================================================

fn apply_overview(s: &mut AppState, overview: Overview, fx: &mut Fx) {
    let was_latched = s
        .overview
        .as_ref()
        .is_some_and(|o| o.emergency_stop_latched);
    let latched = overview.emergency_stop_latched;
    s.overview = Some(overview);
    if latched && !was_latched {
        post(
            s,
            "estop",
            MessageKind::Error,
            strings::MSG_EMERGENCY_TITLE,
            strings::MSG_EMERGENCY_TEXT,
            None,
        );
    } else if !latched && was_latched {
        dismiss(s, "estop");
    }

    // The edited wheel disappeared (removed elsewhere): its drafts go with it.
    if let Some(id) = s.workspace.wheel
        && s.wheel(id).is_none()
    {
        if s.any_dirty() {
            post(
                s,
                "wheel",
                MessageKind::Warning,
                "",
                strings::MSG_WHEEL_GONE_DISCARDED,
                None,
            );
        }
        clear_workspace(s);
    }
    pick_workspace_wheel(s, fx);

    // Confirmations whose subject is gone are cancelled.
    let cancel = match s.confirm.as_ref().map(|c| &c.subject) {
        Some(ConfirmSubject::RemoveWheel { wheel, .. }) => {
            s.wheel(*wheel).is_none_or(|w| w.device_id.is_some())
        }
        Some(ConfirmSubject::ResetEmergencyStop) => !latched,
        _ => false,
    };
    if cancel {
        s.confirm = None;
    }
}

fn clear_workspace(s: &mut AppState) {
    if let Some(id) = s.workspace.set_loading.take() {
        s.pending.remove(&id);
    }
    s.workspace.wheel = None;
    s.workspace.set = None;
    s.workspace.switching = false;
    s.workspace.selected_profile = None;
    s.wheel_editor = WheelDefaultEditor::default();
    s.profile_editor = None;
    if let Some(Confirmation {
        subject: ConfirmSubject::DeleteProfile { .. } | ConfirmSubject::UnsavedChanges { .. },
        ..
    }) = &s.confirm
    {
        s.confirm = None;
    }
}

/// Picks the wheel to edit when none is: the active wheel, else the first.
fn pick_workspace_wheel(s: &mut AppState, fx: &mut Fx) {
    if s.workspace.wheel.is_some() {
        return;
    }
    let id = s
        .selected_wheel()
        .or_else(|| s.wheels().first())
        .map(|w| w.configuration_id);
    if let Some(id) = id {
        s.workspace.wheel = Some(id);
        if matches!(s.page, Page::Wheel | Page::Profiles) {
            load_profiles(s, fx);
        }
    }
}

fn use_wheel(s: &mut AppState, id: Option<ConfigurationId>, fx: &mut Fx) {
    let Some(wheel) = id.and_then(|id| s.wheel(id)) else {
        return;
    };
    let Some(device) = wheel.device_id else {
        return;
    };
    if !s.connection.is_connected() {
        return;
    }
    force_stop(s, None, fx);
    send(
        s,
        fx,
        Purpose::SelectWheel,
        Request::SelectWheel {
            device: Some(device),
        },
    );
}

// ============================================================================
// Profile set, editors, guard
// ============================================================================

fn load_profiles(s: &mut AppState, fx: &mut Fx) {
    if !s.connection.is_connected() {
        return;
    }
    let Some(wheel) = s.workspace.wheel else {
        return;
    };
    if let Some(old) = s.workspace.set_loading.take() {
        s.pending.remove(&old);
    }
    let id = send(
        s,
        fx,
        Purpose::LoadProfiles(wheel),
        Request::Profiles { wheel },
    );
    s.workspace.set_loading = Some(id);
}

fn install_set(s: &mut AppState, set: WheelProfileSet) {
    let wheel = set.wheel_configuration_id;
    let default = set.default_settings;
    s.workspace.set = Some(set);
    s.workspace.switching = false;

    let same_wheel = s.wheel_editor.wheel == Some(wheel);
    if !same_wheel || !s.wheel_editor.is_dirty() {
        let keep_status = same_wheel && s.wheel_editor.save == SaveStatus::Saved;
        s.wheel_editor = WheelDefaultEditor {
            wheel: Some(wheel),
            loaded: Some(default),
            draft: default,
            save: if keep_status {
                SaveStatus::Saved
            } else {
                SaveStatus::Idle
            },
        };
    } else {
        s.wheel_editor.loaded = Some(default);
    }

    let exists = |s: &AppState, id: Uuid| {
        s.workspace
            .set
            .as_ref()
            .is_some_and(|set| set.profiles.iter().any(|p| p.id == id))
    };
    match &s.profile_editor {
        Some(editor) if editor.is_dirty() => {
            if let Some(id) = editor.id
                && !exists(s, id)
            {
                // Deleted elsewhere: keep the edits as a new profile.
                if let Some(e) = &mut s.profile_editor {
                    e.id = None;
                    e.base = None;
                }
                s.workspace.selected_profile = None;
                post(
                    s,
                    "profiles",
                    MessageKind::Warning,
                    "",
                    strings::MSG_PROFILE_GONE_KEPT,
                    None,
                );
            }
        }
        Some(editor) if !editor.is_new() => {
            // Clean: follow the store (it may have been changed elsewhere).
            let id = editor.id;
            let fresh = s
                .workspace
                .set
                .as_ref()
                .and_then(|set| set.profiles.iter().find(|p| Some(p.id) == id).cloned());
            match fresh {
                Some(p) => {
                    let save = s.profile_editor.as_ref().map(|e| e.save.clone());
                    open_profile(s, p);
                    if let (Some(e), Some(SaveStatus::Saved)) = (&mut s.profile_editor, save) {
                        e.save = SaveStatus::Saved;
                    }
                }
                None => {
                    s.profile_editor = None;
                    s.workspace.selected_profile = None;
                    open_default_profile(s);
                }
            }
        }
        Some(_) => {}
        None => open_default_profile(s),
    }

    if let Some(Confirmation {
        subject: ConfirmSubject::DeleteProfile { profile, .. },
        ..
    }) = &s.confirm
        && !exists(s, *profile)
    {
        s.confirm = None;
    }
}

/// Opens the previously selected profile, else the first, else nothing.
fn open_default_profile(s: &mut AppState) {
    let Some(set) = s.profile_set() else {
        return;
    };
    let previous = s.workspace.selected_profile;
    let profile = previous
        .and_then(|id| set.profiles.iter().find(|p| p.id == id))
        .or_else(|| set.profiles.first())
        .cloned();
    match profile {
        Some(p) => open_profile(s, p),
        None => {
            s.profile_editor = None;
            s.workspace.selected_profile = None;
        }
    }
}

fn open_profile(s: &mut AppState, p: GameProfileInfo) {
    s.workspace.selected_profile = Some(p.id);
    s.profile_editor = Some(ProfileEditor {
        id: Some(p.id),
        draft: ProfileDraft::from_profile(&p),
        base: Some(p),
        revision: 0,
        broker_issues: Vec::new(),
        save: SaveStatus::Idle,
    });
}

fn open_new(s: &mut AppState, draft: ProfileDraft, fx: &mut Fx) {
    s.workspace.selected_profile = None;
    s.profile_editor = Some(ProfileEditor {
        id: None,
        base: None,
        draft,
        revision: 1,
        broker_issues: Vec::new(),
        save: SaveStatus::Idle,
    });
    start_timer(fx, TimerId::Validate);
}

fn tuning_edit(
    s: &mut AppState,
    target: TuningTarget,
    fx: &mut Fx,
    edit: impl FnOnce(&mut WheelTuningSettings),
) {
    match target {
        TuningTarget::WheelDefault => {
            if s.wheel_editor.loaded.is_none() {
                return;
            }
            edit(&mut s.wheel_editor.draft);
            if !matches!(s.wheel_editor.save, SaveStatus::Saving(_)) {
                s.wheel_editor.save = SaveStatus::Idle;
            }
        }
        TuningTarget::Profile => profile_edit(s, fx, "settings", |d| edit(&mut d.settings)),
    }
}

/// Applies an edit to the profile draft, drops the broker's issues for the
/// edited field and schedules a debounced validation.
fn profile_edit(s: &mut AppState, fx: &mut Fx, field: &str, edit: impl FnOnce(&mut ProfileDraft)) {
    let Some(editor) = &mut s.profile_editor else {
        return;
    };
    edit(&mut editor.draft);
    editor.revision += 1;
    let target = field_target(field);
    editor
        .broker_issues
        .retain(|i| field_target(&i.field) != target);
    if !matches!(editor.save, SaveStatus::Saving(_)) {
        editor.save = SaveStatus::Idle;
    }
    start_timer(fx, TimerId::Validate);
}

fn save_wheel_default(s: &mut AppState, fx: &mut Fx) -> bool {
    let Some(wheel) = s.wheel_editor.wheel else {
        return false;
    };
    if !s.connection.is_connected()
        || !s.wheel_editor.is_dirty()
        || matches!(s.wheel_editor.save, SaveStatus::Saving(_))
        || wheel_default_issue(s).is_some()
    {
        return false;
    }
    let settings = s.wheel_editor.draft;
    let id = send(
        s,
        fx,
        Purpose::SaveWheelDefault(wheel),
        Request::SetWheelDefault(SetWheelDefaultRequest {
            wheel_configuration_id: wheel,
            settings,
        }),
    );
    s.wheel_editor.save = SaveStatus::Saving(id);
    true
}

fn wheel_default_saved(
    s: &mut AppState,
    wheel: ConfigurationId,
    r: Result<Response, ClientError>,
    fx: &mut Fx,
) {
    if s.wheel_editor.wheel != Some(wheel) {
        return;
    }
    match r {
        Ok(Response::SetWheelDefault(set)) => {
            s.wheel_editor.loaded = Some(set.default_settings);
            s.wheel_editor.save = SaveStatus::Saved;
            if s.workspace.wheel == Some(wheel) {
                s.workspace.set = Some(set);
            }
            if let Some(next) = s.after_save.take() {
                guard(s, next, fx);
            }
        }
        Err(e) => {
            s.after_save = None;
            if !is_transport(&e) {
                s.wheel_editor.save = SaveStatus::Failed(strings::client_error(&e).to_owned());
            }
        }
        Ok(_) => {}
    }
}

fn save_profile(s: &mut AppState, fx: &mut Fx) -> bool {
    if !can_save_profile(s) {
        return false;
    }
    let (Some(wheel), Some(editor)) = (s.workspace.wheel, &s.profile_editor) else {
        return false;
    };
    let request = editor.draft.request(wheel, editor.id);
    let id = send(s, fx, Purpose::SaveProfile, Request::UpsertProfile(request));
    if let Some(e) = &mut s.profile_editor {
        e.save = SaveStatus::Saving(id);
    }
    true
}

fn profile_saved(s: &mut AppState, r: Result<Response, ClientError>, fx: &mut Fx) {
    match r {
        Ok(Response::UpsertProfile(info)) => {
            if let Some(set) = &mut s.workspace.set
                && set.wheel_configuration_id == info.wheel_configuration_id
            {
                match set.profiles.iter_mut().find(|p| p.id == info.id) {
                    Some(p) => *p = info.clone(),
                    None => set.profiles.push(info.clone()),
                }
            }
            if let Some(editor) = &mut s.profile_editor {
                editor.id = Some(info.id);
                editor.base = Some(info.clone());
                editor.save = SaveStatus::Saved;
                editor.broker_issues.clear();
            }
            s.workspace.selected_profile = Some(info.id);
            post(
                s,
                "profiles",
                MessageKind::Success,
                "",
                &strings::profile_saved(&info.name),
                None,
            );
            load_profiles(s, fx);
            if let Some(next) = s.after_save.take() {
                guard(s, next, fx);
            }
        }
        Err(e) => {
            s.after_save = None;
            if is_transport(&e) {
                return;
            }
            let Some(editor) = &mut s.profile_editor else {
                return;
            };
            match &e {
                ClientError::Broker { kind, field, .. }
                    if field
                        .as_deref()
                        .is_some_and(|f| field_target(f) != FieldTarget::Other) =>
                {
                    let field = field.clone().unwrap_or_default();
                    editor.broker_issues.retain(|i| i.field != field);
                    editor.broker_issues.push(issue(&field, *kind));
                    editor.save = SaveStatus::Idle;
                }
                _ => editor.save = SaveStatus::Failed(strings::client_error(&e).to_owned()),
            }
        }
        Ok(_) => {}
    }
}

/// Throws away the unsaved edits of one editor.
fn discard(s: &mut AppState, editor: EditorKind) {
    match editor {
        EditorKind::WheelDefault => {
            if let Some(loaded) = s.wheel_editor.loaded {
                s.wheel_editor.draft = loaded;
                s.wheel_editor.save = SaveStatus::Idle;
            }
        }
        EditorKind::Profile => match &mut s.profile_editor {
            Some(e) if e.is_new() => {
                s.profile_editor = None;
                open_default_profile(s);
            }
            Some(e) => {
                if let Some(base) = &e.base {
                    e.draft = ProfileDraft::from_profile(base);
                }
                e.revision += 1;
                e.broker_issues.clear();
                e.save = SaveStatus::Idle;
            }
            None => {}
        },
    }
}

/// The dirty editor a continuation would leave behind, if any.
fn dirty_for(s: &AppState, next: &Continuation) -> Option<EditorKind> {
    let wheel = s
        .wheel_editor
        .is_dirty()
        .then_some(EditorKind::WheelDefault);
    let profile = s
        .profile_editor
        .as_ref()
        .is_some_and(|e| e.is_dirty())
        .then_some(EditorKind::Profile);
    match next {
        Continuation::Navigate(_) => match s.page {
            Page::Wheel => wheel,
            Page::Profiles => profile,
            _ => None,
        },
        Continuation::EditWheel(_) | Continuation::CloseWindow | Continuation::Exit => {
            wheel.or(profile)
        }
        Continuation::SelectProfile(_)
        | Continuation::NewProfile
        | Continuation::AddRecent(_)
        | Continuation::Duplicate
        | Continuation::Import => profile,
    }
}

/// Runs `next` now, or first asks Save / Discard / Cancel about unsaved changes.
fn guard(s: &mut AppState, next: Continuation, fx: &mut Fx) {
    match dirty_for(s, &next) {
        Some(editor) => ask(s, ConfirmSubject::UnsavedChanges { editor, then: next }),
        None => run(s, next, fx),
    }
}

fn run(s: &mut AppState, next: Continuation, fx: &mut Fx) {
    match next {
        Continuation::Navigate(page) => {
            s.page = page;
            match page {
                Page::Wheel | Page::Profiles => {
                    pick_workspace_wheel(s, fx);
                    load_profiles(s, fx);
                    if page == Page::Profiles && s.connection.is_connected() {
                        send(
                            s,
                            fx,
                            Purpose::RecentApplications,
                            Request::RecentApplications,
                        );
                    }
                }
                Page::InputTest => {
                    s.input.start_allowed = true;
                    if matches!(s.input.monitor, MonitorPhase::Failed(_)) {
                        s.input.monitor = MonitorPhase::Stopped;
                    }
                }
                Page::Diagnostics => fetch_diagnostics(s, fx),
                Page::Overview | Page::Settings => {}
            }
        }
        Continuation::EditWheel(id) => {
            let had_set = s.workspace.set.is_some();
            clear_workspace(s);
            s.workspace.wheel = Some(id);
            s.workspace.switching = had_set;
            load_profiles(s, fx);
        }
        Continuation::SelectProfile(id) => {
            if let Some(p) = s
                .profile_set()
                .and_then(|set| set.profiles.iter().find(|p| p.id == id))
                .cloned()
            {
                open_profile(s, p);
            }
        }
        Continuation::NewProfile => {
            if let Some(set) = s.profile_set() {
                let draft = ProfileDraft {
                    name: strings::NEW_PROFILE_NAME.to_owned(),
                    settings: set.default_settings,
                    ..ProfileDraft::default()
                };
                open_new(s, draft, fx);
            }
        }
        Continuation::AddRecent(key) => add_recent(s, &key, fx),
        Continuation::Duplicate => {
            if let Some(e) = &s.profile_editor
                && let Some(base) = &e.base
            {
                let draft = ProfileDraft {
                    name: strings::copy_name(&base.name),
                    executable_path: String::new(),
                    product_name: base.product_name.clone(),
                    publisher: base.publisher.clone(),
                    settings: base.settings,
                };
                open_new(s, draft, fx);
                pick(s, PickPurpose::Executable, fx);
            }
        }
        Continuation::Import => {
            if s.connection.is_connected() && s.profile_set().is_some() {
                pick(s, PickPurpose::ImportFile, fx);
            }
        }
        Continuation::CloseWindow => {
            s.window.visible = false;
            fx.push(Effect::StopTimer(TimerId::Refresh));
            fx.push(Effect::HideWindow);
        }
        Continuation::Exit => {
            force_stop(s, None, fx);
            s.window.visible = false;
            s.page = Page::Overview;
            if matches!(
                s.input.monitor,
                MonitorPhase::Running | MonitorPhase::Starting(_)
            ) && s.connection.is_connected()
            {
                let id = send(s, fx, Purpose::StopMonitor, Request::StopInputMonitor);
                s.input.monitor = MonitorPhase::Stopping(id);
            }
            let stop_broker = s.connection.is_connected()
                && (s.preferences.stop_broker_on_exit == StopBrokerOnExit::Always
                    || s.host.started_by_us);
            fx.push(Effect::PersistPreferences(s.preferences.clone()));
            fx.push(Effect::Exit { stop_broker });
        }
    }
}

fn add_recent(s: &mut AppState, key: &str, fx: &mut Fx) {
    let Some(app) = s
        .workspace
        .recent
        .iter()
        .find(|a| a.executable_path == key)
        .cloned()
    else {
        return;
    };
    let Some(set) = s.profile_set() else {
        return;
    };
    if let Some(existing) = set
        .profiles
        .iter()
        .find(|p| p.executable_path.eq_ignore_ascii_case(&app.executable_path))
        .cloned()
    {
        let name = existing.name.clone();
        open_profile(s, existing);
        post(
            s,
            "profiles",
            MessageKind::Info,
            "",
            &strings::already_has_profile(&name),
            None,
        );
        return;
    }
    let name = if app.product_name.trim().is_empty() {
        document::file_stem(&app.executable_path).to_owned()
    } else {
        app.product_name.clone()
    };
    let draft = ProfileDraft {
        name,
        executable_path: app.executable_path.clone(),
        product_name: app.product_name.clone(),
        publisher: app.publisher.clone(),
        settings: set.default_settings,
    };
    open_new(s, draft, fx);
}

enum Answer {
    Accept,
    Alternate,
    Cancel,
}

fn confirm_answer(s: &mut AppState, token: &str, answer: Answer, fx: &mut Fx) {
    if s.confirm.as_ref().is_none_or(|c| c.token != token) {
        return; // stale or duplicate
    }
    let Some(Confirmation { subject, .. }) = s.confirm.take() else {
        return;
    };
    match (subject, answer) {
        (_, Answer::Cancel) => {}
        (ConfirmSubject::UnsavedChanges { editor, then }, Answer::Accept) => {
            let started = match editor {
                EditorKind::WheelDefault => save_wheel_default(s, fx),
                EditorKind::Profile => save_profile(s, fx),
            };
            if started {
                s.after_save = Some(then);
            }
        }
        (ConfirmSubject::UnsavedChanges { editor, then }, Answer::Alternate) => {
            discard(s, editor);
            guard(s, then, fx);
        }
        (_, Answer::Alternate) => {}
        (ConfirmSubject::ResetEmergencyStop, Answer::Accept) => {
            if s.connection.is_connected() {
                send(
                    s,
                    fx,
                    Purpose::ResetEmergencyStop,
                    Request::ResetEmergencyStop,
                );
            }
        }
        (ConfirmSubject::DeleteProfile { wheel, profile, .. }, Answer::Accept) => {
            if s.connection.is_connected() {
                send(
                    s,
                    fx,
                    Purpose::DeleteProfile(profile),
                    Request::DeleteProfile(DeleteProfileRequest {
                        wheel_configuration_id: wheel,
                        profile_id: profile,
                    }),
                );
            }
        }
        (ConfirmSubject::RemoveWheel { wheel, .. }, Answer::Accept) => {
            if s.connection.is_connected() && s.wheel(wheel).is_some_and(|w| w.device_id.is_none())
            {
                send(
                    s,
                    fx,
                    Purpose::RemoveWheel(wheel),
                    Request::RemoveWheelConfiguration { wheel },
                );
            }
        }
        (ConfirmSubject::StopBroker, Answer::Accept) => stop_broker(s, fx),
        (ConfirmSubject::Setup(action), Answer::Accept) => {
            if s.provider.running.is_none() && action_allowed(s, action) {
                s.provider.running = Some(action);
                fx.push(Effect::RunSetup(action));
            }
        }
        (ConfirmSubject::RestartBroker { .. }, Answer::Accept) => {
            if s.connection.is_connected() && s.host.started_by_us {
                s.host.restart_after_stop = true;
                stop_broker(s, fx);
            }
        }
    }
}

// ============================================================================
// Files, import, export
// ============================================================================

fn file_picked(s: &mut AppState, token: u64, outcome: PickOutcome, fx: &mut Fx) {
    let Some((expected, purpose)) = s.pick.clone() else {
        return;
    };
    if expected != token {
        return;
    }
    s.pick = None;
    match (purpose, outcome) {
        (
            PickPurpose::Executable,
            PickOutcome::Executable {
                path,
                product_name,
                publisher,
            },
        ) => {
            let product = product_name
                .filter(|p| !p.trim().is_empty())
                .unwrap_or_else(|| document::file_stem(&path).to_owned());
            let is_new = s.profile_editor.as_ref().is_some_and(ProfileEditor::is_new);
            profile_edit(s, fx, "executablePath", |d| {
                d.executable_path = path;
                d.product_name = product.clone();
                d.publisher = publisher.unwrap_or_default();
            });
            // Only a new profile takes its name from the executable; renaming
            // an existing profile because its executable moved would surprise.
            if is_new {
                profile_edit(s, fx, "name", |d| d.name = product);
            }
        }
        (PickPurpose::ImportFile, PickOutcome::ImportFile { file_name, bytes }) => {
            let (Some(set), true) = (s.profile_set(), s.connection.is_connected()) else {
                return;
            };
            let wheel = set.wheel_configuration_id;
            match document::parse_import(&bytes, set.model) {
                Ok(document) => {
                    s.import = Some(ImportFlow {
                        file_name,
                        wheel,
                        document,
                        policy: ImportConflictPolicy::Skip,
                        summary: None,
                        phase: ImportPhase::Preview,
                        error: None,
                    });
                    dry_run(s, fx);
                }
                Err(e) => post(
                    s,
                    "import",
                    MessageKind::Error,
                    strings::IMPORT_FAILED_TITLE,
                    &strings::import_file_error(&e),
                    None,
                ),
            }
        }
        (_, PickOutcome::Failed(error)) => post(
            s,
            "file",
            MessageKind::Error,
            "",
            &strings::file_failed(&error),
            None,
        ),
        _ => {}
    }
}

fn dry_run(s: &mut AppState, fx: &mut Fx) {
    let Some(flow) = &s.import else { return };
    if let ImportPhase::DryRun(old) = flow.phase {
        s.pending.remove(&old);
    }
    let request = ImportRequest {
        wheel_configuration_id: flow.wheel,
        document: flow.document.clone(),
        conflict: flow.policy,
        dry_run: true,
    };
    let id = send(
        s,
        fx,
        Purpose::ImportDryRun,
        Request::ImportProfiles(request),
    );
    if let Some(flow) = &mut s.import {
        flow.phase = ImportPhase::DryRun(id);
    }
}

/// Whether the previewed import may be committed: a preview exists, nothing
/// is rejected and every entry has an executable path.
pub fn can_commit(flow: &ImportFlow) -> bool {
    flow.phase == ImportPhase::Preview
        && flow.summary.as_ref().is_some_and(|s| s.rejected == 0)
        && document::needs_relink(&flow.document).is_empty()
}

fn import_commit(s: &mut AppState, fx: &mut Fx) {
    let Some(flow) = &s.import else { return };
    if !can_commit(flow) || !s.connection.is_connected() {
        return;
    }
    let request = ImportRequest {
        wheel_configuration_id: flow.wheel,
        document: flow.document.clone(),
        conflict: flow.policy,
        dry_run: false,
    };
    let id = send(
        s,
        fx,
        Purpose::ImportCommit,
        Request::ImportProfiles(request),
    );
    if let Some(flow) = &mut s.import {
        flow.phase = ImportPhase::Committing(id);
    }
}

fn import_committed(s: &mut AppState, r: Result<Response, ClientError>, fx: &mut Fx) {
    let Some(flow) = &mut s.import else { return };
    match r {
        Ok(Response::ImportProfiles(summary)) if summary.committed => {
            let text = strings::import_done(summary.added, summary.replaced, summary.skipped);
            s.import = None;
            post(
                s,
                "import",
                MessageKind::Success,
                strings::IMPORT_DONE_TITLE,
                &text,
                None,
            );
            load_profiles(s, fx);
        }
        Ok(Response::ImportProfiles(summary)) => {
            flow.summary = Some(summary);
            flow.phase = ImportPhase::Preview;
            flow.error = Some(strings::IMPORT_NOT_COMMITTED.to_owned());
        }
        Err(e) if !is_transport(&e) => {
            flow.phase = ImportPhase::Preview;
            flow.error = Some(strings::client_error(&e).to_owned());
        }
        _ => {}
    }
}

fn export_profiles(s: &mut AppState, include_paths: bool, fx: &mut Fx) {
    s.preferences.export_include_paths = include_paths;
    persist(fx);
    if s.export_busy || !s.connection.is_connected() {
        return;
    }
    let Some(wheel) = s.workspace.wheel else {
        return;
    };
    s.export_busy = true;
    send(
        s,
        fx,
        Purpose::Export { include_paths },
        Request::Profiles { wheel },
    );
}

fn file_saved(s: &mut AppState, token: u64, outcome: Result<String, String>) {
    let Some((expected, kind)) = s.saving_file else {
        return;
    };
    if expected != token {
        return;
    }
    s.saving_file = None;
    if outcome.as_ref().is_err_and(String::is_empty) {
        return; // the save dialog was cancelled
    }
    let (key, text, kind_ok) = match (&outcome, kind) {
        (Ok(path), SaveKind::ExportProfiles { count }) => (
            "export",
            strings::exported(count, path),
            MessageKind::Success,
        ),
        (Ok(path), SaveKind::SupportBundle { events }) => (
            "bundle",
            strings::bundle_saved(events, path),
            MessageKind::Success,
        ),
        (Err(e), SaveKind::ExportProfiles { .. }) => {
            ("export", strings::file_failed(e), MessageKind::Error)
        }
        (Err(e), SaveKind::SupportBundle { .. }) => {
            ("bundle", strings::file_failed(e), MessageKind::Error)
        }
    };
    post(s, key, kind_ok, "", &text, None);
}

// ============================================================================
// Diagnostics
// ============================================================================

fn fetch_diagnostics(s: &mut AppState, fx: &mut Fx) {
    if !s.connection.is_connected() || s.page != Page::Diagnostics || !s.window.visible {
        return;
    }
    if s.diagnostics.snapshot_in_flight.is_none() {
        let id = send(s, fx, Purpose::Diagnostics, Request::Diagnostics);
        s.diagnostics.snapshot_in_flight = Some(id);
    }
    if s.diagnostics.events_in_flight.is_none() {
        let min_severity = match s.diagnostics.filter {
            SeverityFilter::All => None,
            SeverityFilter::WarningsAndErrors => Some(Severity::Warning),
            SeverityFilter::ErrorsOnly => Some(Severity::Error),
        };
        let id = send(
            s,
            fx,
            Purpose::DiagnosticEvents,
            Request::DiagnosticEvents(DiagnosticPageRequest {
                offset: 0,
                count: VISIBLE_EVENTS,
                min_severity,
            }),
        );
        s.diagnostics.events_in_flight = Some(id);
    }
}

// ============================================================================
// Input monitor
// ============================================================================

fn apply_snapshot(s: &mut AppState, snapshot: InputSnapshot) {
    s.input.last_sequence = snapshot.sequence;
    input::observe(&mut s.input.observations, &snapshot.axes);
    s.input.button_count = input::button_count(s.input.button_count, &snapshot.pressed_buttons);
    s.input.snapshot = Some(snapshot);
}

fn monitor_wanted(s: &AppState) -> bool {
    s.connection.is_connected()
        && s.page == Page::InputTest
        && s.window.visible
        && s.input.start_allowed
        && s.overview.as_ref().is_some_and(|o| o.device_ready)
        && s.selected_wheel().is_some_and(|w| w.is_ready)
}

fn reconcile_input(s: &mut AppState, fx: &mut Fx) {
    let wanted = monitor_wanted(s);
    match s.input.monitor.clone() {
        MonitorPhase::Stopped if wanted => {
            s.input.observations.clear();
            s.input.snapshot = None;
            s.input.last_sequence = 0;
            s.input.button_count = 0;
            let id = send(s, fx, Purpose::StartMonitor, Request::StartInputMonitor);
            s.input.monitor = MonitorPhase::Starting(id);
        }
        MonitorPhase::Starting(id) if !wanted => {
            s.pending.remove(&id);
            stop_monitor(s, fx);
        }
        MonitorPhase::Running if !wanted => stop_monitor(s, fx),
        _ => {}
    }
    let poll = s.input.monitor == MonitorPhase::Running;
    if poll != s.input.poll_timer_on {
        s.input.poll_timer_on = poll;
        if poll {
            start_timer(fx, TimerId::InputPoll);
        } else {
            fx.push(Effect::StopTimer(TimerId::InputPoll));
        }
    }
}

fn stop_monitor(s: &mut AppState, fx: &mut Fx) {
    if let Some(id) = s.input.poll_in_flight.take() {
        s.pending.remove(&id);
    }
    s.input.monitor = if s.connection.is_connected() {
        let id = send(s, fx, Purpose::StopMonitor, Request::StopInputMonitor);
        MonitorPhase::Stopping(id)
    } else {
        MonitorPhase::Stopped
    };
}

// ============================================================================
// Force test and Emergency Stop
// ============================================================================

fn force_request(target: ForceTarget, direction: ForceTestDirection) -> SafetyRequest {
    SafetyRequest::ForceTest(ForceTestRequest {
        wheel_configuration_id: target.wheel,
        direction,
        model: target.model,
        vendor_id: target.vendor_id,
        product_id: target.product_id,
        revision: target.revision,
    })
}

/// Whether a held test may continue in the current state.
fn force_allowed(s: &AppState, hold: &Hold) -> bool {
    s.force_block().is_none()
        && s.page == Page::InputTest
        && s.window.visible
        && s.window.active
        && s.selected_wheel().map(ForceTarget::of) == Some(hold.target)
}

fn force_press(s: &mut AppState, direction: HoldDirection, fx: &mut Fx) {
    if let Some(h) = s.force.held {
        if h.direction == direction {
            return;
        }
        // Direction change: stop first, then start the new direction. The
        // release epoch is not bumped here: that would also release the
        // button that was just pressed.
        force_stop_inner(s, None, false, fx);
    }
    let target = s.selected_wheel().map(ForceTarget::of);
    let allowed = s.force_block().is_none()
        && s.page == Page::InputTest
        && s.window.visible
        && s.window.active;
    let Some(target) = target.filter(|_| allowed) else {
        // Not allowed: bounce the button back to released.
        s.force.release_epoch = s.force.release_epoch.wrapping_add(1);
        return;
    };
    s.force.generation += 1;
    s.force.last_error = None;
    s.force.held = Some(Hold {
        direction,
        target,
        last_sent: 0,
        last_acked: None,
    });
    let generation = s.force.generation;
    send_safety(
        s,
        fx,
        Purpose::ForceTest {
            generation,
            index: 0,
        },
        force_request(target, direction.wire()),
    );
    start_timer(fx, TimerId::ForceRenew);
}

fn force_renew(s: &mut AppState, fx: &mut Fx) {
    let Some(hold) = s.force.held else {
        fx.push(Effect::StopTimer(TimerId::ForceRenew));
        return;
    };
    let acked = hold.last_acked.map_or(0, |a| a + 1);
    if hold.last_sent + 1 - acked >= MAX_UNACKED_RENEWALS {
        force_stop(s, Some(strings::FORCE_STOPPED_NO_ANSWER.to_owned()), fx);
        return;
    }
    let index = hold.last_sent + 1;
    if let Some(h) = &mut s.force.held {
        h.last_sent = index;
    }
    let generation = s.force.generation;
    send_safety(
        s,
        fx,
        Purpose::ForceTest { generation, index },
        force_request(hold.target, hold.direction.wire()),
    );
}

fn force_result(
    s: &mut AppState,
    generation: u64,
    index: u32,
    r: Result<Response, ClientError>,
    fx: &mut Fx,
) {
    let Some(hold) = s.force.held else {
        return;
    };
    if generation != s.force.generation {
        // A result from an older hold arriving while a new one is held: the
        // UI can no longer vouch for the order of events, so stop.
        if r.is_ok() {
            force_stop(s, Some(strings::FORCE_STOPPED_LATE.to_owned()), fx);
        }
        return;
    }
    match r {
        Ok(_) if index < hold.last_sent => {
            // A newer renewal was already sent before this one was answered:
            // the round trip exceeded the renew interval.
            force_stop(s, Some(strings::FORCE_STOPPED_LATE.to_owned()), fx);
        }
        Ok(_) => {
            if let Some(h) = &mut s.force.held {
                h.last_acked = Some(index);
            }
        }
        Err(e) => {
            // No automatic retry: the user must press again.
            force_stop(s, Some(strings::client_error(&e).to_owned()), fx);
        }
    }
}

/// Stops a held test: sends `stop`, stops renewing and forces the buttons
/// back to released. Does nothing when no test is held.
fn force_stop(s: &mut AppState, error: Option<String>, fx: &mut Fx) {
    force_stop_inner(s, error, true, fx);
}

fn force_stop_inner(s: &mut AppState, error: Option<String>, release: bool, fx: &mut Fx) {
    let Some(hold) = s.force.held.take() else {
        return;
    };
    fx.push(Effect::StopTimer(TimerId::ForceRenew));
    if release {
        s.force.release_epoch = s.force.release_epoch.wrapping_add(1);
    }
    s.force.last_error = error;
    send_safety(
        s,
        fx,
        Purpose::ForceStop,
        force_request(hold.target, ForceTestDirection::Stop),
    );
}

fn emergency_stop(s: &mut AppState, fx: &mut Fx) {
    force_stop(s, None, fx);
    // Always sent, even when the connection looks down: it is harmless.
    send_safety(s, fx, Purpose::EmergencyStop, SafetyRequest::EmergencyStop);
}

// ============================================================================
// Reconcile
// ============================================================================

/// Re-derives running activities from the state after every event.
pub fn reconcile(s: &mut AppState, fx: &mut Fx) {
    if let Some(hold) = s.force.held
        && !force_allowed(s, &hold)
    {
        force_stop(s, None, fx);
    }
    reconcile_input(s, fx);
}
