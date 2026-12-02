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

mod completions;
mod diagnostics;
mod effects;
mod events;
mod files;
mod force;
mod helpers;
mod lifecycle;
mod monitor;
mod overview;
mod profiles;
mod reconcile;
mod setup;

pub use effects::*;
pub use events::*;
pub use files::can_commit;
pub use helpers::{
    FieldTarget, can_save_profile, field_target, post, profile_issues, tuning_issue,
    wheel_default_issue,
};
pub use reconcile::reconcile;
pub use setup::action_allowed;

use completions::*;
use diagnostics::*;
use files::*;
use force::*;
use helpers::*;
use lifecycle::*;
use monitor::*;
use overview::*;
use profiles::*;
use setup::*;

type Fx = Vec<Effect>;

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
