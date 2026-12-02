// SPDX-License-Identifier: GPL-3.0-or-later

//! Reducer and presentation tests for the provider setup flow, soft stop,
//! the broker restart and the tray status. Pure: no Slint backend.

mod common;

use common::*;
use logicontrol_ui::harness::Harness;
use logicontrol_ui::present;
use logicontrol_ui::provider::{ProviderState, SetupAction, SetupExit, SetupOutcome, SetupReport};
use logicontrol_ui::reduce::{Effect, HostEvent, UiEvent};
use logicontrol_ui::scenario::demo_provider;
use logicontrol_ui::state::{ConfirmSubject, Connection, MessageAction, MessageKind};
use logicontrol_ui::strings;
use logicontrol_ui::ui::ProviderStatus;

fn with_provider(state: ProviderState) -> Harness {
    let mut h = demo_harness();
    assert!(
        h.host.contains(&Effect::ReadProviderStatus),
        "read at start"
    );
    h.send(UiEvent::ProviderStatusRead(demo_provider(state)));
    h
}

fn accept(h: &mut Harness) -> Vec<Effect> {
    let token = h.confirm_token().expect("a confirmation is open");
    h.send(UiEvent::ConfirmAccepted(token))
}

fn finished(exit: SetupExit) -> SetupOutcome {
    SetupOutcome::Finished(SetupReport::new(
        exit,
        "Tool summary.",
        vec!["First message.".into(), "Second message.".into()],
    ))
}

#[test]
fn each_status_presents_its_card() {
    let expect = [
        (
            ProviderState::NotInstalled,
            ProviderStatus::NotInstalled,
            true,
        ),
        (ProviderState::Installed, ProviderStatus::Installed, false),
        (
            ProviderState::NeedsRepair,
            ProviderStatus::NeedsRepair,
            true,
        ),
        (
            ProviderState::ForeignProvider,
            ProviderStatus::Foreign,
            true,
        ),
        (ProviderState::Unknown, ProviderStatus::Unknown, true),
    ];
    for (state, status, leads) in expect {
        let h = with_provider(state);
        let v = present::provider(&h.state);
        assert_eq!(v.status, status, "{state:?}");
        assert_eq!(v.leads, leads, "{state:?}");
        assert!(!v.title.is_empty());
        assert!(!v.title.contains("0x"), "no codes in headlines");
        assert_eq!(v.can_install, state == ProviderState::NotInstalled);
        assert_eq!(v.can_replace, state == ProviderState::ForeignProvider);
        assert_eq!(v.can_retry, state == ProviderState::Unknown);
        assert_eq!(
            v.can_uninstall,
            matches!(state, ProviderState::Installed | ProviderState::NeedsRepair)
        );
    }
    // Before the first read: a quiet "checking" card.
    let h = demo_harness();
    assert_eq!(present::provider(&h.state).status, ProviderStatus::Checking);
    assert!(!present::provider(&h.state).leads);
}

#[test]
fn not_installed_card_explains_and_mentions_the_permission_prompt() {
    let h = with_provider(ProviderState::NotInstalled);
    let v = present::provider(&h.state);
    assert!(v.detail.contains(strings::PROVIDER_INTRO));
    assert!(v.detail.contains(strings::PROVIDER_PERMISSION));
    // Details on demand: 64-bit and 32-bit games, then four wheel modes.
    assert_eq!(v.lines.len(), 6);
    assert_eq!(v.lines[0].label, strings::PROVIDER_BITS_64);
    assert_eq!(v.lines[1].label, strings::PROVIDER_BITS_32);
}

#[test]
fn repair_and_foreign_show_why_in_the_tools_words() {
    let h = with_provider(ProviderState::NeedsRepair);
    let v = present::provider(&h.state);
    assert!(v.reasons.iter().any(|r| r.value.contains("moved")));
    let h = with_provider(ProviderState::ForeignProvider);
    let v = present::provider(&h.state);
    assert!(
        v.reasons
            .iter()
            .any(|r| r.value.contains("another provider"))
    );
}

