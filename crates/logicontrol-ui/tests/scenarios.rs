// SPDX-License-Identifier: GPL-3.0-or-later

//! End-to-end flows: reducer + in-memory broker driven synchronously by the
//! deterministic harness.

mod common;

use common::*;
use logicontrol_protocol::control::ImportConflictPolicy;
use logicontrol_protocol::ipc::ErrorKind;
use logicontrol_protocol::model::{ForceTestDirection, WheelModel};
use logicontrol_ui::document;
use logicontrol_ui::fake::{Call, FakeBroker, demo};
use logicontrol_ui::harness::Harness;
use logicontrol_ui::present::present;
use logicontrol_ui::reduce::{Effect, PickKind, PickOutcome, UiEvent};
use logicontrol_ui::state::*;
use logicontrol_ui::strings;
use logicontrol_ui::ui::ImportAction;

fn pick_file(h: &mut Harness, kind: PickKind, outcome: PickOutcome) {
    let token = h.last_pick(kind).expect("a file dialog was requested");
    h.send(UiEvent::FilePicked { token, outcome });
}

#[test]
fn create_profile_with_validation_errors_then_save() {
    let mut h = demo_harness();
    go(&mut h, Page::Profiles);
    h.send(UiEvent::NewProfile);
    h.send(UiEvent::NameEdited(String::new()));
    h.advance(300);
    let view = present(&h.state);
    assert!(!view.profiles.editor.name_error.is_empty());
    assert!(!view.profiles.editor.executable_error.is_empty());
    assert!(!view.profiles.editor_status.can_save);
    // Saving is impossible while issues are shown.
    h.send(UiEvent::Save(TuningTarget::Profile));
    assert_eq!(h.fake().count(Call::UpsertProfile), 0);

    h.send(UiEvent::BrowseExecutable);
    pick_file(
        &mut h,
        PickKind::Executable,
        PickOutcome::Executable {
            path: r"C:\Games\Kart\kart.exe".into(),
            product_name: Some("Kart Racer".into()),
            publisher: Some("Studio".into()),
        },
    );
    h.send(UiEvent::TuningValueChanged(
        TuningTarget::Profile,
        TuningField::RangeDegrees,
        540,
    ));
    h.advance(300);
    let view = present(&h.state);
    assert_eq!(
        view.profiles.editor.name.as_str(),
        "Kart Racer",
        "a new profile takes the product name"
    );
    assert_eq!(view.profiles.editor.name_error.as_str(), "");
    assert_eq!(view.profiles.editor.executable_error.as_str(), "");
    assert!(view.profiles.editor_status.can_save);

    h.send(UiEvent::Save(TuningTarget::Profile));
    let stored = h.fake().stored_profiles(DFGT);
    let saved = stored
        .iter()
        .find(|p| p.name == "Kart Racer")
        .expect("saved");
    assert_eq!(saved.settings.range_degrees, 540);
    let editor = h.state.profile_editor.as_ref().unwrap();
    assert_eq!(editor.id, Some(saved.id));
    assert!(!editor.is_dirty());
    let view = present(&h.state);
    assert_eq!(
        view.profiles.editor_status.saved_text.as_str(),
        strings::SAVED
    );
    assert!(
        view.profiles
            .profiles
            .iter()
            .any(|r| r.key.as_str() == saved.id.to_string())
    );
    // Edit and save again: an update, not a second profile.
    h.send(UiEvent::NameEdited("Kart Racer (night)".into()));
    h.send(UiEvent::Save(TuningTarget::Profile));
    assert_eq!(h.fake().stored_profiles(DFGT).len(), stored.len());
}

