// SPDX-License-Identifier: GPL-3.0-or-later

//! Reducer tests: one per rule of the state model, run through the
//! deterministic harness (requests answered at once by the in-memory broker,
//! manual clock). Force-test rules are in `force_test.rs`, end-to-end flows
//! in `scenarios.rs`.

use crate::common::*;
use logicontrol_client::ClientError;
use logicontrol_common::DeviceId;
use logicontrol_protocol::ipc::{ErrorKind, ResultCode};
use logicontrol_ui::fake::{Call, FakeBroker, demo};
use logicontrol_ui::harness::Harness;
use logicontrol_ui::prefs::{StopBrokerOnExit, ThemeMode};
use logicontrol_ui::present::present;
use logicontrol_ui::reduce::{
    Effect, HostEvent, PickKind, PickOutcome, Request, TimerId, UiEvent, reduce,
};
use logicontrol_ui::scenario::Scenario;
use logicontrol_ui::state::*;
use logicontrol_ui::strings;
use logicontrol_ui::ui::{BrokerStatus, ContentState};

fn broker_error(kind: ErrorKind, field: Option<&str>) -> ClientError {
    ClientError::Broker {
        code: ResultCode::InvalidArgument,
        kind,
        field: field.map(str::to_owned),
        message: "detail".into(),
    }
}

fn has_message(h: &Harness, key: &str) -> bool {
    h.state.messages.iter().any(|m| m.key == key)
}

// ============================================================================
// 1. Refresh
// ============================================================================

#[test]
fn refresh_tick_sends_one_overview_and_is_single_flight() {
    let mut h = demo_harness();
    h.hold_requests = true;
    let fx = h.advance(1000);
    assert_eq!(count_overview(&fx), 1);
    let fx = h.advance(3000);
    assert_eq!(count_overview(&fx), 0, "no overlapping refresh");
    assert_eq!(h.held().len(), 1);
    h.hold_requests = false;
    h.release_held();
    assert!(h.state.refresh_in_flight.is_none());
    assert_eq!(count_overview(&h.advance(1000)), 1);
}

#[test]
fn unchanged_overview_costs_nothing() {
    let mut h = demo_harness();
    let revision = h.state.overview.as_ref().unwrap().revision;
    let before = h.state.overview.clone();
    let fx = h.advance(1000);
    assert_eq!(
        requests(&fx),
        vec![Request::Overview {
            if_changed_since: Some(revision)
        }]
    );
    assert_eq!(h.state.overview, before, "not modified: nothing changes");
}

#[test]
fn polling_pauses_while_hidden_and_resumes_immediately() {
    let mut h = demo_harness();
    let fx = h.send(UiEvent::WindowVisibilityChanged(false));
    assert!(has_timer_stop(&fx, TimerId::Refresh));
    let calls = h.fake().count(Call::Overview);
    h.advance(5000);
    assert_eq!(
        h.fake().count(Call::Overview),
        calls,
        "no polling while hidden"
    );
    let fx = h.send(UiEvent::WindowVisibilityChanged(true));
    assert!(has_timer_start(&fx, TimerId::Refresh));
    assert_eq!(count_overview(&fx), 1, "immediate refresh when shown");
}

#[test]
fn unknown_completion_is_dropped() {
    let mut h = demo_harness();
    let before = h.state.clone();
    let fx = reduce(
        &mut h.state,
        UiEvent::Completed {
            id: 999_999,
            result: Err(ClientError::Timeout),
        },
    );
    assert!(fx.is_empty());
    assert_eq!(h.state, before);
}

#[test]
fn stale_profile_set_for_a_previous_wheel_is_dropped() {
    let mut h = demo_harness();
    h.hold_requests = true;
    go(&mut h, Page::Wheel);
    h.send(UiEvent::EditWheel(G27.to_string()));
    assert_eq!(h.held().len(), 2, "two loads queued");
    h.hold_requests = false;
    h.release_held();
    assert_eq!(h.state.workspace.wheel, Some(G27));
    assert_eq!(h.state.profile_set().unwrap().wheel_configuration_id, G27);
    assert_eq!(h.state.wheel_editor.wheel, Some(G27));
}

#[test]
fn broker_not_running_at_start_is_the_stopped_state() {
    let fake = FakeBroker::demo();
    fake.set_running(false);
    let h = harness_with(fake);
    assert_eq!(h.state.connection, Connection::Stopped);
    let view = present(&h.state);
    assert_eq!(view.app.broker_status, BrokerStatus::Stopped);
    assert_eq!(view.wheel.content_state, ContentState::BrokerStopped);
    assert!(
        h.state.messages.is_empty(),
        "never connected: no 'lost' message"
    );
}

#[test]
fn connection_loss_is_reported_once() {
    let mut h = demo_harness();
    h.fake().set_running(false);
    h.advance(1000);
    assert_eq!(
        h.state.connection,
        Connection::Lost(ClientError::NotRunning)
    );
    assert_eq!(
        present(&h.state).app.broker_status,
        BrokerStatus::ConnectionLost
    );
    assert!(has_message(&h, "connection"));
    h.send(UiEvent::DismissMessage("connection".into()));
    h.advance(5000);
    assert!(
        !has_message(&h, "connection"),
        "not reported again per tick"
    );
}

#[test]
fn timeouts_are_reported_once() {
    let mut h = demo_harness();
    h.fake().fail_next(Call::Overview, ClientError::Timeout, 10);
    h.advance(1000);
    assert_eq!(h.state.connection, Connection::Lost(ClientError::Timeout));
    h.send(UiEvent::DismissMessage("connection".into()));
    h.advance(4000);
    assert!(!has_message(&h, "connection"));
    assert!(matches!(h.state.connection, Connection::Lost(_)));
}