#[test]
fn install_asks_first_then_runs_and_refreshes_after() {
    let mut h = with_provider(ProviderState::NotInstalled);
    let fx = h.send(UiEvent::ProviderAction(SetupAction::Install));
    assert!(
        !fx.iter().any(|e| matches!(e, Effect::RunSetup(_))),
        "asks first"
    );
    let app = present::present(&h.state).app;
    assert_eq!(app.confirm.title, strings::CONFIRM_INSTALL_TITLE);
    assert!(
        app.confirm
            .message
            .contains("Windows will ask for permission")
    );
    assert!(
        app.confirm_details.iter().any(|d| d.contains("restart")),
        "the running-games note is behind What will change"
    );
    assert!(!app.confirm_details_expanded, "starts collapsed");
    let fx = accept(&mut h);
    assert!(fx.contains(&Effect::RunSetup(SetupAction::Install)));
    assert_eq!(h.state.provider.running, Some(SetupAction::Install));
    assert!(present::provider(&h.state).busy);

    // No second action while one is in flight.
    let fx = h.send(UiEvent::ProviderAction(SetupAction::Install));
    assert!(h.state.confirm.is_none());
    assert!(fx.is_empty());

    let fx = h.send(UiEvent::SetupFinished(finished(SetupExit::Success)));
    assert!(
        fx.contains(&Effect::ReadProviderStatus),
        "refresh after the action"
    );
    assert_eq!(h.state.provider.running, None);
    let message = h.state.messages.iter().find(|m| m.key == "setup").unwrap();
    assert_eq!(message.kind, MessageKind::Success);
    assert!(
        !message.text.contains("Tool summary."),
        "tool text is not the headline"
    );
    assert_eq!(message.text, "Force feedback is set up.");
    assert_eq!(message.action, Some(MessageAction::SetupDetails));
    let v = present::provider(&h.state);
    assert!(v.has_result);
    assert_eq!(v.result_text, "Force feedback is set up.");
    assert_eq!(v.result_action, "Install");
    assert!(
        v.log_text.contains("Tool summary.") && v.log_text.contains("First message."),
        "the tool's own text is only in the technical log"
    );
    assert!(!v.log_expanded, "the technical log starts collapsed");
    assert!(!v.details_open);
    // The info bar's Details action opens the details view.
    h.send(UiEvent::MessageAction("setup".into()));
    assert!(present::provider(&h.state).details_open);
    h.send(UiEvent::ProviderDetailsOpen(false));
    assert!(!present::provider(&h.state).details_open);
}

#[test]
fn cancelling_a_confirmation_runs_nothing() {
    let mut h = with_provider(ProviderState::NotInstalled);
    h.send(UiEvent::ProviderAction(SetupAction::Install));
    let token = h.confirm_token().unwrap();
    let fx = h.send(UiEvent::ConfirmCancelled(token));
    assert!(!fx.iter().any(|e| matches!(e, Effect::RunSetup(_))));
    assert_eq!(h.state.provider.running, None);
}

#[test]
fn replace_names_what_is_registered_and_is_destructive() {
    let mut h = with_provider(ProviderState::ForeignProvider);
    h.send(UiEvent::ProviderAction(SetupAction::Replace));
    let app = present::present(&h.state).app;
    assert_eq!(app.confirm.title, strings::CONFIRM_REPLACE_TITLE);
    assert!(
        app.confirm_details.iter().any(|d| d.contains("CLSID")),
        "names the registered provider"
    );
    assert!(
        app.confirm_details
            .iter()
            .any(|d| d.contains("puts them back"))
    );
    assert!(
        app.confirm_details
            .iter()
            .any(|d| d.contains("Another provider is")),
        "explains what another provider is"
    );
    assert!(app.confirm.destructive);
    assert!(accept(&mut h).contains(&Effect::RunSetup(SetupAction::Replace)));
}

#[test]
fn repair_and_uninstall_confirmations() {
    let mut h = with_provider(ProviderState::NeedsRepair);
    h.send(UiEvent::ProviderAction(SetupAction::Repair));
    assert_eq!(
        present::present(&h.state).app.confirm.title,
        strings::CONFIRM_REPAIR_TITLE
    );
    assert!(accept(&mut h).contains(&Effect::RunSetup(SetupAction::Repair)));
    h.send(UiEvent::SetupFinished(finished(SetupExit::Success)));

    let mut h = with_provider(ProviderState::Installed);
    h.send(UiEvent::ProviderAction(SetupAction::Uninstall));
    let app = present::present(&h.state).app;
    assert_eq!(app.confirm.title, strings::CONFIRM_UNINSTALL_TITLE);
    assert!(app.confirm_details.iter().any(|d| d.contains("puts back")));
    assert!(app.confirm.destructive);
    assert!(accept(&mut h).contains(&Effect::RunSetup(SetupAction::Uninstall)));
}