#[test]
fn duplicate_executable_is_caught_locally_and_by_the_broker() {
    let mut h = demo_harness();
    go(&mut h, Page::Profiles);
    h.send(UiEvent::DuplicateProfile);
    pick_file(
        &mut h,
        PickKind::Executable,
        PickOutcome::Executable {
            path: demo::AC_EXE.into(),
            product_name: Some("Assetto Corsa".into()),
            publisher: None,
        },
    );
    let view = present(&h.state);
    assert_eq!(
        view.profiles.editor.executable_error.as_str(),
        strings::error_kind_text(ErrorKind::DuplicateExecutable)
    );
    assert!(!view.profiles.editor_status.can_save);
    // The broker reports the same through ValidateProfile.
    h.advance(300);
    assert!(
        h.state
            .profile_editor
            .as_ref()
            .unwrap()
            .broker_issues
            .iter()
            .any(|i| i.kind == ErrorKind::DuplicateExecutable)
    );
    // Pick another executable: the copy can be saved.
    h.send(UiEvent::BrowseExecutable);
    pick_file(
        &mut h,
        PickKind::Executable,
        PickOutcome::Executable {
            path: r"C:\Games\ac-copy\acs.exe".into(),
            product_name: None,
            publisher: None,
        },
    );
    h.advance(300);
    assert!(present(&h.state).profiles.editor_status.can_save);
    h.send(UiEvent::Save(TuningTarget::Profile));
    assert_eq!(h.fake().stored_profiles(DFGT).len(), 7);
}

#[test]
fn import_preview_policy_change_and_commit() {
    let mut h = demo_harness();
    go(&mut h, Page::Profiles);
    h.send(UiEvent::ImportProfiles);
    let mut doc = demo::import_document(WheelModel::DrivingForceGT);
    doc.profiles.pop(); // no relink needed
    pick_file(
        &mut h,
        PickKind::ImportFile,
        PickOutcome::ImportFile {
            file_name: "profiles.json".into(),
            bytes: document::export_bytes(&doc),
        },
    );
    let view = present(&h.state);
    assert!(view.profiles.import_preview.open);
    let actions: Vec<_> = view
        .profiles
        .import_entries
        .iter()
        .map(|e| e.action)
        .collect();
    assert_eq!(
        actions,
        vec![ImportAction::Add, ImportAction::Add, ImportAction::Skip]
    );
    assert_eq!(
        view.profiles.import_entries[2].reason.as_str(),
        strings::IMPORT_REASON_KEEP
    );
    assert!(view.profiles.import_preview.can_import);
    assert_eq!(
        h.fake().stored_profiles(DFGT).len(),
        6,
        "a dry run writes nothing"
    );

    h.send(UiEvent::ImportPolicyChanged(ImportConflictPolicy::Replace));
    let view = present(&h.state);
    assert_eq!(
        view.profiles.import_entries[2].action,
        ImportAction::Replace
    );
    assert_eq!(
        h.fake().count(Call::ImportProfiles),
        2,
        "the dry run ran again"
    );

    h.send(UiEvent::ImportConfirm);
    assert!(h.state.import.is_none(), "dialog closed");
    assert_eq!(h.fake().stored_profiles(DFGT).len(), 8);
    let message = h.state.messages.iter().find(|m| m.key == "import").unwrap();
    assert_eq!(message.text, strings::import_done(2, 1, 0));
}

#[test]
fn import_with_an_entry_to_relink_cannot_be_committed() {
    let mut h = demo_harness();
    go(&mut h, Page::Profiles);
    h.send(UiEvent::ImportProfiles);
    pick_file(
        &mut h,
        PickKind::ImportFile,
        PickOutcome::ImportFile {
            file_name: "profiles.json".into(),
            bytes: document::export_bytes(&demo::import_document(WheelModel::DrivingForceGT)),
        },
    );
    let view = present(&h.state);
    let last = view.profiles.import_entries.last().unwrap();
    assert_eq!(last.action, ImportAction::Reject);
    assert_eq!(last.reason.as_str(), strings::IMPORT_NEEDS_RELINK);
    assert_eq!(last.executable.as_str(), "pcsx2-qt.exe");
    assert!(!view.profiles.import_preview.can_import);
    h.send(UiEvent::ImportConfirm);
    assert_eq!(
        h.fake().count(Call::ImportProfiles),
        1,
        "no commit attempted"
    );
    h.send(UiEvent::ImportCancel);
    assert!(h.state.import.is_none());
    assert_eq!(h.fake().stored_profiles(DFGT).len(), 6);
}