#[test]
fn broker_reappearing_is_reattached_automatically() {
    let mut h = demo_harness();
    go(&mut h, Page::Wheel);
    h.fake().set_running(false);
    h.advance(1000);
    assert!(matches!(h.state.connection, Connection::Lost(_)));
    h.fake().set_running(true);
    let fx = h.advance(1000);
    assert_eq!(h.state.connection, Connection::Connected);
    assert!(
        requests(&fx)
            .iter()
            .any(|r| matches!(r, Request::Profiles { .. }))
    );
    assert!(
        h.state
            .messages
            .iter()
            .any(|m| m.text == strings::MSG_RECONNECTED)
    );
}

#[test]
fn launch_failure_is_its_own_state_with_retry() {
    let fake = FakeBroker::demo();
    fake.set_running(false);
    let mut h = harness_with(fake);
    h.send(UiEvent::Host(HostEvent::BrokerLaunchFailed(
        LaunchFailure {
            executable_path: r"C:\x\logicontrol-broker.exe".into(),
            exit_code: Some(0xC000_0135),
            error: "dll missing".into(),
        },
    )));
    assert!(matches!(h.state.connection, Connection::LaunchFailed(_)));
    h.advance(3000);
    assert!(
        matches!(h.state.connection, Connection::LaunchFailed(_)),
        "a not-running broker keeps the failure visible"
    );
    let view = present(&h.state);
    assert_eq!(view.app.broker_status, BrokerStatus::LaunchFailed);
    assert_eq!(
        view.overview.launch_failure.exit_code.as_str(),
        "0xC0000135"
    );
    h.send(UiEvent::RetryLaunch);
    assert!(h.host.contains(&Effect::LaunchBroker { soft_stop: false }));
    assert_eq!(h.state.connection, Connection::Connecting);
    h.fake().set_running(true);
    h.send(UiEvent::Host(HostEvent::BrokerStarted {
        started_by_us: true,
    }));
    assert_eq!(h.state.connection, Connection::Connected);
    assert!(h.state.host.started_by_us);
}

#[test]
fn version_mismatch_and_foreign_pipe_are_distinct_states() {
    let mut h = demo_harness();
    h.fake().fail_next(
        Call::Overview,
        ClientError::VersionMismatch {
            broker_major: 3,
            broker_minor: 1,
        },
        1,
    );
    h.advance(1000);
    assert_eq!(
        h.state.connection,
        Connection::VersionMismatch { major: 3, minor: 1 }
    );
    assert_eq!(
        present(&h.state).app.broker_status,
        BrokerStatus::Incompatible
    );
    h.fake()
        .fail_next(Call::Overview, ClientError::ServerNotOwnedByUser, 1);
    h.advance(1000);
    assert_eq!(h.state.connection, Connection::NotOwnedByUser);
    assert_eq!(
        present(&h.state).overview.status_title.as_str(),
        strings::STATUS_NOT_OWNED
    );
    h.advance(1000);
    assert_eq!(h.state.connection, Connection::Connected);
}

// ============================================================================
// 2. Errors
// ============================================================================

#[test]
fn broker_error_with_an_editor_field_is_shown_inline() {
    let mut h = demo_harness();
    go(&mut h, Page::Profiles);
    h.send(UiEvent::NameEdited("Renamed".into()));
    h.fake().fail_next(
        Call::UpsertProfile,
        broker_error(ErrorKind::TextTooLong, Some("name")),
        1,
    );
    h.send(UiEvent::Save(TuningTarget::Profile));
    let view = present(&h.state);
    assert_eq!(
        view.profiles.editor.name_error.as_str(),
        strings::NAME_TOO_LONG
    );
    assert_eq!(view.profiles.editor_status.error_text.as_str(), "");
    assert!(!has_message(&h, "error"));
}

#[test]
fn broker_error_without_a_field_is_a_specific_sentence() {
    let mut h = demo_harness();
    go(&mut h, Page::Profiles);
    h.send(UiEvent::NameEdited("Renamed".into()));
    h.fake().fail_next(
        Call::UpsertProfile,
        ClientError::Broker {
            code: ResultCode::StorageError,
            kind: ErrorKind::StoreWriteFailed,
            field: None,
            message: String::new(),
        },
        1,
    );
    h.send(UiEvent::Save(TuningTarget::Profile));
    let text = present(&h.state).profiles.editor_status.error_text;
    assert_eq!(
        text.as_str(),
        strings::error_kind_text(ErrorKind::StoreWriteFailed)
    );
    assert!(!text.contains("StorageError"), "no raw result code");
}