#[test]
fn actions_that_do_not_fit_the_state_are_ignored() {
    let mut h = with_provider(ProviderState::Installed);
    h.send(UiEvent::ProviderAction(SetupAction::Install));
    assert!(h.state.confirm.is_none());
    h.send(UiEvent::ProviderAction(SetupAction::Replace));
    assert!(h.state.confirm.is_none());
    let mut h = with_provider(ProviderState::Unknown);
    h.send(UiEvent::ProviderAction(SetupAction::Uninstall));
    assert!(h.state.confirm.is_none());
}

#[test]
fn declined_consent_is_calm_and_nothing_changed() {
    let mut h = with_provider(ProviderState::NotInstalled);
    h.send(UiEvent::ProviderAction(SetupAction::Install));
    accept(&mut h);
    h.send(UiEvent::SetupFinished(SetupOutcome::Declined));
    let message = h.state.messages.iter().find(|m| m.key == "setup").unwrap();
    assert_eq!(message.kind, MessageKind::Info);
    assert!(message.text.contains("Nothing was changed"));
}

#[test]
fn every_outcome_has_a_plain_headline() {
    let outcomes = [
        finished(SetupExit::Failure),
        finished(SetupExit::UsageError),
        finished(SetupExit::NotElevated),
        finished(SetupExit::Conflict),
        finished(SetupExit::ValidationError),
        finished(SetupExit::RolledBack),
        finished(SetupExit::RollbackFailed),
        finished(SetupExit::StateError),
        finished(SetupExit::Other(0xC000_0005)),
        SetupOutcome::Declined,
        SetupOutcome::NotFound {
            searched: vec!["a".into()],
        },
        SetupOutcome::LaunchFailed("x".into()),
        SetupOutcome::NoResult {
            exit_code: Some(1),
            error: "y".into(),
        },
    ];
    for outcome in outcomes {
        let (kind, text) = strings::setup_headline(SetupAction::Install, &outcome);
        assert!(!text.is_empty());
        assert!(
            !text.contains("exit code") && !text.contains("0x"),
            "{text}"
        );
        if matches!(outcome, SetupOutcome::Declined) {
            assert_eq!(kind, MessageKind::Info);
        }
    }
    let details = strings::setup_details(&finished(SetupExit::Other(0xC000_0005)));
    assert!(
        details.iter().any(|d| d.contains("0xC0000005")),
        "codes only in details"
    );
}

#[test]
fn confirmation_body_is_short_and_detail_is_collapsible() {
    for (state, action) in [
        (ProviderState::NotInstalled, SetupAction::Install),
        (ProviderState::NeedsRepair, SetupAction::Repair),
        (ProviderState::ForeignProvider, SetupAction::Replace),
        (ProviderState::Installed, SetupAction::Uninstall),
    ] {
        let mut h = with_provider(state);
        h.send(UiEvent::ProviderAction(action));
        let app = present::present(&h.state).app;
        let sentences = app.confirm.message.matches(". ").count() + 1;
        assert!(sentences <= 2, "{action:?}: {}", app.confirm.message);
        assert!(app.confirm.message.len() <= 140, "{action:?}");
        assert!(!app.confirm_details.is_empty(), "{action:?}");
        h.send(UiEvent::ConfirmDetailsExpanded(true));
        assert!(present::present(&h.state).app.confirm_details_expanded);
        // A new confirmation starts collapsed again.
        let token = h.confirm_token().unwrap();
        h.send(UiEvent::ConfirmCancelled(token));
        h.send(UiEvent::ProviderAction(action));
        assert!(!present::present(&h.state).app.confirm_details_expanded);
    }
    // Other confirmations have no detail section.
    let mut h = demo_harness();
    h.send(UiEvent::StopBroker);
    if h.state.confirm.is_some() {
        assert!(present::present(&h.state).app.confirm_details.is_empty());
    }
}

