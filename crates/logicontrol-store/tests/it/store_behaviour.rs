// SPDX-License-Identifier: GPL-3.0-or-later

//! New behaviour of the Rust store: quarantine, atomic-save faults, validation
//! kinds, import/export, limits, tolerant reading and concurrency.

mod common;

use common::*;
use logicontrol_common::{ConfigurationId, Severity};
use logicontrol_protocol::control::{
    DeleteProfileRequest, ImportAction, ImportConflictPolicy, ImportRequest, ProfileExportDocument,
    SetWheelDefaultRequest, UpsertProfileRequest, WheelTuningSettings,
};
use logicontrol_protocol::ipc::{ErrorKind, ResultCode};
use logicontrol_protocol::model::{WheelIdentityStatus, WheelModel};
use logicontrol_store::{ProfileStore, StoreError};
use std::fs::OpenOptions;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;
use time::macros::datetime;

fn dfgt(store: &ProfileStore, dir: &Path) -> ConfigurationId {
    let _ = dir;
    let id = wheel_id(1);
    store
        .ensure_wheel(id, WheelModel::DrivingForceGT, "Driving Force GT")
        .unwrap();
    id
}

/// Every file in `dir` with its bytes, for "nothing was lost" assertions.
fn contents(dir: &Path) -> Vec<(String, Vec<u8>)> {
    file_names(dir)
        .into_iter()
        .map(|name| {
            let bytes = std::fs::read(dir.join(&name)).unwrap();
            (name, bytes)
        })
        .collect()
}

fn assert_preserved(dir: &Path, original: &[u8], prefix: &str) {
    let found = file_names(dir)
        .into_iter()
        .filter(|name| name.starts_with(prefix))
        .any(|name| std::fs::read(dir.join(name)).unwrap() == original);
    assert!(
        found,
        "no {prefix}* file holds the original bytes: {:?}",
        file_names(dir)
    );
}

// ---------------------------------------------------------------- quarantine

fn quarantine_case(content: &[u8], expected_kind: ErrorKind) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(store_file(dir.path()), content).unwrap();
    let h = Harness::new();
    let store = h.open(dir.path());
    let warning = store.store_warning_detail().expect("warning");
    assert_eq!(warning.kind, expected_kind);
    assert!(store.wheel_configurations().is_empty());
    assert!(!store_file(dir.path()).exists(), "primary moved aside");
    assert_eq!(
        file_names(dir.path()),
        vec!["profiles.v2.json.corrupt-20261128T101500Z".to_owned()]
    );
    assert_preserved(dir.path(), content, "profiles.v2.json.corrupt-");
    assert!(
        h.diagnostics
            .entries()
            .iter()
            .any(|e| e.severity == Severity::Error && e.area == "profiles")
    );
    // Saving afterwards never touches the preserved file.
    dfgt(&store, dir.path());
    assert_preserved(dir.path(), content, "profiles.v2.json.corrupt-");
    // A second quarantine at the same second does not overwrite the first.
    std::fs::write(store_file(dir.path()), b"also bad").unwrap();
    std::fs::remove_file(dir.path().join("profiles.v2.json.bak")).ok();
    let again = h.open(dir.path());
    assert!(again.store_warning().is_some());
    assert_preserved(dir.path(), content, "profiles.v2.json.corrupt-");
    assert_preserved(dir.path(), b"also bad", "profiles.v2.json.corrupt-");
}

#[test]
fn corrupt_json_is_quarantined() {
    quarantine_case(b"{ not json", ErrorKind::StoreCorrupt);
}

#[test]
fn oversize_file_is_quarantined() {
    let mut big = b"{\"schemaVersion\":1,\"x\":\"".to_vec();
    big.resize(4 * 1024 * 1024 + 1, b'a');
    quarantine_case(&big, ErrorKind::StoreCorrupt);
}

#[test]
fn future_schema_is_quarantined_as_unsupported() {
    // A newer layout is reported as unsupported, not corrupt.
    quarantine_case(
        br#"{"schemaVersion":3,"wheels":{"new":"layout"}}"#,
        ErrorKind::StoreSchemaUnsupported,
    );
}

#[test]
fn validation_failure_is_quarantined() {
    let text = String::from_utf8(sample_store_bytes())
        .unwrap()
        .replace("\"rangeDegrees\": 540", "\"rangeDegrees\": 5000");
    quarantine_case(text.as_bytes(), ErrorKind::StoreCorrupt);
}

#[test]
fn corrupt_primary_with_good_backup_loads_backup_and_keeps_primary() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(store_file(dir.path()), b"garbage").unwrap();
    std::fs::write(
        dir.path().join("profiles.v2.json.bak"),
        sample_store_bytes(),
    )
    .unwrap();
    let h = Harness::new();
    let store = h.open(dir.path());
    assert_eq!(store.wheel_configurations().len(), 2);
    let warning = store.store_warning_detail().unwrap();
    assert_eq!(warning.kind, ErrorKind::StoreCorrupt);
    assert!(warning.message.contains("backup"));
    assert_preserved(dir.path(), b"garbage", "profiles.v2.json.corrupt-");
    // The good backup is untouched by the first save (a plain move creates the primary).
    store
        .ensure_wheel(wheel_id(7), WheelModel::G25, "G25")
        .unwrap();
    assert_eq!(
        std::fs::read(dir.path().join("profiles.v2.json.bak")).unwrap(),
        sample_store_bytes()
    );
    assert_preserved(dir.path(), b"garbage", "profiles.v2.json.corrupt-");
}

#[test]
fn both_corrupt_are_both_quarantined() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(store_file(dir.path()), b"bad primary").unwrap();
    std::fs::write(dir.path().join("profiles.v2.json.bak"), b"bad backup").unwrap();
    let store = Harness::new().open(dir.path());
    assert!(store.wheel_configurations().is_empty());
    assert_eq!(store.store_warning_detail().unwrap().preserved.len(), 2);
    assert_preserved(dir.path(), b"bad primary", "profiles.v2.json.corrupt-");
    assert_preserved(dir.path(), b"bad backup", "profiles.v2.json.bak.corrupt-");
    store
        .ensure_wheel(wheel_id(1), WheelModel::G27, "G27")
        .unwrap();
    assert_preserved(dir.path(), b"bad primary", "profiles.v2.json.corrupt-");
    assert_preserved(dir.path(), b"bad backup", "profiles.v2.json.bak.corrupt-");
}