#[test]
fn every_error_kind_has_its_own_sentence() {
    let mut kinds = Vec::new();
    for value in 0..=1000u16 {
        let kind = ErrorKind::from(value);
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    let mut texts: Vec<&str> = kinds.iter().map(|k| strings::error_kind_text(*k)).collect();
    assert!(
        texts
            .iter()
            .all(|t| t.ends_with('.') && !t.contains("Error"))
    );
    texts.sort_unstable();
    texts.dedup();
    assert_eq!(texts.len(), kinds.len(), "sentences are specific");
    let generic = strings::client_error(&broker_error(ErrorKind::Unspecified, None));
    assert!(!generic.contains("InvalidArgument"));
}

// ============================================================================
// 3. Wheel page
// ============================================================================

#[test]
fn editing_a_wheel_never_changes_the_active_wheel() {
    let mut h = demo_harness();
    go(&mut h, Page::Wheel);
    let fx = h.send(UiEvent::EditWheel(G27.to_string()));
    assert!(
        !requests(&fx)
            .iter()
            .any(|r| matches!(r, Request::SelectWheel { .. }))
    );
    assert_eq!(h.state.selected_wheel().unwrap().configuration_id, DFGT);
    let view = present(&h.state);
    assert_eq!(view.wheel.edited_index, 1);
    assert!(!view.wheel.edited_is_active);
}

#[test]
fn use_this_wheel_and_automatic_selection_send_select_wheel() {
    let mut h = demo_harness();
    go(&mut h, Page::Wheel);
    let fx = h.send(UiEvent::UseThisWheel(DFGT.to_string()));
    assert_eq!(
        requests(&fx)[0],
        Request::SelectWheel {
            device: DeviceId::new(3)
        }
    );
    assert!(
        h.state
            .overview
            .as_ref()
            .unwrap()
            .pinned_device_id
            .is_some()
    );
    assert!(!present(&h.state).overview.selection_automatic);
    let fx = h.send(UiEvent::UseThisWheel(G27.to_string()));
    assert!(
        requests(&fx).is_empty(),
        "a disconnected wheel cannot be used"
    );
    let fx = h.send(UiEvent::UseAutomaticSelection);
    assert_eq!(requests(&fx)[0], Request::SelectWheel { device: None });
    assert!(present(&h.state).overview.selection_automatic);
}

#[test]
fn wheel_page_empty_states() {
    let mut loading = Harness::new(FakeBroker::demo());
    loading.hold_requests = true;
    loading.start();
    assert_eq!(
        present(&loading.state).wheel.content_state,
        ContentState::Loading
    );
    let none = harness_with(FakeBroker::new());
    assert_eq!(
        present(&none.state).wheel.content_state,
        ContentState::NoWheel
    );
    let fake = FakeBroker::demo();
    fake.set_running(false);
    let stopped = harness_with(fake);
    assert_eq!(
        present(&stopped.state).wheel.content_state,
        ContentState::BrokerStopped
    );
}

#[test]
fn removing_a_saved_wheel_needs_it_disconnected_and_a_confirmation() {
    let mut h = demo_harness();
    go(&mut h, Page::Wheel);
    h.send(UiEvent::RemoveSavedWheel(DFGT.to_string()));
    assert!(
        h.state.confirm.is_none(),
        "connected wheels cannot be removed"
    );
    assert!(!present(&h.state).wheel.can_remove);
    h.send(UiEvent::EditWheel(G27.to_string()));
    assert!(present(&h.state).wheel.can_remove);
    h.send(UiEvent::RemoveSavedWheel(G27.to_string()));
    let token = h.confirm_token().expect("confirmation");
    assert_eq!(h.fake().count(Call::RemoveWheelConfiguration), 0);
    h.send(UiEvent::ConfirmAccepted(token));
    assert_eq!(h.fake().count(Call::RemoveWheelConfiguration), 1);
    assert!(h.state.wheel(G27).is_none());
    assert_ne!(h.state.workspace.wheel, Some(G27));
    assert!(has_message(&h, "wheel"));
}

#[test]
fn save_and_apply_only_for_the_active_ready_wheel_without_a_game() {
    let mut h = demo_harness();
    go(&mut h, Page::Wheel);
    assert!(present(&h.state).wheel.editor.apply_on_save);
    h.fake().add_provider_session("Game", r"C:\g.exe");
    h.advance(1000);
    assert!(
        !present(&h.state).wheel.editor.apply_on_save,
        "a game owns the wheel"
    );
    h.fake().clear_provider_sessions();
    h.advance(1000);
    h.send(UiEvent::EditWheel(G27.to_string()));
    assert!(
        !present(&h.state).wheel.editor.apply_on_save,
        "not the active wheel"
    );
}

#[test]
fn wheel_default_dirty_save_revert_and_saved_status() {
    let mut h = demo_harness();
    go(&mut h, Page::Wheel);
    h.send(UiEvent::TuningValueChanged(
        TuningTarget::WheelDefault,
        TuningField::MasterPercent,
        50,
    ));
    let view = present(&h.state);
    assert!(view.wheel.editor.dirty && view.wheel.editor.can_save);
    h.send(UiEvent::Save(TuningTarget::WheelDefault));
    assert_eq!(h.fake().wheel_default(DFGT).unwrap().master_percent, 50);
    let view = present(&h.state);
    assert!(!view.wheel.editor.dirty);
    assert_eq!(view.wheel.editor.saved_text.as_str(), strings::SAVED);
    h.send(UiEvent::TuningValueChanged(
        TuningTarget::WheelDefault,
        TuningField::MasterPercent,
        60,
    ));
    assert_eq!(
        present(&h.state).wheel.editor.saved_text.as_str(),
        "",
        "cleared on edit"
    );
    h.send(UiEvent::Revert(TuningTarget::WheelDefault));
    assert_eq!(h.state.wheel_editor.draft.master_percent, 50);
    assert!(!h.state.wheel_editor.is_dirty());
}

#[test]
fn discrete_range_wheels_use_the_segmented_values() {
    let mut h = harness_with(Scenario::DrivingForcePro.broker());
    go(&mut h, Page::Wheel);
    assert_eq!(h.state.workspace.wheel, Some(DFP));
    let view = present(&h.state);
    assert_eq!(view.wheel.limits.discrete, vec![200, 900]);
    h.send(UiEvent::TuningValueChanged(
        TuningTarget::WheelDefault,
        TuningField::RangeDegrees,
        540,
    ));
    let view = present(&h.state);
    assert!(
        !view.wheel.editor.can_save,
        "540 is not a Driving Force Pro range"
    );
    assert_eq!(
        view.wheel.editor.error_text.as_str(),
        strings::error_kind_text(ErrorKind::RangeUnsupported)
    );
    h.send(UiEvent::TuningValueChanged(
        TuningTarget::WheelDefault,
        TuningField::RangeDegrees,
        900,
    ));
    assert!(present(&h.state).wheel.editor.can_save);
}

// ============================================================================
// 4. Profiles
// ============================================================================

fn profiles_page() -> Harness {
    let mut h = demo_harness();
    go(&mut h, Page::Profiles);
    assert!(h.state.profile_editor.is_some(), "first profile opened");
    h
}

#[test]
fn new_profile_starts_from_the_wheel_default_and_is_unsaved() {
    let mut h = profiles_page();
    let fx = h.send(UiEvent::NewProfile);
    let editor = h.state.profile_editor.as_ref().unwrap();
    assert!(editor.is_new() && editor.is_dirty());
    assert_eq!(
        editor.draft.settings,
        demo::default_tuning(logicontrol_protocol::model::WheelModel::DrivingForceGT)
    );
    assert_eq!(editor.draft.name, strings::NEW_PROFILE_NAME);
    assert!(has_timer_start(&fx, TimerId::Validate));
    let view = present(&h.state);
    assert!(view.profiles.editor.is_new);
    assert!(view.profiles.editor_status.dirty);
    assert_eq!(
        view.profiles.profiles.last().unwrap().key.as_str(),
        "",
        "listed as new"
    );
}

#[test]
fn adding_a_recent_game_that_has_a_profile_selects_that_profile() {
    let mut h = profiles_page();
    h.send(UiEvent::SelectProfile(
        h.fake().stored_profiles(DFGT)[1].id.to_string(),
    ));
    h.send(UiEvent::AddRecentApp(demo::AC_EXE.into()));
    let editor = h.state.profile_editor.as_ref().unwrap();
    assert_eq!(editor.draft.executable_path, demo::AC_EXE);
    assert!(!editor.is_new(), "the existing profile, not a new one");
    assert!(has_message(&h, "profiles"));
    let row = present(&h.state)
        .profiles
        .recent_apps
        .into_iter()
        .find(|r| r.key.as_str() == demo::AC_EXE)
        .unwrap();
    assert!(row.has_profile);
}

#[test]
fn adding_a_new_recent_game_creates_a_draft() {
    let mut h = profiles_page();
    let path = r"C:\Program Files (x86)\Steam\steamapps\common\Automobilista 2\AMS2AVX.exe";
    h.send(UiEvent::AddRecentApp(path.into()));
    let editor = h.state.profile_editor.as_ref().unwrap();
    assert!(editor.is_new());
    assert_eq!(editor.draft.name, "Automobilista 2");
    assert_eq!(editor.draft.executable_path, path);
    h.send(UiEvent::AddRecentApp(r"D:\Tools\wheeltest\game.exe".into()));
    let token = h.confirm_token().expect("unsaved new draft is guarded");
    h.send(UiEvent::ConfirmAlternate(token));
    assert_eq!(h.state.profile_editor.as_ref().unwrap().draft.name, "game");
}

#[test]
fn validation_is_debounced() {
    let mut h = profiles_page();
    h.send(UiEvent::NameEdited("a".into()));
    h.advance(200);
    h.send(UiEvent::NameEdited("ab".into()));
    let fx = h.advance(299);
    assert!(
        !requests(&fx)
            .iter()
            .any(|r| matches!(r, Request::ValidateProfile(_)))
    );
    let fx = h.advance(1);
    let validations: Vec<_> = requests(&fx)
        .into_iter()
        .filter_map(|r| match r {
            Request::ValidateProfile(p) => Some(p),
            _ => None,
        })
        .collect();
    assert_eq!(validations.len(), 1);
    assert_eq!(validations[0].name, "ab");
}

#[test]
fn all_validation_issues_are_shown_inline() {
    let mut h = profiles_page();
    h.send(UiEvent::NewProfile);
    h.send(UiEvent::NameEdited(" ".into()));
    h.send(UiEvent::TuningValueChanged(
        TuningTarget::Profile,
        TuningField::MasterPercent,
        150,
    ));
    h.advance(300);
    let view = present(&h.state);
    assert_eq!(
        view.profiles.editor.name_error.as_str(),
        strings::error_kind_text(ErrorKind::NameRequired)
    );
    assert_eq!(
        view.profiles.editor.executable_error.as_str(),
        strings::error_kind_text(ErrorKind::PathRequired)
    );
    assert_eq!(
        view.profiles.editor_status.error_text.as_str(),
        strings::error_kind_text(ErrorKind::PercentOutOfRange)
    );
    assert!(!view.profiles.editor_status.can_save);
}

#[test]
fn duplicate_executable_is_refused_before_saving() {
    let mut h = profiles_page();
    h.send(UiEvent::SelectProfile(
        h.fake().stored_profiles(DFGT)[1].id.to_string(),
    ));
    h.send(UiEvent::BrowseExecutable);
    let token = h.last_pick(PickKind::Executable).unwrap();
    h.send(UiEvent::FilePicked {
        token,
        outcome: PickOutcome::Executable {
            path: demo::AC_EXE.to_uppercase(),
            product_name: None,
            publisher: None,
        },
    });
    let view = present(&h.state);
    assert_eq!(
        view.profiles.editor.executable_error.as_str(),
        strings::error_kind_text(ErrorKind::DuplicateExecutable)
    );
    assert!(!view.profiles.editor_status.can_save);
    assert_eq!(
        h.state.profile_editor.as_ref().unwrap().draft.name,
        "rFactor 2",
        "an existing profile keeps its name"
    );
}

/// Picks `path` as the open profile's executable.
fn pick_executable(h: &mut Harness, path: &str) {
    h.send(UiEvent::BrowseExecutable);
    let token = h.last_pick(PickKind::Executable).unwrap();
    h.send(UiEvent::FilePicked {
        token,
        outcome: PickOutcome::Executable {
            path: path.to_owned(),
            product_name: None,
            publisher: None,
        },
    });
}

#[test]
fn the_editor_applies_the_brokers_path_rules() {
    let mut h = profiles_page();
    h.send(UiEvent::NewProfile);

    // A path that is not fully qualified is refused, as the broker would.
    pick_executable(&mut h, "game.exe");
    assert_eq!(
        present(&h.state).profiles.editor.executable_error.as_str(),
        strings::error_kind_text(ErrorKind::PathNotExecutable)
    );

    // The same executable written differently is still a duplicate: the path
    // is normalised and compared without regard to case.
    let respelled = demo::AC_EXE
        .replace("assettocorsa", r"AssettoCorsa\.")
        .replace('\\', "/");
    pick_executable(&mut h, &respelled);
    assert_eq!(
        present(&h.state).profiles.editor.executable_error.as_str(),
        strings::error_kind_text(ErrorKind::DuplicateExecutable)
    );
}

#[test]
fn saving_a_profile_shows_a_visible_confirmation() {
    let mut h = profiles_page();
    h.send(UiEvent::NameEdited("Assetto Corsa (wet)".into()));
    h.send(UiEvent::Save(TuningTarget::Profile));
    assert_eq!(
        h.fake().stored_profiles(DFGT)[0].name,
        "Assetto Corsa (wet)"
    );
    let view = present(&h.state);
    assert_eq!(
        view.profiles.editor_status.saved_text.as_str(),
        strings::SAVED
    );
    assert!(!view.profiles.editor_status.dirty);
    assert_eq!(
        view.profiles.profiles[0].name.as_str(),
        "Assetto Corsa (wet)"
    );
    assert!(has_message(&h, "profiles"));
}

#[test]
fn revert_restores_the_saved_profile_or_drops_a_new_one() {
    let mut h = profiles_page();
    let first = h.state.profile_editor.as_ref().unwrap().id;
    h.send(UiEvent::NameEdited("Changed".into()));
    h.send(UiEvent::Revert(TuningTarget::Profile));
    assert!(!h.state.profile_editor.as_ref().unwrap().is_dirty());
    h.send(UiEvent::NewProfile);
    h.send(UiEvent::Revert(TuningTarget::Profile));
    assert_eq!(h.state.profile_editor.as_ref().unwrap().id, first);
}

#[test]
fn duplicate_makes_an_unsaved_copy_and_asks_for_an_executable() {
    let mut h = profiles_page();
    let fx = h.send(UiEvent::DuplicateProfile);
    let editor = h.state.profile_editor.as_ref().unwrap();
    assert!(editor.is_new() && editor.is_dirty());
    assert_eq!(editor.draft.executable_path, "");
    assert_eq!(editor.draft.name, "Assetto Corsa copy");
    assert!(fx.iter().any(|e| matches!(
        e,
        Effect::PickFile {
            kind: PickKind::Executable,
            ..
        }
    )));
    assert!(matches!(h.state.pick, Some((_, PickPurpose::Executable))));
}

#[test]
fn deleting_a_profile_needs_a_confirmation() {
    let mut h = profiles_page();
    h.send(UiEvent::DeleteProfile);
    let token = h.confirm_token().unwrap();
    h.send(UiEvent::ConfirmCancelled(token));
    assert_eq!(h.fake().stored_profiles(DFGT).len(), 6);
    h.send(UiEvent::DeleteProfile);
    let token = h.confirm_token().unwrap();
    h.send(UiEvent::ConfirmAccepted(token));
    assert_eq!(h.fake().stored_profiles(DFGT).len(), 5);
    assert_eq!(
        h.state.profile_editor.as_ref().unwrap().draft.name,
        "rFactor 2",
        "the next profile opens"
    );
}

#[test]
fn name_limit_is_128_characters() {
    let mut h = profiles_page();
    let name_issue = |h: &Harness| present(&h.state).profiles.editor.name_error.to_string();
    h.send(UiEvent::NameEdited("x".repeat(128)));
    assert_eq!(name_issue(&h), "");
    h.send(UiEvent::NameEdited("x".repeat(129)));
    assert_eq!(name_issue(&h), strings::NAME_TOO_LONG);
    // The broker counts characters, not UTF-16 units: a non-BMP character
    // (two units) counts once. This was 64/65 while the editor counted units.
    h.send(UiEvent::NameEdited("😀".repeat(128)));
    assert_eq!(name_issue(&h), "");
    h.send(UiEvent::NameEdited("😀".repeat(129)));
    assert_eq!(name_issue(&h), strings::NAME_TOO_LONG);
}

// ---- Unsaved-changes guard on every exit path -----------------------------------

fn dirty_profile() -> Harness {
    let mut h = profiles_page();
    h.send(UiEvent::NameEdited("Changed".into()));
    h
}

fn assert_guarded(h: &mut Harness, event: UiEvent, editor: EditorKind) {
    let before_page = h.state.page;
    let before_editor = h.state.profile_editor.clone();
    let fx = h.send(event.clone());
    match &h.state.confirm {
        Some(Confirmation {
            subject: ConfirmSubject::UnsavedChanges { editor: e, .. },
            ..
        }) => assert_eq!(*e, editor, "{event:?}"),
        other => panic!("{event:?}: no unsaved-changes prompt: {other:?}"),
    }
    assert_eq!(h.state.page, before_page, "{event:?}");
    assert_eq!(h.state.profile_editor, before_editor, "{event:?}");
    assert!(!fx.iter().any(|e| matches!(
        e,
        Effect::HideWindow | Effect::Exit { .. } | Effect::PickFile { .. }
    )));
    let token = h.confirm_token().unwrap();
    h.send(UiEvent::ConfirmCancelled(token));
}

#[test]
fn unsaved_profile_guard_covers_every_exit_path() {
    let mut h = dirty_profile();
    let other = h.fake().stored_profiles(DFGT)[2].id.to_string();
    for event in [
        UiEvent::Navigate(Page::Overview),
        UiEvent::ProfilesWheelSelected(1),
        UiEvent::SelectProfile(other),
        UiEvent::NewProfile,
        UiEvent::AddRecentApp(demo::AC_EXE.into()),
        UiEvent::DuplicateProfile,
        UiEvent::ImportProfiles,
        UiEvent::WindowCloseRequested,
        UiEvent::ExitRequested,
    ] {
        assert_guarded(&mut h, event, EditorKind::Profile);
    }
    assert!(
        h.state.profile_editor.as_ref().unwrap().is_dirty(),
        "cancel keeps the edits"
    );
}

#[test]
fn switching_the_profiles_wheel_keeps_the_page_while_the_new_set_loads() {
    // The loading card replaced the whole page (the wheel selector included)
    // for the duration of the request, which reset the scroll position.
    let mut h = demo_harness();
    go(&mut h, Page::Profiles);
    assert_eq!(
        present(&h.state).profiles.content_state,
        ContentState::Ready
    );
    h.hold_requests = true;
    h.send(UiEvent::ProfilesWheelSelected(1));
    assert!(!h.held().is_empty(), "the new set is requested");
    let during = present(&h.state).profiles;
    assert_eq!(during.content_state, ContentState::Ready);
    assert_eq!(during.wheel_index, 1);
    h.hold_requests = false;
    h.release_held();
    assert_eq!(
        present(&h.state).profiles.content_state,
        ContentState::Ready
    );
}

#[test]
fn unsaved_wheel_default_guard_covers_navigation_wheel_change_and_close() {
    let mut h = demo_harness();
    go(&mut h, Page::Wheel);
    h.send(UiEvent::TuningValueChanged(
        TuningTarget::WheelDefault,
        TuningField::DamperPercent,
        5,
    ));
    for event in [
        UiEvent::Navigate(Page::Profiles),
        UiEvent::EditWheel(G27.to_string()),
        UiEvent::WindowCloseRequested,
        UiEvent::ExitRequested,
    ] {
        assert_guarded(&mut h, event, EditorKind::WheelDefault);
    }
}

#[test]
fn guard_save_saves_then_continues() {
    let mut h = dirty_profile();
    h.send(UiEvent::Navigate(Page::Overview));
    let token = h.confirm_token().unwrap();
    h.send(UiEvent::ConfirmAccepted(token));
    assert_eq!(h.fake().stored_profiles(DFGT)[0].name, "Changed");
    assert_eq!(h.state.page, Page::Overview);
}

#[test]
fn guard_discard_drops_the_edits_then_continues() {
    let mut h = dirty_profile();
    h.send(UiEvent::Navigate(Page::Overview));
    let token = h.confirm_token().unwrap();
    h.send(UiEvent::ConfirmAlternate(token));
    assert_eq!(h.fake().stored_profiles(DFGT)[0].name, "Assetto Corsa");
    assert_eq!(h.state.page, Page::Overview);
    assert!(!h.state.any_dirty());
}

#[test]
fn guard_save_that_fails_stays_put() {
    let mut h = dirty_profile();
    h.fake().fail_next(
        Call::UpsertProfile,
        broker_error(ErrorKind::StoreWriteFailed, None),
        1,
    );
    h.send(UiEvent::WindowCloseRequested);
    let token = h.confirm_token().unwrap();
    h.send(UiEvent::ConfirmAccepted(token));
    assert!(!h.host.contains(&Effect::HideWindow));
    assert!(h.state.after_save.is_none());
    assert!(h.state.window.visible);
}

#[test]
fn guard_close_without_changes_hides_the_window() {
    let mut h = profiles_page();
    let fx = h.send(UiEvent::WindowCloseRequested);
    assert!(fx.contains(&Effect::HideWindow));
    assert!(has_timer_stop(&fx, TimerId::Refresh));
}

// ============================================================================
// 6. Input test
// ============================================================================

#[test]
fn monitor_starts_with_the_page_and_stops_when_leaving() {
    let mut h = demo_harness();
    let fx = go(&mut h, Page::InputTest);
    assert!(requests(&fx).contains(&Request::StartInputMonitor));
    assert!(h.fake().monitor_owner().is_some());
    assert!(has_timer_start(&fx, TimerId::InputPoll));
    let fx = go(&mut h, Page::Overview);
    assert!(requests(&fx).contains(&Request::StopInputMonitor));
    assert!(has_timer_stop(&fx, TimerId::InputPoll));
    assert_eq!(h.fake().monitor_owner(), None);
}

#[test]
fn monitor_follows_window_visibility() {
    let mut h = demo_harness();
    h.send(UiEvent::WindowVisibilityChanged(false));
    let fx = go(&mut h, Page::InputTest);
    assert!(
        !requests(&fx).contains(&Request::StartInputMonitor),
        "hidden: no monitor"
    );
    let fx = h.send(UiEvent::WindowVisibilityChanged(true));
    assert!(requests(&fx).contains(&Request::StartInputMonitor));
    let fx = h.send(UiEvent::WindowVisibilityChanged(false));
    assert!(requests(&fx).contains(&Request::StopInputMonitor));
}

#[test]
fn monitor_stops_on_disconnect() {
    let mut h = input_page();
    h.fake().set_running(false);
    let fx = h.advance(1000);
    assert_eq!(h.state.input.monitor, MonitorPhase::Stopped);
    assert!(has_timer_stop(&fx, TimerId::InputPoll));
    let polls = h.fake().count(Call::InputSnapshot);
    h.advance(500);
    assert_eq!(h.fake().count(Call::InputSnapshot), polls);
}

#[test]
fn input_polling_is_single_flight_and_skips_unchanged_snapshots() {
    let mut h = input_page();
    h.hold_requests = true;
    h.advance(1000);
    let polls = h
        .held()
        .iter()
        .filter(|e| {
            matches!(
                e,
                Effect::Request {
                    request: Request::InputSnapshot { .. },
                    ..
                }
            )
        })
        .count();
    assert_eq!(polls, 1, "no overlapping polls");
    h.hold_requests = false;
    h.release_held();
    h.fake().set_synthetic_motion(false);
    let sequence = h.state.input.last_sequence;
    let before = h.state.input.snapshot.clone();
    let fx = h.advance(16);
    assert!(requests(&fx).contains(&Request::InputSnapshot {
        after_sequence: sequence
    }));
    assert_eq!(
        h.state.input.snapshot, before,
        "nothing newer: nothing changes"
    );
}

#[test]
fn steering_angle_uses_the_active_range() {
    let mut h = demo_harness();
    // rFactor 2 has a 540° profile; its session makes 540° the active range.
    h.fake()
        .add_provider_session("rFactor 2", r"D:\Games\rFactor 2\Bin64\rFactor2.exe");
    h.advance(1000);
    go(&mut h, Page::InputTest);
    h.advance(20);
    let snapshot = h.state.input.snapshot.clone().unwrap();
    let n = snapshot
        .axes
        .iter()
        .find(|a| a.usage == 0x30)
        .unwrap()
        .normalized_value;
    let view = present(&h.state);
    assert_eq!(
        view.input.steering_range_text.as_str(),
        strings::of_range(540)
    );
    assert!((f64::from(view.input.steering_degrees) - (n - 0.5) * 540.0).abs() < 1e-3);
}

#[test]
fn axes_are_named_and_the_hat_switch_is_not_a_bar() {
    let h = input_page();
    let view = present(&h.state);
    let steering = view
        .input
        .axes
        .iter()
        .find(|a| a.key.as_str() == "0001:0030")
        .unwrap();
    assert_eq!(steering.name.as_str(), "Steering");
    assert!(steering.bar);
    let hat = view
        .input
        .axes
        .iter()
        .find(|a| a.key.as_str() == "0001:0039")
        .unwrap();
    assert_eq!(hat.name.as_str(), "Hat switch");
    assert!(!hat.bar);
    assert_eq!(view.input.content_state, ContentState::Ready);
}

#[test]
fn reset_observations_clears_them() {
    let mut h = input_page();
    h.advance(100);
    assert!(!h.state.input.observations.is_empty());
    h.send(UiEvent::ResetObservations);
    assert!(h.state.input.observations.is_empty());
}

#[test]
fn a_failed_monitor_start_is_not_retried_until_the_page_is_entered_again() {
    let mut h = demo_harness();
    h.fake().fail_next(
        Call::StartInputMonitor,
        ClientError::Broker {
            code: ResultCode::Conflict,
            kind: ErrorKind::InputMonitorBusy,
            field: None,
            message: String::new(),
        },
        1,
    );
    go(&mut h, Page::InputTest);
    assert!(matches!(h.state.input.monitor, MonitorPhase::Failed(_)));
    h.advance(3000);
    assert_eq!(h.fake().count(Call::StartInputMonitor), 1);
    assert!(
        present(&h.state)
            .input
            .hint
            .contains(strings::error_kind_text(ErrorKind::InputMonitorBusy))
    );
    go(&mut h, Page::Overview);
    go(&mut h, Page::InputTest);
    assert_eq!(h.state.input.monitor, MonitorPhase::Running);
}

// ============================================================================
// 8. Diagnostics
// ============================================================================

#[test]
fn diagnostics_are_fetched_only_while_the_page_is_visible() {
    let mut h = demo_harness();
    h.advance(5000);
    assert_eq!(h.fake().count(Call::Diagnostics), 0);
    go(&mut h, Page::Diagnostics);
    assert_eq!(h.fake().count(Call::Diagnostics), 1);
    assert_eq!(h.fake().count(Call::DiagnosticEvents), 1);
    h.advance(4000);
    assert!(
        h.fake().count(Call::Diagnostics) > 1,
        "polled while visible"
    );
    go(&mut h, Page::Overview);
    let calls = h.fake().count(Call::Diagnostics);
    h.advance(5000);
    assert_eq!(h.fake().count(Call::Diagnostics), calls);
}

#[test]
fn severity_filter_is_passed_to_the_broker() {
    let mut h = demo_harness();
    go(&mut h, Page::Diagnostics);
    let fx = h.send(UiEvent::SeverityFilterChanged(SeverityFilter::ErrorsOnly));
    let page = requests(&fx)
        .into_iter()
        .find_map(|r| match r {
            Request::DiagnosticEvents(p) => Some(p),
            _ => None,
        })
        .unwrap();
    assert_eq!(page.min_severity, Some(logicontrol_common::Severity::Error));
    let view = present(&h.state);
    assert_eq!(view.diagnostics.events.len(), 1);
    assert!(
        view.diagnostics
            .events
            .iter()
            .all(|e| e.severity == logicontrol_ui::ui::MessageKind::Error)
    );
}

#[test]
fn changing_the_severity_filter_keeps_the_rows_until_the_new_page_arrives() {
    // Emptying the list while the request is in flight collapsed the page's
    // height, and the page lost its scroll position.
    let mut h = demo_harness();
    go(&mut h, Page::Diagnostics);
    let before = present(&h.state).diagnostics;
    assert!(before.events.len() > 1);
    assert!(!before.events_loading);

    h.hold_requests = true;
    h.send(UiEvent::SeverityFilterChanged(SeverityFilter::ErrorsOnly));
    let during = present(&h.state).diagnostics;
    assert_eq!(during.events, before.events, "rows kept while loading");
    assert!(during.events_loading);

    h.hold_requests = false;
    h.release_held();
    let after = present(&h.state).diagnostics;
    assert!(!after.events_loading);
    assert!(!after.events.is_empty());
    assert!(
        after
            .events
            .iter()
            .all(|e| e.severity == logicontrol_ui::ui::MessageKind::Error)
    );
}

#[test]
fn a_failed_filter_fetch_does_not_leave_rows_of_the_previous_filter() {
    let mut h = demo_harness();
    go(&mut h, Page::Diagnostics);
    assert!(!present(&h.state).diagnostics.events.is_empty());
    h.fake()
        .fail_next(Call::DiagnosticEvents, ClientError::Timeout, 1);
    h.send(UiEvent::SeverityFilterChanged(SeverityFilter::ErrorsOnly));
    let view = present(&h.state).diagnostics;
    assert!(view.events.is_empty());
    assert!(!view.events_loading);
}

// ============================================================================
// 9. Preferences
// ============================================================================

#[test]
fn preference_changes_are_persisted_after_a_debounce() {
    let mut h = demo_harness();
    h.send(UiEvent::ThemeModeChanged(ThemeMode::Dark));
    h.send(UiEvent::ExportIncludePathsChanged(true));
    assert!(
        !h.host
            .iter()
            .any(|e| matches!(e, Effect::PersistPreferences(_)))
    );
    h.advance(500);
    let saved = h
        .host
        .iter()
        .find_map(|e| match e {
            Effect::PersistPreferences(p) => Some(p.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(saved.theme_mode, ThemeMode::Dark);
    assert!(saved.export_include_paths);
    assert!(
        !saved.bundle_include_private,
        "the two private-path options are separate"
    );
}

#[test]
fn exit_stops_the_broker_only_per_policy() {
    let mut h = demo_harness();
    h.send(UiEvent::ExitRequested);
    assert!(
        h.host.contains(&Effect::Exit { stop_broker: false }),
        "not started by us"
    );
    let mut h = demo_harness();
    h.send(UiEvent::Host(HostEvent::BrokerStarted {
        started_by_us: true,
    }));
    h.send(UiEvent::ExitRequested);
    assert!(h.host.contains(&Effect::Exit { stop_broker: true }));
    let mut h = demo_harness();
    h.send(UiEvent::StopBrokerOnExitChanged(false));
    assert_eq!(
        h.state.preferences.stop_broker_on_exit,
        StopBrokerOnExit::Always
    );
    h.send(UiEvent::ExitRequested);
    assert!(h.host.contains(&Effect::Exit { stop_broker: true }));
}

// ============================================================================
// 10. Confirmations
// ============================================================================

#[test]
fn duplicate_and_stale_answers_are_ignored() {
    let mut h = profiles_page();
    h.send(UiEvent::DeleteProfile);
    let token = h.confirm_token().unwrap();
    h.send(UiEvent::ConfirmAccepted("confirm-0".into()));
    assert!(h.state.confirm.is_some(), "stale token ignored");
    h.send(UiEvent::ConfirmAccepted(token.clone()));
    h.send(UiEvent::ConfirmAccepted(token));
    assert_eq!(
        h.fake().count(Call::DeleteProfile),
        1,
        "duplicate accept ignored"
    );
}

#[test]
fn only_one_confirmation_at_a_time() {
    let mut h = profiles_page();
    h.send(UiEvent::DeleteProfile);
    let first = h.confirm_token().unwrap();
    h.send(UiEvent::DeleteProfile);
    let second = h.confirm_token().unwrap();
    assert_ne!(first, second, "the new request replaces the old one");
    h.send(UiEvent::ConfirmAccepted(first));
    assert_eq!(h.fake().count(Call::DeleteProfile), 0);
}

#[test]
fn confirmation_is_cancelled_when_its_wheel_disappears() {
    let mut h = demo_harness();
    go(&mut h, Page::Wheel);
    h.send(UiEvent::EditWheel(G27.to_string()));
    h.send(UiEvent::RemoveSavedWheel(G27.to_string()));
    assert!(h.state.confirm.is_some());
    h.fake().remove_wheel(G27);
    h.advance(1000);
    assert!(h.state.confirm.is_none());
}

#[test]
fn confirmation_is_cancelled_when_the_connection_is_lost() {
    let mut h = demo_harness();
    h.fake().latch_emergency_stop();
    h.advance(1000);
    h.send(UiEvent::ResetEmergencyStopRequested);
    assert!(h.state.confirm.is_some());
    h.fake().set_running(false);
    h.advance(1000);
    assert!(h.state.confirm.is_none());
}

#[test]
fn reset_confirmation_is_cancelled_when_no_longer_latched() {
    let mut h = demo_harness();
    h.fake().latch_emergency_stop();
    h.advance(1000);
    h.send(UiEvent::ResetEmergencyStopRequested);
    let mut other = h.fake().connect();
    logicontrol_client::ControlApi::reset_emergency_stop(&mut other).unwrap();
    h.advance(1000);
    assert!(h.state.confirm.is_none());
}