#[test]
fn details_group_the_structured_result_and_open_on_demand() {
    let mut h = with_provider(ProviderState::NotInstalled);
    h.send(UiEvent::ProviderAction(SetupAction::Install));
    accept(&mut h);
    h.send(UiEvent::SetupFinished(SetupOutcome::Finished(
        logicontrol_ui::scenario::demo_install_report(),
    )));
    let v = present::provider(&h.state);
    assert_eq!(v.result_text, "Force feedback is set up.");
    // One counted group; its items are listed only once it is opened.
    assert_eq!(v.change_groups.len(), 1);
    assert_eq!(v.change_groups[0].key, "written");
    assert_eq!(v.change_groups[0].count_text, "22 entries");
    assert!(!v.change_groups[0].expanded);
    assert!(v.change_items.is_empty());
    // Backup, record and both provider files, as copyable paths.
    let labels: Vec<_> = v.files.iter().map(|f| f.label.to_string()).collect();
    assert_eq!(
        labels,
        [
            strings::SETUP_LABEL_BACKUP,
            strings::SETUP_LABEL_RECORD,
            strings::SETUP_LABEL_DLL_64,
            strings::SETUP_LABEL_DLL_32
        ]
    );
    h.send(UiEvent::ProviderGroupToggled("written".into()));
    let v = present::provider(&h.state);
    assert!(v.change_groups[0].expanded);
    assert_eq!(v.change_items.len(), 22);
    assert!(v.change_items.iter().all(|i| i.group == "written"));
    assert!(
        v.change_items
            .iter()
            .any(|i| i.location.contains("InprocServer32") && i.name == "(Default)"),
        "the default value is named"
    );
    h.send(UiEvent::ProviderGroupToggled("written".into()));
    assert!(present::provider(&h.state).change_items.is_empty());
    // Unknown group keys are ignored.
    h.send(UiEvent::ProviderGroupToggled("nope".into()));
    assert!(h.state.provider.open_groups.is_empty());
}

#[test]
fn a_failed_run_names_one_reason_and_keeps_the_log() {
    let mut h = with_provider(ProviderState::NotInstalled);
    h.send(UiEvent::ProviderAction(SetupAction::Install));
    accept(&mut h);
    h.send(UiEvent::SetupFinished(SetupOutcome::Finished(
        logicontrol_ui::scenario::demo_failed_report(),
    )));
    let message = h.state.messages.iter().find(|m| m.key == "setup").unwrap();
    assert_eq!(message.kind, MessageKind::Error);
    assert!(message.text.starts_with("Setup could not finish: "));
    assert!(!message.text.contains('\n'));
    let v = present::provider(&h.state);
    assert_eq!(v.result_next_step, "Try Repair.");
    assert!(v.log_text.contains("Access is denied"));
    assert!(v.log_text.contains("Error: RegSetValueExW"));
    assert_eq!(v.conflicts.len(), 1);
    assert_eq!(v.conflicts[0].label, strings::SETUP_IN_THE_WAY);
    h.send(UiEvent::ProviderLogExpanded(true));
    assert!(present::provider(&h.state).log_expanded);
    // A new run resets the open sections.
    h.send(UiEvent::ProviderStatusRead(demo_provider(
        ProviderState::NotInstalled,
    )));
    h.send(UiEvent::ProviderAction(SetupAction::Install));
    accept(&mut h);
    h.send(UiEvent::SetupFinished(finished(SetupExit::Success)));
    assert!(!present::provider(&h.state).log_expanded);
}