#[test]
fn missing_primary_falls_back_to_backup_silently_and_new_store_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let empty = Harness::new().open(dir.path());
    assert!(empty.store_warning().is_none());
    assert!(file_names(dir.path()).is_empty(), "opening writes nothing");
    std::fs::write(
        dir.path().join("profiles.v2.json.bak"),
        sample_store_bytes(),
    )
    .unwrap();
    let store = Harness::new().open(dir.path());
    assert!(store.store_warning().is_none());
    assert_eq!(store.wheel_configurations().len(), 2);
}

#[test]
fn unpreservable_corrupt_file_refuses_to_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = store_file(dir.path());
    std::fs::write(&path, b"bad").unwrap();
    // Opened without any sharing: it can be neither read, moved nor copied.
    let _lock = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&path)
        .unwrap();
    let error = ProfileStore::open(dir.path(), Harness::new().options()).unwrap_err();
    assert_eq!(error.code(), ResultCode::StorageError);
    assert!(path.exists());
}

// --------------------------------------------------------- atomic save faults

#[test]
fn replace_failure_leaves_memory_and_disk_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let store = h.open(dir.path());
    let wheel = dfgt(&store, dir.path());
    store
        .upsert_profile(&request(
            wheel,
            "A",
            &exe(dir.path(), "a.exe"),
            WheelTuningSettings::DEFAULT,
        ))
        .unwrap();
    let before_disk = contents(dir.path());
    let before_memory = store.profiles(wheel).unwrap();
    // The primary is open without FILE_SHARE_DELETE, so ReplaceFileW fails.
    let lock = OpenOptions::new()
        .read(true)
        .share_mode(1) // FILE_SHARE_READ only
        .open(store_file(dir.path()))
        .unwrap();
    let error = store
        .upsert_profile(&request(
            wheel,
            "B",
            &exe(dir.path(), "b.exe"),
            WheelTuningSettings::DEFAULT,
        ))
        .unwrap_err();
    assert_eq!(
        (error.code(), error.kind),
        (ResultCode::StorageError, ErrorKind::StoreWriteFailed)
    );
    assert_eq!(store.profiles(wheel).unwrap(), before_memory);
    drop(lock);
    assert_eq!(
        contents(dir.path()),
        before_disk,
        "no temporary left, files unchanged"
    );
    // And the store keeps working afterwards.
    store
        .upsert_profile(&request(
            wheel,
            "B",
            &exe(dir.path(), "b.exe"),
            WheelTuningSettings::DEFAULT,
        ))
        .unwrap();
    assert_eq!(
        h.open(dir.path()).profiles(wheel).unwrap().profiles.len(),
        2
    );
}

#[test]
fn removed_directory_fails_save_without_changing_memory() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("store");
    let h = Harness::new();
    let store = h.open(&dir);
    let wheel = dfgt(&store, &dir);
    let before = store.profiles(wheel).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    // Replace the directory with a file so it cannot be recreated.
    std::fs::write(&dir, b"not a directory").unwrap();
    let error = store
        .set_wheel_default(&SetWheelDefaultRequest {
            wheel_configuration_id: wheel,
            settings: WheelTuningSettings {
                range_degrees: 540,
                ..WheelTuningSettings::DEFAULT
            },
        })
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::StoreWriteFailed);
    assert_eq!(store.profiles(wheel).unwrap(), before);
}

// ----------------------------------------------------------------- validation

fn kinds(store: &ProfileStore, request: &UpsertProfileRequest) -> Vec<(String, ErrorKind)> {
    store
        .validate_profile(request)
        .issues
        .into_iter()
        .map(|i| (i.field, i.kind))
        .collect()
}

#[test]
fn every_validation_kind_is_reported_with_its_field() {
    let dir = tempfile::tempdir().unwrap();
    let store = Harness::new().open(dir.path());
    let wheel = dfgt(&store, dir.path());
    let ok = request(
        wheel,
        "Game",
        r"C:\Games\game.exe",
        WheelTuningSettings::DEFAULT,
    );
    assert!(store.validate_profile(&ok).issues.is_empty());

    let mut r = ok.clone();
    r.name = "   ".into();
    assert_eq!(
        kinds(&store, &r),
        [("name".into(), ErrorKind::NameRequired)]
    );
    r.name = "x".repeat(129);
    assert_eq!(kinds(&store, &r), [("name".into(), ErrorKind::TextTooLong)]);

    let mut r = ok.clone();
    r.executable_path = "".into();
    assert_eq!(
        kinds(&store, &r),
        [("executablePath".into(), ErrorKind::PathRequired)]
    );
    r.executable_path = r"C:\Games\game.bat".into();
    assert_eq!(
        kinds(&store, &r),
        [("executablePath".into(), ErrorKind::PathNotExecutable)]
    );
    r.executable_path = "game.exe".into();
    assert_eq!(
        kinds(&store, &r),
        [("executablePath".into(), ErrorKind::PathNotExecutable)]
    );
    r.executable_path = format!(r"C:\{}.exe", "a".repeat(1100));
    assert_eq!(
        kinds(&store, &r),
        [("executablePath".into(), ErrorKind::PathTooLong)]
    );

    let mut r = ok.clone();
    r.product_name = "p".repeat(257);
    r.publisher = "q".repeat(257);
    assert_eq!(
        kinds(&store, &r),
        [
            ("productName".into(), ErrorKind::TextTooLong),
            ("publisher".into(), ErrorKind::TextTooLong)
        ]
    );

    let mut r = ok.clone();
    r.settings.range_degrees = 10;
    r.settings.master_percent = 101;
    r.settings.soft_stop_percent = -1;
    assert_eq!(
        kinds(&store, &r),
        [
            ("settings.rangeDegrees".into(), ErrorKind::RangeUnsupported),
            (
                "settings.masterPercent".into(),
                ErrorKind::PercentOutOfRange
            ),
            (
                "settings.softStopPercent".into(),
                ErrorKind::PercentOutOfRange
            ),
        ]
    );

    let mut r = ok.clone();
    r.id = Some(uuid::Uuid::from_u128(5));
    assert_eq!(
        kinds(&store, &r),
        [("id".into(), ErrorKind::ProfileNotFound)]
    );

    let mut r = ok.clone();
    r.wheel_configuration_id = wheel_id(42);
    assert_eq!(
        kinds(&store, &r),
        [("wheelConfigurationId".into(), ErrorKind::WheelNotFound)]
    );

    // Upsert fails with the first issue, mapped to a result code and field.
    let mut r = ok.clone();
    r.name = "".into();
    r.settings.spring_percent = 200;
    let error = store.upsert_profile(&r).unwrap_err();
    assert_eq!(
        error,
        StoreError::new(
            ErrorKind::NameRequired,
            Some("name"),
            "A profile name is required."
        )
    );
    assert_eq!(error.code(), ResultCode::InvalidArgument);
    let mut r = ok.clone();
    r.wheel_configuration_id = wheel_id(42);
    assert_eq!(
        store.upsert_profile(&r).unwrap_err().code(),
        ResultCode::NotFound
    );
}