#[test]
fn import_of_a_file_for_another_model_is_refused_up_front() {
    let mut h = demo_harness();
    go(&mut h, Page::Profiles);
    h.send(UiEvent::ImportProfiles);
    pick_file(
        &mut h,
        PickKind::ImportFile,
        PickOutcome::ImportFile {
            file_name: "g27.json".into(),
            bytes: document::export_bytes(&demo::import_document(WheelModel::G27)),
        },
    );
    assert!(h.state.import.is_none());
    assert_eq!(h.fake().count(Call::ImportProfiles), 0);
    let message = h.state.messages.iter().find(|m| m.key == "import").unwrap();
    assert!(message.text.contains("G27"));
}

#[test]
fn export_without_paths_then_import_elsewhere_needs_relinking() {
    let mut h = demo_harness();
    go(&mut h, Page::Profiles);
    h.send(UiEvent::ExportProfiles(false));
    let (token, name, bytes) = h.last_save().expect("save dialog requested");
    assert_eq!(name, "logicontrol-profiles-driving-force-gt.json");
    let doc = document::parse_import(&bytes, WheelModel::DrivingForceGT).unwrap();
    assert_eq!(doc.profiles.len(), 6);
    assert!(doc.profiles.iter().all(|p| p.executable_path.is_empty()));
    assert_eq!(doc.profiles[0].executable_name, "acs.exe");
    h.send(UiEvent::FileSaved {
        token,
        outcome: Ok(r"C:\Exports\p.json".into()),
    });
    assert!(h.state.messages.iter().any(|m| m.key == "export"));

    // Another machine: a fresh broker with an empty Driving Force GT.
    let other = FakeBroker::with_wheels(vec![logicontrol_ui::fake::FakeWheel {
        info: demo::dfgt(true),
        default: demo::default_tuning(WheelModel::DrivingForceGT),
        profiles: Vec::new(),
    }]);
    let mut h2 = harness_with(other);
    go(&mut h2, Page::Profiles);
    h2.send(UiEvent::ImportProfiles);
    pick_file(
        &mut h2,
        PickKind::ImportFile,
        PickOutcome::ImportFile {
            file_name: name,
            bytes,
        },
    );
    let view = present(&h2.state);
    assert_eq!(view.profiles.import_entries.len(), 6);
    assert!(
        view.profiles
            .import_entries
            .iter()
            .all(|e| e.action == ImportAction::Reject
                && e.reason.as_str() == strings::IMPORT_NEEDS_RELINK)
    );
    assert!(!view.profiles.import_preview.can_import);
    assert!(h2.fake().stored_profiles(DFGT).is_empty());
}

#[test]
fn export_with_paths_round_trips() {
    let mut h = demo_harness();
    go(&mut h, Page::Profiles);
    h.send(UiEvent::ExportProfiles(true));
    let (_, _, bytes) = h.last_save().unwrap();
    let doc = document::parse_import(&bytes, WheelModel::DrivingForceGT).unwrap();
    assert_eq!(doc.profiles[0].executable_path, demo::AC_EXE);
    assert!(h.state.preferences.export_include_paths);
}

#[test]
fn wheel_removed_elsewhere_while_editing_discards_its_drafts() {
    let mut h = demo_harness();
    go(&mut h, Page::Wheel);
    h.send(UiEvent::EditWheel(G27.to_string()));
    h.send(UiEvent::TuningValueChanged(
        TuningTarget::WheelDefault,
        TuningField::MasterPercent,
        40,
    ));
    assert!(h.state.wheel_editor.is_dirty());
    h.send(UiEvent::RemoveSavedWheel(G27.to_string()));
    assert!(h.state.confirm.is_some());
    h.fake().remove_wheel(G27);
    h.advance(1000);
    assert!(
        h.state.confirm.is_none(),
        "the confirmation's subject is gone"
    );
    assert_ne!(h.state.workspace.wheel, Some(G27));
    assert!(!h.state.any_dirty());
    assert!(
        h.state
            .messages
            .iter()
            .any(|m| m.text == strings::MSG_WHEEL_GONE_DISCARDED)
    );
    assert_eq!(
        h.state.workspace.wheel,
        Some(DFGT),
        "falls back to the active wheel"
    );
}