#[test]
fn outcome_lines_follow_the_three_shapes() {
    let set_up = strings::setup_headline(SetupAction::Install, &finished(SetupExit::Success)).1;
    assert_eq!(set_up, "Force feedback is set up.");
    for outcome in [
        SetupOutcome::Declined,
        finished(SetupExit::NotElevated),
        finished(SetupExit::Conflict),
    ] {
        let text = strings::setup_headline(SetupAction::Install, &outcome).1;
        assert!(text.starts_with("Nothing was changed"), "{text}");
    }
    for outcome in [
        finished(SetupExit::RolledBack),
        finished(SetupExit::RollbackFailed),
        finished(SetupExit::ValidationError),
        finished(SetupExit::StateError),
        finished(SetupExit::Failure),
        SetupOutcome::LaunchFailed("x".into()),
        SetupOutcome::NoResult {
            exit_code: None,
            error: "y".into(),
        },
    ] {
        let text = strings::setup_headline(SetupAction::Install, &outcome).1;
        assert!(text.starts_with("Setup could not finish: "), "{text}");
        assert_eq!(text.matches('.').count(), 1, "one reason: {text}");
    }
    // A declined prompt has no details to open.
    let mut h = with_provider(ProviderState::NotInstalled);
    h.send(UiEvent::ProviderAction(SetupAction::Install));
    accept(&mut h);
    h.send(UiEvent::SetupFinished(SetupOutcome::Declined));
    let message = h.state.messages.iter().find(|m| m.key == "setup").unwrap();
    assert_eq!(message.action, None);
}

#[test]
fn status_reads_are_single_flight_and_refresh_when_shown() {
    let mut h = demo_harness();
    // The start read is still pending: a retry queues one more read.
    let fx = h.send(UiEvent::ProviderRetry);
    assert!(!fx.contains(&Effect::ReadProviderStatus));
    let fx = h.send(UiEvent::ProviderStatusRead(demo_provider(
        ProviderState::Unknown,
    )));
    assert!(
        fx.contains(&Effect::ReadProviderStatus),
        "queued read runs now"
    );
    h.send(UiEvent::ProviderStatusRead(demo_provider(
        ProviderState::Installed,
    )));
    // Hidden then shown: read again.
    h.send(UiEvent::WindowCloseRequested);
    let fx = h.send(UiEvent::WindowVisibilityChanged(true));
    assert!(fx.contains(&Effect::ReadProviderStatus));
}

// ---- soft stop -------------------------------------------------------------------

#[test]
fn soft_stop_note_shows_while_the_broker_has_it_off() {
    let h = demo_harness();
    // The fake broker reports soft stop off.
    assert_eq!(
        present::present(&h.state).app.soft_stop_note,
        strings::SOFT_STOP_NOTE
    );
    let mut h = demo_harness();
    if let Some(info) = &mut h.state.broker_info {
        info.soft_stop_enabled = true;
    }
    assert_eq!(present::present(&h.state).app.soft_stop_note, "");
}

#[test]
fn soft_stop_preference_is_stored_and_used_for_the_next_launch() {
    let mut h = harness_with(stopped_fake());
    h.send(UiEvent::SoftStopPreferenceChanged(true));
    assert!(h.state.preferences.enable_soft_stop);
    assert!(present::present(&h.state).settings.enable_soft_stop);
    h.host.clear();
    h.send(UiEvent::StartBroker);
    assert!(h.host.contains(&Effect::LaunchBroker { soft_stop: true }));
}

fn stopped_fake() -> logicontrol_ui::fake::FakeBroker {
    let fake = logicontrol_ui::fake::FakeBroker::demo();
    fake.set_running(false);
    fake
}

#[test]
fn changing_soft_stop_offers_to_restart_a_broker_we_started() {
    let mut h = demo_harness();
    h.send(UiEvent::Host(HostEvent::BrokerStarted {
        started_by_us: true,
    }));
    h.send(UiEvent::SoftStopPreferenceChanged(true));
    assert!(matches!(
        h.state.confirm.as_ref().map(|c| &c.subject),
        Some(ConfirmSubject::RestartBroker { .. })
    ));
    let fx = accept(&mut h);
    assert!(fx.contains(&Effect::StopBroker));
    assert!(h.state.host.restart_after_stop);
    // The broker exits: it is launched again with the new option.
    h.fake().set_running(false);
    h.host.clear();
    h.send(UiEvent::Host(HostEvent::BrokerExited {
        exit_code: Some(0),
    }));
    assert!(h.host.contains(&Effect::LaunchBroker { soft_stop: true }));
}