#[test]
fn driving_force_pro_accepts_only_its_discrete_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let store = Harness::new().open(dir.path());
    let wheel = wheel_id(3);
    store
        .ensure_wheel(wheel, WheelModel::DrivingForcePro, "DFP")
        .unwrap();
    for (range, ok) in [(200, true), (900, true), (540, false)] {
        let mut r = request(wheel, "Game", r"C:\g.exe", WheelTuningSettings::DEFAULT);
        r.settings.range_degrees = range;
        assert_eq!(store.validate_profile(&r).issues.is_empty(), ok, "{range}");
    }
}

#[test]
fn duplicate_executable_is_detected_case_insensitively() {
    let dir = tempfile::tempdir().unwrap();
    let store = Harness::new().open(dir.path());
    let wheel = dfgt(&store, dir.path());
    let first = store
        .upsert_profile(&request(
            wheel,
            "One",
            r"C:\Games\Kůň\game.exe",
            WheelTuningSettings::DEFAULT,
        ))
        .unwrap();
    let duplicate = request(
        wheel,
        "Two",
        r"c:/GAMES/KŮŇ/./GAME.EXE",
        WheelTuningSettings::DEFAULT,
    );
    assert_eq!(
        kinds(&store, &duplicate),
        [("executablePath".into(), ErrorKind::DuplicateExecutable)]
    );
    let error = store.upsert_profile(&duplicate).unwrap_err();
    assert_eq!(
        (error.code(), error.kind),
        (ResultCode::Conflict, ErrorKind::DuplicateExecutable)
    );
    // Updating the profile itself with a re-cased path is fine.
    let mut update = duplicate.clone();
    update.id = Some(first.id);
    let updated = store.upsert_profile(&update).unwrap();
    assert_eq!(updated.id, first.id);
    assert_eq!(updated.executable_path, r"c:\GAMES\KŮŇ\GAME.EXE");
    assert_eq!(updated.created_at, first.created_at);
}

#[test]
fn upsert_timestamps_ordering_and_delete() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let store = h.open(dir.path());
    let wheel = dfgt(&store, dir.path());
    let b = store
        .upsert_profile(&request(
            wheel,
            "  beta ",
            r"C:\b.exe",
            WheelTuningSettings::DEFAULT,
        ))
        .unwrap();
    assert_eq!(b.name, "beta");
    assert_eq!(b.created_at, datetime!(2026-11-28 10:15:00 UTC));
    h.clock.set(datetime!(2026-11-28 10:16:00.123456789 UTC));
    store
        .upsert_profile(&request(
            wheel,
            "Alpha",
            r"C:\a.exe",
            WheelTuningSettings::DEFAULT,
        ))
        .unwrap();
    store
        .upsert_profile(&request(
            wheel,
            "GAMMA",
            r"C:\c.exe",
            WheelTuningSettings::DEFAULT,
        ))
        .unwrap();
    let names: Vec<String> = store
        .profiles(wheel)
        .unwrap()
        .profiles
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert_eq!(names, ["Alpha", "beta", "GAMMA"]);
    let alpha = store.resolve_for_executable(wheel, r"C:\A.EXE").unwrap().0;
    // Stored with microsecond precision.
    assert_eq!(alpha.created_at, datetime!(2026-11-28 10:16:00.123456 UTC));

    store
        .mark_used(wheel, alpha.id, datetime!(2026-11-29 08:00:00 UTC))
        .unwrap();
    assert_eq!(
        h.open(dir.path())
            .resolve_for_executable(wheel, r"C:\a.exe")
            .unwrap()
            .0
            .last_used_at,
        Some(datetime!(2026-11-29 08:00:00 UTC))
    );
    store
        .mark_used(
            wheel,
            uuid::Uuid::from_u128(1),
            datetime!(2026-11-29 08:00:00 UTC),
        )
        .unwrap();

    let removed = store
        .delete_profile(&DeleteProfileRequest {
            wheel_configuration_id: wheel,
            profile_id: b.id,
        })
        .unwrap();
    assert_eq!(removed.id, b.id);
    let again = store
        .delete_profile(&DeleteProfileRequest {
            wheel_configuration_id: wheel,
            profile_id: b.id,
        })
        .unwrap_err();
    assert_eq!(
        (again.code(), again.kind),
        (ResultCode::NotFound, ErrorKind::ProfileNotFound)
    );
    assert!(store.resolve_for_executable(wheel, r"C:\b.exe").is_none());
    assert!(
        store.resolve_for_executable(wheel, "a.exe").is_none(),
        "relative paths never match"
    );
}

#[test]
fn set_wheel_default_validates_against_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let store = Harness::new().open(dir.path());
    let wheel = wheel_id(3);
    store
        .ensure_wheel(wheel, WheelModel::DrivingForcePro, "DFP")
        .unwrap();
    let error = store
        .set_wheel_default(&SetWheelDefaultRequest {
            wheel_configuration_id: wheel,
            settings: WheelTuningSettings {
                range_degrees: 540,
                ..WheelTuningSettings::DEFAULT
            },
        })
        .unwrap_err();
    assert_eq!(
        (error.kind, error.field),
        (ErrorKind::RangeUnsupported, Some("settings.rangeDegrees"))
    );
    let set = store
        .set_wheel_default(&SetWheelDefaultRequest {
            wheel_configuration_id: wheel,
            settings: WheelTuningSettings {
                range_degrees: 200,
                ..WheelTuningSettings::DEFAULT
            },
        })
        .unwrap();
    assert_eq!(set.default_settings.range_degrees, 200);
    assert_eq!(store.default_settings(wheel).unwrap().range_degrees, 200);
}