#[test]
fn emergency_stop_during_a_force_test() {
    let mut h = input_page();
    hold(&mut h, HoldDirection::Right);
    h.advance(200);
    assert_eq!(h.fake().force_active(), Some(ForceTestDirection::Right));
    let fx = h.send(UiEvent::EmergencyStop);
    assert!(h.state.force.held.is_none());
    assert_eq!(h.fake().force_active(), None);
    assert!(h.fake().emergency_stop_latched());
    assert!(fx.iter().any(|e| matches!(
        e,
        Effect::StopTimer(logicontrol_ui::reduce::TimerId::ForceRenew)
    )));
    h.advance(1000);
    let view = present(&h.state);
    assert!(view.app.emergency_stop_latched);
    assert!(!view.input.force_test_enabled);
    let fx = h.send(UiEvent::ForceTestPressed(HoldDirection::Right, true));
    assert!(safety(&fx).is_empty(), "no test while latched");
    // Reset only through the confirmation.
    h.send(UiEvent::ResetEmergencyStopRequested);
    let token = h.confirm_token().unwrap();
    h.send(UiEvent::ConfirmAccepted(token));
    assert!(!h.fake().emergency_stop_latched());
    assert!(present(&h.state).input.force_test_enabled);
}

#[test]
fn broker_disappearing_and_reappearing() {
    let mut h = demo_harness();
    go(&mut h, Page::Profiles);
    h.send(UiEvent::NameEdited("Kept".into()));
    h.fake().set_running(false);
    h.advance(1000);
    assert!(matches!(h.state.connection, Connection::Lost(_)));
    let view = present(&h.state);
    assert_eq!(
        view.profiles.content_state,
        logicontrol_ui::ui::ContentState::BrokerStopped
    );
    assert_eq!(
        view.app.broker_status,
        logicontrol_ui::ui::BrokerStatus::ConnectionLost
    );
    // Restarted broker: re-attached on the next tick, drafts kept.
    h.fake().set_running(true);
    h.advance(1000);
    assert_eq!(h.state.connection, Connection::Connected);
    let editor = h.state.profile_editor.as_ref().unwrap();
    assert_eq!(editor.draft.name, "Kept");
    assert!(editor.is_dirty());
    h.send(UiEvent::Save(TuningTarget::Profile));
    assert_eq!(h.fake().stored_profiles(DFGT)[0].name, "Kept");
}

#[test]
fn support_bundle_is_built_redacted_and_handed_to_a_save_effect() {
    let mut h = demo_harness();
    h.fake()
        .add_provider_session("Truck", r"C:\Users\Tester\Games\Truck.exe");
    h.advance(1000);
    go(&mut h, Page::Diagnostics);
    h.send(UiEvent::ExportSupportBundle(false));
    let (token, name, bytes) = h.last_save().expect("save requested");
    assert!(name.starts_with("logicontrol-support-") && name.ends_with(".zip"));
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    assert_eq!(zip.len(), 4);
    let mut json = String::new();
    std::io::Read::read_to_string(&mut zip.by_name("diagnostics.json").unwrap(), &mut json)
        .unwrap();
    assert!(!json.contains(r"C:\\Users\\Tester"), "{json}");
    assert!(!json.contains(&DFGT.to_string()));
    assert!(json.contains("redacted"));
    h.send(UiEvent::FileSaved {
        token,
        outcome: Ok(r"C:\out.zip".into()),
    });
    assert!(h.state.messages.iter().any(|m| m.key == "bundle"));
    assert!(!h.state.preferences.bundle_include_private);
}