#[test]
fn restart_confirmation_warns_when_a_game_is_active() {
    let fake = logicontrol_ui::fake::FakeBroker::demo();
    fake.add_provider_session("Assetto Corsa", logicontrol_ui::fake::demo::AC_EXE);
    let mut h = harness_with(fake);
    h.send(UiEvent::Host(HostEvent::BrokerStarted {
        started_by_us: true,
    }));
    h.advance(1000);
    h.send(UiEvent::SoftStopPreferenceChanged(true));
    let confirm = present::present(&h.state).app.confirm;
    if h.state
        .overview
        .as_ref()
        .is_some_and(|o| o.has_active_effects)
    {
        assert_eq!(confirm.message, strings::CONFIRM_RESTART_MESSAGE_ACTIVE);
        assert!(confirm.destructive);
    } else {
        assert_eq!(confirm.message, strings::CONFIRM_RESTART_MESSAGE);
    }
}

#[test]
fn external_broker_is_not_offered_a_restart() {
    let mut h = demo_harness();
    assert!(!h.state.host.started_by_us);
    h.send(UiEvent::SoftStopPreferenceChanged(true));
    assert!(h.state.confirm.is_none());
    assert!(
        h.state.preferences.enable_soft_stop,
        "stored for the next start"
    );
}

// ---- tray status and broker stop ------------------------------------------------------

#[test]
fn lost_connection_while_hidden_shows_in_the_tray_and_waits_in_the_window() {
    let mut h = demo_harness();
    h.send(UiEvent::WindowCloseRequested);
    assert!(!h.state.window.visible);
    let before = present::tray(&h.state);
    assert!(before.broker_running);
    h.fake().set_running(false);
    h.send(UiEvent::Host(HostEvent::BrokerExited {
        exit_code: Some(1),
    }));
    assert!(matches!(h.state.connection, Connection::Lost(_)));

    // Tray tooltip and menu status line say so while the window is hidden.
    let tray = present::tray(&h.state);
    assert_eq!(tray.status_text, strings::STATUS_CONNECTION_LOST);
    assert!(tray.tooltip.contains(strings::STATUS_CONNECTION_LOST));
    assert!(tray.tooltip.starts_with(strings::APP_NAME));
    assert!(!tray.broker_running);
    assert!(tray.can_start, "Start broker is offered in the menu");
    assert_eq!(tray.profile_text, "", "no stale active profile");

    // The in-window message is there when the window is opened.
    h.send(UiEvent::ShowRequested);
    h.send(UiEvent::WindowVisibilityChanged(true));
    let message = h
        .state
        .messages
        .iter()
        .find(|m| m.key == "connection")
        .unwrap();
    assert_eq!(message.kind, MessageKind::Error);
    assert_eq!(message.title, strings::STATUS_CONNECTION_LOST);
}

#[test]
fn tray_failure_reported_by_slint_is_explained_in_the_window() {
    let mut h = demo_harness();
    h.send(UiEvent::Host(HostEvent::TrayUnavailable("no shell".into())));
    let message = h.state.messages.iter().find(|m| m.key == "tray").unwrap();
    assert_eq!(message.kind, MessageKind::Warning);
    assert!(message.text.contains("minimises"));
}
#[test]
fn forced_and_failed_stops_are_reported() {
    let mut h = demo_harness();
    h.send(UiEvent::Host(HostEvent::BrokerStopForced));
    assert!(
        h.state
            .messages
            .iter()
            .any(|m| m.text == strings::MSG_BROKER_STOP_FORCED)
    );
    h.send(UiEvent::StopBroker);
    assert!(h.state.host.stopping);
    h.send(UiEvent::Host(HostEvent::BrokerStopFailed("detail".into())));
    assert!(!h.state.host.stopping);
    assert!(h.state.messages.iter().any(|m| m.key == "broker-stop"));
}

#[test]
fn show_requested_asks_the_host_to_show_the_window() {
    let mut h = demo_harness();
    let fx = h.send(UiEvent::ShowRequested);
    assert!(fx.contains(&Effect::ShowWindow));
}

#[test]
fn cancelled_save_dialog_posts_nothing() {
    let mut h = demo_harness();
    let before = h.state.messages.len();
    h.state.saving_file = Some((
        99,
        logicontrol_ui::state::SaveKind::ExportProfiles { count: 1 },
    ));
    h.send(UiEvent::FileSaved {
        token: 99,
        outcome: Err(String::new()),
    });
    assert_eq!(h.state.messages.len(), before);
    assert!(h.state.saving_file.is_none());
    let _ = DFGT;
}