// ------------------------------------------------------------- import/export

fn export_doc(profiles: Vec<(&str, &str)>) -> ProfileExportDocument {
    ProfileExportDocument {
        schema_version: 1,
        model: WheelModel::DrivingForceGT,
        profiles: profiles
            .into_iter()
            .map(
                |(name, path)| logicontrol_protocol::control::ExportedProfile {
                    name: name.into(),
                    executable_path: path.into(),
                    executable_name: logicontrol_store::file_name(path).into(),
                    product_name: String::new(),
                    publisher: String::new(),
                    settings: WheelTuningSettings::DEFAULT,
                },
            )
            .collect(),
    }
}

fn import(
    wheel: ConfigurationId,
    document: ProfileExportDocument,
    conflict: ImportConflictPolicy,
    dry_run: bool,
) -> ImportRequest {
    ImportRequest {
        wheel_configuration_id: wheel,
        document,
        conflict,
        dry_run,
    }
}

#[test]
fn import_dry_run_reports_and_commit_writes() {
    let dir = tempfile::tempdir().unwrap();
    let store = Harness::new().open(dir.path());
    let wheel = dfgt(&store, dir.path());
    let doc = export_doc(vec![("One", r"C:\one.exe"), ("Two", r"C:\two.exe")]);
    let before = std::fs::read(store_file(dir.path())).unwrap();
    let preview = store
        .import_profiles(&import(
            wheel,
            doc.clone(),
            ImportConflictPolicy::Skip,
            true,
        ))
        .unwrap();
    assert_eq!((preview.added, preview.committed), (2, false));
    assert_eq!(std::fs::read(store_file(dir.path())).unwrap(), before);
    assert!(store.profiles(wheel).unwrap().profiles.is_empty());
    let done = store
        .import_profiles(&import(wheel, doc, ImportConflictPolicy::Skip, false))
        .unwrap();
    assert_eq!((done.added, done.committed), (2, true));
    assert_eq!(
        done.entries.iter().map(|e| e.index).collect::<Vec<_>>(),
        [0, 1]
    );
    assert_eq!(
        Harness::new()
            .open(dir.path())
            .profiles(wheel)
            .unwrap()
            .profiles
            .len(),
        2
    );
}

#[test]
fn import_is_all_or_nothing_and_reports_in_document_order() {
    let dir = tempfile::tempdir().unwrap();
    let store = Harness::new().open(dir.path());
    let wheel = dfgt(&store, dir.path());
    let doc = export_doc(vec![
        ("Good", r"C:\good.exe"),
        ("NoPath", ""),
        ("Dup", r"C:\GOOD.EXE"),
        ("", r"C:\noname.exe"),
    ]);
    let summary = store
        .import_profiles(&import(wheel, doc, ImportConflictPolicy::Skip, false))
        .unwrap();
    assert!(!summary.committed);
    assert_eq!((summary.added, summary.rejected), (1, 3));
    let actions: Vec<(ImportAction, Option<ErrorKind>)> = summary
        .entries
        .iter()
        .map(|e| (e.action, e.issue.as_ref().map(|i| i.kind)))
        .collect();
    assert_eq!(
        actions,
        [
            (ImportAction::Add, None),
            (ImportAction::Reject, Some(ErrorKind::PathRequired)),
            (ImportAction::Reject, Some(ErrorKind::DuplicateExecutable)),
            (ImportAction::Reject, Some(ErrorKind::NameRequired)),
        ]
    );
    assert!(store.profiles(wheel).unwrap().profiles.is_empty());
}

#[test]
fn import_skip_versus_replace() {
    let dir = tempfile::tempdir().unwrap();
    let store = Harness::new().open(dir.path());
    let wheel = dfgt(&store, dir.path());
    let existing = store
        .upsert_profile(&request(
            wheel,
            "Old",
            r"C:\game.exe",
            WheelTuningSettings::DEFAULT,
        ))
        .unwrap();
    let mut doc = export_doc(vec![("New", r"c:\GAME.exe"), ("Other", r"C:\other.exe")]);
    doc.profiles[0].settings.master_percent = 10;
    let skip = store
        .import_profiles(&import(
            wheel,
            doc.clone(),
            ImportConflictPolicy::Skip,
            false,
        ))
        .unwrap();
    assert_eq!(
        (skip.added, skip.skipped, skip.replaced, skip.committed),
        (1, 1, 0, true)
    );
    assert_eq!(
        store
            .resolve_for_executable(wheel, r"C:\game.exe")
            .unwrap()
            .0
            .name,
        "Old"
    );

    let replace = store
        .import_profiles(&import(wheel, doc, ImportConflictPolicy::Replace, false))
        .unwrap();
    // "Other" now exists too, so it is replaced as well.
    assert_eq!((replace.added, replace.replaced), (0, 2));
    let (profile, _) = store.resolve_for_executable(wheel, r"C:\game.exe").unwrap();
    assert_eq!(
        (
            profile.id,
            profile.name.as_str(),
            profile.settings.master_percent
        ),
        (existing.id, "New", 10)
    );
    assert_eq!(profile.created_at, existing.created_at);
}

#[test]
fn import_document_level_errors() {
    let dir = tempfile::tempdir().unwrap();
    let store = Harness::new().open(dir.path());
    let wheel = dfgt(&store, dir.path());
    let mut doc = export_doc(vec![("One", r"C:\one.exe")]);
    doc.model = WheelModel::G27;
    let error = store
        .import_profiles(&import(
            wheel,
            doc.clone(),
            ImportConflictPolicy::Skip,
            true,
        ))
        .unwrap_err();
    assert_eq!(
        (error.kind, error.field),
        (ErrorKind::ImportModelMismatch, Some("document.model"))
    );
    doc.model = WheelModel::DrivingForceGT;
    doc.schema_version = 2;
    assert_eq!(
        store
            .import_profiles(&import(
                wheel,
                doc.clone(),
                ImportConflictPolicy::Skip,
                true
            ))
            .unwrap_err()
            .kind,
        ErrorKind::ImportSchemaUnsupported
    );
    doc.schema_version = 1;
    doc.profiles = (0..257)
        .map(|i| doc.profiles[0].clone().tap_name(i))
        .collect();
    assert_eq!(
        store
            .import_profiles(&import(wheel, doc, ImportConflictPolicy::Skip, true))
            .unwrap_err()
            .kind,
        ErrorKind::ImportTooLarge
    );
    assert_eq!(
        store
            .import_profiles(&import(
                wheel_id(9),
                export_doc(vec![]),
                ImportConflictPolicy::Skip,
                true
            ))
            .unwrap_err()
            .kind,
        ErrorKind::WheelNotFound
    );
}

trait TapName {
    fn tap_name(self, i: usize) -> Self;
}

impl TapName for logicontrol_protocol::control::ExportedProfile {
    fn tap_name(mut self, i: usize) -> Self {
        self.name = format!("P{i}");
        self.executable_path = format!(r"C:\p{i}.exe");
        self
    }
}

#[test]
fn import_respects_the_profile_limit() {
    let dir = tempfile::tempdir().unwrap();
    let store = Harness::new().open(dir.path());
    let wheel = dfgt(&store, dir.path());
    let filler = export_doc(vec![("x", r"C:\x.exe")]).profiles[0].clone();
    let mut doc = export_doc(vec![]);
    doc.profiles = (0..255).map(|i| filler.clone().tap_name(i)).collect();
    store
        .import_profiles(&import(wheel, doc, ImportConflictPolicy::Skip, false))
        .unwrap();
    let mut doc = export_doc(vec![]);
    doc.profiles = (1000..1002).map(|i| filler.clone().tap_name(i)).collect();
    let summary = store
        .import_profiles(&import(wheel, doc, ImportConflictPolicy::Skip, false))
        .unwrap();
    assert_eq!(summary.entries[0].action, ImportAction::Add);
    assert_eq!(
        summary.entries[1].issue.as_ref().unwrap().kind,
        ErrorKind::ProfileLimit
    );
    assert!(!summary.committed);
    assert_eq!(store.profiles(wheel).unwrap().profiles.len(), 255);
}

#[test]
fn export_with_and_without_paths_and_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let store = Harness::new().open(dir.path());
    let wheel = dfgt(&store, dir.path());
    let mut r = request(
        wheel,
        "Rally",
        r"C:\Games\Example\rally.exe",
        WheelTuningSettings {
            range_degrees: 540,
            ..WheelTuningSettings::DEFAULT
        },
    );
    r.product_name = "Rally Example".into();
    r.publisher = "Example Studio".into();
    store.upsert_profile(&r).unwrap();
    store
        .upsert_profile(&request(
            wheel,
            "Alpha",
            r"D:\a.exe",
            WheelTuningSettings::DEFAULT,
        ))
        .unwrap();

    let private = store.export_profiles(wheel, false).unwrap();
    assert_eq!(private.model, WheelModel::DrivingForceGT);
    assert_eq!(private.profiles[0].name, "Alpha");
    assert_eq!(private.profiles[1].executable_path, "");
    assert_eq!(private.profiles[1].executable_name, "rally.exe");
    assert_eq!(private.profiles[1].product_name, "Rally Example");
    // Without paths every entry must be relinked: PathRequired.
    let other = tempfile::tempdir().unwrap();
    let target = Harness::new().open(other.path());
    let target_wheel = dfgt(&target, other.path());
    let summary = target
        .import_profiles(&import(
            target_wheel,
            private,
            ImportConflictPolicy::Skip,
            true,
        ))
        .unwrap();
    assert!(
        summary
            .entries
            .iter()
            .all(|e| e.issue.as_ref().unwrap().kind == ErrorKind::PathRequired)
    );

    let full = store.export_profiles(wheel, true).unwrap();
    assert_eq!(
        full.profiles[1].executable_path,
        r"C:\Games\Example\rally.exe"
    );
    // Through JSON, as the UI would save and load the file.
    let json = serde_json::to_string(&full).unwrap();
    let parsed: ProfileExportDocument = serde_json::from_str(&json).unwrap();
    let summary = target
        .import_profiles(&import(
            target_wheel,
            parsed,
            ImportConflictPolicy::Skip,
            false,
        ))
        .unwrap();
    assert_eq!((summary.added, summary.committed), (2, true));
    let a: Vec<_> = store
        .profiles(wheel)
        .unwrap()
        .profiles
        .into_iter()
        .map(|p| {
            (
                p.name,
                p.executable_path,
                p.product_name,
                p.publisher,
                p.settings,
            )
        })
        .collect();
    let b: Vec<_> = target
        .profiles(target_wheel)
        .unwrap()
        .profiles
        .into_iter()
        .map(|p| {
            (
                p.name,
                p.executable_path,
                p.product_name,
                p.publisher,
                p.settings,
            )
        })
        .collect();
    assert_eq!(a, b);
}

// --------------------------------------------------------------------- limits

#[test]
fn profile_limit_at_256() {
    let dir = tempfile::tempdir().unwrap();
    let store = Harness::new().open(dir.path());
    let wheel = dfgt(&store, dir.path());
    for i in 0..256 {
        store
            .upsert_profile(&request(
                wheel,
                &format!("P{i}"),
                &format!(r"C:\p{i}.exe"),
                WheelTuningSettings::DEFAULT,
            ))
            .unwrap();
    }
    let over = request(wheel, "P256", r"C:\p256.exe", WheelTuningSettings::DEFAULT);
    assert_eq!(
        kinds(&store, &over),
        [(String::new(), ErrorKind::ProfileLimit)]
    );
    let error = store.upsert_profile(&over).unwrap_err();
    assert_eq!(
        (error.code(), error.kind, error.field),
        (ResultCode::Conflict, ErrorKind::ProfileLimit, None)
    );
    // A full store still loads.
    assert_eq!(
        Harness::new()
            .open(dir.path())
            .profiles(wheel)
            .unwrap()
            .profiles
            .len(),
        256
    );
}

#[test]
fn wheel_limit_at_64() {
    let dir = tempfile::tempdir().unwrap();
    let store = Harness::new().open(dir.path());
    for i in 0..64u16 {
        store
            .resolve_wheel(WheelModel::G27, i, "G27", &[format!("container:{i}")])
            .unwrap();
    }
    let error = store
        .resolve_wheel(WheelModel::G27, 999, "G27", &["container:new".into()])
        .unwrap_err();
    assert_eq!(
        (error.code(), error.kind),
        (ResultCode::Conflict, ErrorKind::WheelLimit)
    );
    assert_eq!(
        store
            .ensure_wheel(wheel_id(1), WheelModel::G27, "x")
            .unwrap_err()
            .kind,
        ErrorKind::WheelLimit
    );
    assert_eq!(
        Harness::new().open(dir.path()).wheel_configurations().len(),
        64
    );
}

#[test]
fn recent_applications_cap_at_50_newest_first() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let store = h.open(dir.path());
    for i in 0..50 {
        h.clock.advance_secs(1);
        store
            .record_application(&format!(r"C:\app{i}.exe"), &format!("App {i}"), "")
            .unwrap();
    }
    assert_eq!(store.recent_applications().len(), 50);
    h.clock.advance_secs(1);
    store
        .record_application(r"C:\app50.exe", "App 50", "Pub")
        .unwrap();
    let recent = h.open(dir.path()).recent_applications();
    assert_eq!(recent.len(), 50);
    assert_eq!(recent[0].executable_path, r"C:\app50.exe");
    assert!(
        recent.iter().all(|a| a.executable_path != r"C:\app0.exe"),
        "oldest evicted"
    );
    // Re-recording an existing path (any case) updates it in place.
    h.clock.advance_secs(1);
    store
        .record_application(r"c:\APP1.exe", "Renamed", "")
        .unwrap();
    let recent = store.recent_applications();
    assert_eq!(recent.len(), 50);
    assert_eq!(
        (
            recent[0].executable_path.as_str(),
            recent[0].product_name.as_str()
        ),
        (r"C:\app1.exe", "Renamed")
    );
    assert_eq!(
        store
            .record_application("relative.exe", "", "")
            .unwrap_err()
            .kind,
        ErrorKind::PathNotExecutable
    );
}

#[test]
fn names_are_limited_in_characters_with_non_bmp_characters() {
    let dir = tempfile::tempdir().unwrap();
    let store = Harness::new().open(dir.path());
    let wheel = dfgt(&store, dir.path());
    // 127 ASCII + one astral character = 128 characters.
    let at_limit = format!("{}🚗", "a".repeat(127));
    let over = format!("{}🚗", "a".repeat(128));
    assert!(
        store
            .validate_profile(&request(
                wheel,
                &at_limit,
                r"C:\g.exe",
                WheelTuningSettings::DEFAULT
            ))
            .issues
            .is_empty()
    );
    assert_eq!(
        kinds(
            &store,
            &request(wheel, &over, r"C:\g.exe", WheelTuningSettings::DEFAULT)
        ),
        [("name".into(), ErrorKind::TextTooLong)]
    );
    store
        .upsert_profile(&request(
            wheel,
            &at_limit,
            r"C:\g.exe",
            WheelTuningSettings::DEFAULT,
        ))
        .unwrap();
    assert_eq!(
        Harness::new()
            .open(dir.path())
            .profiles(wheel)
            .unwrap()
            .profiles[0]
            .name,
        at_limit
    );
}

// ------------------------------------------------------------ v2 file format

/// The model's JSON form as the protocol crate serialises it.
fn model_json(model: WheelModel) -> serde_json::Value {
    serde_json::to_value(model).unwrap()
}

#[test]
fn golden_file_shape_for_a_small_store() {
    let dir = tempfile::tempdir().unwrap();
    let store = Harness::new().open(dir.path());
    let wheel = store
        .resolve_wheel(
            WheelModel::DrivingForceGT,
            0x1326,
            "Driving Force GT",
            &["container:ABC".into()],
        )
        .unwrap()
        .configuration_id;
    let mut r = request(
        wheel,
        "Rally",
        r"C:\Games\rally.exe",
        WheelTuningSettings::DEFAULT,
    );
    r.product_name = "Rally Game".into();
    r.publisher = "Studio".into();
    store.upsert_profile(&r).unwrap();
    store
        .record_application(r"C:\Games\rally.exe", "Rally Game", "Studio")
        .unwrap();

    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store_file(dir.path())).unwrap()).unwrap();
    let settings = serde_json::json!({
        "rangeDegrees": 900, "masterPercent": 100, "periodicPercent": 100,
        "springPercent": 100, "damperPercent": 100, "frictionPercent": 100,
        "idleAutocenterPercent": 0, "softStopEnabled": true, "softStopPercent": 30
    });
    let expected = serde_json::json!({
        "schemaVersion": 2,
        "wheels": [{
            "configurationId": "10000000-0000-4000-8000-000000000001",
            "model": model_json(WheelModel::DrivingForceGT),
            "versionNumber": 4902,
            "displayName": "Driving Force GT",
            "aliasHashes": [logicontrol_store::hash_alias("container:abc")],
            "defaultSettings": settings,
            "profiles": [{
                "id": "10000000-0000-4000-8000-000000000002",
                "name": "Rally",
                "executablePath": "C:\\Games\\rally.exe",
                "productName": "Rally Game",
                "publisher": "Studio",
                "settings": settings,
                "createdAt": "2026-11-28T10:15:00Z",
                "updatedAt": "2026-11-28T10:15:00Z",
                "lastUsedAt": null
            }]
        }],
        "recentApplications": [{
            "executablePath": "C:\\Games\\rally.exe",
            "productName": "Rally Game",
            "publisher": "Studio",
            "lastSeenAt": "2026-11-28T10:15:00Z"
        }]
    });
    assert_eq!(written, expected);
    let text = std::fs::read_to_string(store_file(dir.path())).unwrap();
    assert!(text.starts_with("{\n  \"schemaVersion\": 2,\n  \"wheels\": ["));
    assert!(!text.contains('\r'));
}

#[test]
fn legacy_v1_file_is_ignored_and_left_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = std::fs::read(fixture("profiles.v1.sample.json")).unwrap();
    let v1 = dir.path().join("profiles.v1.json");
    std::fs::write(&v1, &legacy).unwrap();
    std::fs::write(dir.path().join("profiles.v1.json.bak"), &legacy).unwrap();
    let store = Harness::new().open(dir.path());
    assert!(store.store_warning().is_none());
    assert!(store.wheel_configurations().is_empty());
    dfgt(&store, dir.path());
    store
        .upsert_profile(&request(
            wheel_id(1),
            "A",
            r"C:\a.exe",
            WheelTuningSettings::DEFAULT,
        ))
        .unwrap();
    assert_eq!(std::fs::read(&v1).unwrap(), legacy);
    assert_eq!(
        std::fs::read(dir.path().join("profiles.v1.json.bak")).unwrap(),
        legacy
    );
    assert_eq!(
        file_names(dir.path()),
        [
            "profiles.v1.json",
            "profiles.v1.json.bak",
            "profiles.v2.json",
            "profiles.v2.json.bak"
        ]
    );
}

#[test]
fn file_round_trip_restores_the_same_state() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let store = h.open(dir.path());
    store
        .resolve_wheel(
            WheelModel::G27,
            7,
            "G27",
            &["parent:x".into(), "container:y".into()],
        )
        .unwrap();
    let wheel = dfgt(&store, dir.path());
    let mut r = request(
        wheel,
        "Kůň 🚗",
        r"C:\Hry\Kůň\hra.exe",
        WheelTuningSettings::DEFAULT,
    );
    r.settings.range_degrees = 540;
    r.product_name = "Product \"quoted\" <x>".into();
    let profile = store.upsert_profile(&r).unwrap();
    h.clock.set(datetime!(2026-11-28 10:15:00.123456789 +02:00));
    store
        .mark_used(wheel, profile.id, datetime!(2026-12-01 08:00:00.5 -05:00))
        .unwrap();
    store
        .record_application(r"C:\Hry\Kůň\hra.exe", "P", "Q")
        .unwrap();
    store
        .set_wheel_default(&SetWheelDefaultRequest {
            wheel_configuration_id: wheel,
            settings: WheelTuningSettings {
                master_percent: 55,
                ..WheelTuningSettings::DEFAULT
            },
        })
        .unwrap();

    let reopened = h.open(dir.path());
    assert!(reopened.store_warning().is_none());
    assert_eq!(
        reopened.wheel_configurations(),
        store.wheel_configurations()
    );
    for info in store.wheel_configurations() {
        assert_eq!(
            reopened.profiles(info.configuration_id).unwrap(),
            store.profiles(info.configuration_id).unwrap()
        );
    }
    assert_eq!(reopened.recent_applications(), store.recent_applications());
    // Timestamps keep their offset and microsecond precision.
    assert_eq!(
        reopened.recent_applications()[0].last_seen_at,
        datetime!(2026-11-28 10:15:00.123456 +02:00)
    );
}

fn sample_store_bytes() -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let store = Harness::new().open(dir.path());
    let wheel = dfgt(&store, dir.path());
    store
        .resolve_wheel(
            WheelModel::DrivingForcePro,
            1,
            "Driving Force Pro",
            &["container:p".into()],
        )
        .unwrap();
    store
        .set_wheel_default(&SetWheelDefaultRequest {
            wheel_configuration_id: wheel,
            settings: WheelTuningSettings {
                range_degrees: 540,
                ..WheelTuningSettings::DEFAULT
            },
        })
        .unwrap();
    store
        .upsert_profile(&request(
            wheel,
            "Rally",
            r"C:\Games\rally.exe",
            WheelTuningSettings::DEFAULT,
        ))
        .unwrap();
    store
        .record_application(r"C:\Games\rally.exe", "Rally", "")
        .unwrap();
    std::fs::read(store_file(dir.path())).unwrap()
}

#[test]
fn each_validation_rule_rejects_the_whole_file() {
    let base: serde_json::Value = serde_json::from_slice(&sample_store_bytes()).unwrap();
    type Change = fn(&mut serde_json::Value);
    let cases: Vec<(&str, Change)> = vec![
        ("schemaVersion missing", |v| {
            v.as_object_mut().unwrap().remove("schemaVersion");
        }),
        ("wheels null", |v| v["wheels"] = serde_json::Value::Null),
        ("unknown model", |v| {
            v["wheels"][0]["model"] = serde_json::json!("noSuchWheel")
        }),
        ("nil wheel id", |v| {
            v["wheels"][0]["configurationId"] = "00000000-0000-0000-0000-000000000000".into()
        }),
        ("duplicate wheel id", |v| {
            v["wheels"][1]["configurationId"] = v["wheels"][0]["configurationId"].clone()
        }),
        ("blank display name", |v| {
            v["wheels"][0]["displayName"] = " ".into()
        }),
        ("short alias hash", |v| {
            v["wheels"][1]["aliasHashes"][0] = "abc".into()
        }),
        ("upper-case alias hash", |v| {
            let upper = v["wheels"][1]["aliasHashes"][0]
                .as_str()
                .unwrap()
                .to_uppercase();
            v["wheels"][1]["aliasHashes"][0] = upper.into()
        }),
        ("version out of range", |v| {
            v["wheels"][0]["versionNumber"] = 70000.into()
        }),
        ("unsupported range", |v| {
            v["wheels"][0]["defaultSettings"]["rangeDegrees"] = 5000.into()
        }),
        ("missing settings", |v| {
            v["wheels"][0]["profiles"][0]
                .as_object_mut()
                .unwrap()
                .remove("settings");
        }),
        ("blank name", |v| {
            v["wheels"][0]["profiles"][0]["name"] = "  ".into()
        }),
        ("relative path", |v| {
            v["wheels"][0]["profiles"][0]["executablePath"] = "rally.exe".into()
        }),
        ("non-normalised path", |v| {
            v["wheels"][0]["profiles"][0]["executablePath"] = r"C:\Games\x\..\rally.exe".into()
        }),
        ("duplicate executable", |v| {
            let mut copy = v["wheels"][0]["profiles"][0].clone();
            copy["id"] = "20000000-0000-4000-8000-000000000009".into();
            copy["executablePath"] = r"C:\GAMES\RALLY.EXE".into();
            v["wheels"][0]["profiles"]
                .as_array_mut()
                .unwrap()
                .push(copy);
        }),
        ("duplicate profile id", |v| {
            let mut copy = v["wheels"][0]["profiles"][0].clone();
            copy["executablePath"] = r"C:\Games\other.exe".into();
            v["wheels"][0]["profiles"]
                .as_array_mut()
                .unwrap()
                .push(copy);
        }),
        ("bad timestamp", |v| {
            v["wheels"][0]["profiles"][0]["createdAt"] = "yesterday".into()
        }),
        ("bad recent path", |v| {
            v["recentApplications"][0]["executablePath"] = "x".into()
        }),
    ];
    for (label, change) in cases {
        let mut value = base.clone();
        change(&mut value);
        assert_ne!(value, base, "{label}: change did not apply");
        let content = serde_json::to_vec_pretty(&value).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(store_file(dir.path()), &content).unwrap();
        let store = Harness::new().open(dir.path());
        assert!(store.store_warning().is_some(), "{label} was accepted");
        assert!(store.wheel_configurations().is_empty(), "{label}");
        assert_preserved(dir.path(), &content, "profiles.v2.json.corrupt-");
    }
    // The unchanged sample loads.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(store_file(dir.path()), sample_store_bytes()).unwrap();
    assert!(Harness::new().open(dir.path()).store_warning().is_none());
}

#[test]
fn unknown_properties_are_ignored_and_collections_default_to_empty() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        store_file(dir.path()),
        br#"{"schemaVersion":2,"future":{"x":1}}"#,
    )
    .unwrap();
    let store = Harness::new().open(dir.path());
    assert!(store.store_warning().is_none());
    assert!(store.wheel_configurations().is_empty());
    assert!(store.recent_applications().is_empty());
}

// --------------------------------------------------------------- resolution

#[test]
fn resolve_accumulates_aliases_and_wheels_without_aliases_are_reused() {
    let dir = tempfile::tempdir().unwrap();
    let store = Harness::new().open(dir.path());
    let first = store
        .resolve_wheel(WheelModel::DrivingForceGT, 0x1326, "DFGT", &["a".into()])
        .unwrap();
    assert!(first.created);
    let same = store
        .resolve_wheel(
            WheelModel::DrivingForceGT,
            0x1326,
            "DFGT renamed",
            &["A ".into(), "b".into()],
        )
        .unwrap();
    assert_eq!(
        (same.configuration_id, same.created),
        (first.configuration_id, false)
    );
    assert_eq!(store.wheel_configurations()[0].display_name, "DFGT renamed");
    // Matched through the new alias alone.
    assert_eq!(
        store
            .resolve_wheel(WheelModel::DrivingForceGT, 0x1326, "DFGT", &["b".into()])
            .unwrap()
            .configuration_id,
        first.configuration_id
    );
    // Another revision is another wheel.
    assert!(
        store
            .resolve_wheel(WheelModel::DrivingForceGT, 0x1350, "DFGT", &["a".into()])
            .unwrap()
            .created
    );
    // A wheel without usable aliases reuses its alias-less configuration.
    let none = store
        .resolve_wheel(WheelModel::G25, 1, "G25", &["  ".into()])
        .unwrap();
    assert!(none.created);
    let again = store.resolve_wheel(WheelModel::G25, 1, "G25", &[]).unwrap();
    assert_eq!(
        (again.configuration_id, again.created),
        (none.configuration_id, false)
    );
    assert_eq!(again.identity_status, WheelIdentityStatus::Confirmed);
    assert_eq!(store.wheel_configurations().len(), 3);
    assert_eq!(
        store
            .resolve_wheel(WheelModel::G25, 2, "", &[])
            .unwrap_err()
            .kind,
        ErrorKind::NameRequired
    );
}

// ---------------------------------------------------------------- concurrency

#[test]
fn concurrent_upserts_and_reads_do_not_deadlock() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let store = Arc::new(h.open(dir.path()));
    let wheel = dfgt(&store, dir.path());
    let threads: Vec<_> = (0..6)
        .map(|t| {
            let store = Arc::clone(&store);
            std::thread::spawn(move || {
                for i in 0..15 {
                    if t % 2 == 0 {
                        store
                            .upsert_profile(&request(
                                wheel,
                                &format!("T{t}-{i}"),
                                &format!(r"C:\t{t}\g{i}.exe"),
                                WheelTuningSettings::DEFAULT,
                            ))
                            .unwrap();
                        store
                            .record_application(&format!(r"C:\t{t}\g{i}.exe"), "x", "y")
                            .unwrap();
                    } else {
                        let _ = store.profiles(wheel).unwrap();
                        let _ = store.resolve_for_executable(wheel, r"C:\t0\g0.exe");
                        let _ = store.recent_applications();
                        let _ = store.wheel_configurations();
                    }
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(store.profiles(wheel).unwrap().profiles.len(), 45);
    let reopened = h.open(dir.path());
    assert!(reopened.store_warning().is_none());
    assert_eq!(reopened.profiles(wheel).unwrap().profiles.len(), 45);
}

#[test]
fn store_is_send_and_sync() {
    fn check<T: Send + Sync>() {}
    check::<ProfileStore>();
    check::<logicontrol_store::DiagnosticBuffer>();
}

#[test]
fn version_info_never_fails() {
    use logicontrol_store::{VersionInfoSource, Win32VersionInfo};
    let missing = Win32VersionInfo.lookup(r"C:\definitely\not\here.exe");
    assert_eq!(missing, logicontrol_store::VersionInfo::default());
    let _ = Win32VersionInfo.lookup("bad\0path");
    // The test binary has no version resource.
    let own = Win32VersionInfo.lookup(&std::env::current_exe().unwrap().to_string_lossy());
    assert_eq!(own.product_name, "");
    // Every Windows installation ships kernel32.dll with a Microsoft resource.
    let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let kernel = Win32VersionInfo.lookup(&format!(r"{system}\System32\kernel32.dll"));
    assert!(kernel.company_name.contains("Microsoft"), "{kernel:?}");
    assert!(!kernel.product_name.is_empty());
}
