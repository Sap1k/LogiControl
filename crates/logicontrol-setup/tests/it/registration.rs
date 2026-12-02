// SPDX-License-Identifier: GPL-3.0-or-later

//! register / status / unregister on the in-memory registry.

use crate::common::*;
use logicontrol_protocol::provider_registry as pr;
use logicontrol_setup::Plan;
use logicontrol_setup::engine::{
    self, Conflict, KeyOutcome, RegisterError, RegisterOptions, RegisterReport, UnregisterError,
    ValueOutcome,
};
use logicontrol_setup::plan;
use logicontrol_setup::registry::Registry;
use logicontrol_setup::registry::memory::MemoryRegistry;
use logicontrol_setup::state::{ManifestState, StateDir, StateError};
use logicontrol_setup::status::{
    self, ForeignKind, InstallState, Ownership, StatusInputs, StatusReport,
};
use logicontrol_setup::value::{Hive, RegValue, View};

fn options(replace: bool) -> RegisterOptions<'static> {
    RegisterOptions {
        replace_existing_provider: replace,
        dll_exists: &exists_unless_missing,
    }
}

fn register(
    registry: &mut MemoryRegistry,
    state: &StateDir,
    x64: &str,
    x86: &str,
    replace: bool,
) -> Result<RegisterReport, RegisterError> {
    engine::register(registry, state, &Plan::new(x64, x86), options(replace))
}

fn status_of(
    registry: &MemoryRegistry,
    state: &StateDir,
    expected: Option<(&str, &str)>,
) -> StatusReport {
    status::status(
        registry,
        state,
        &StatusInputs {
            check_dll: &fake_check,
            expected_dlls: expected.map(|(a, b)| (a.to_owned(), b.to_owned())),
        },
    )
}

#[test]
fn install_status_uninstall_from_empty_leaves_no_trace() {
    let (_dir, state) = crate::common::state();
    let mut registry = MemoryRegistry::new();
    let start = registry.snapshot();
    assert_eq!(
        status_of(&registry, &state, None).state,
        InstallState::NotInstalled
    );

    let report = register(&mut registry, &state, X64, X86, false).unwrap();
    assert!(report.replaced.is_empty());
    assert_eq!(report.written.len(), Plan::new(X64, X86).values().count());
    // Every ancestor up to the hive root was created, and recorded as ours.
    assert!(
        report
            .created_keys
            .iter()
            .any(|k| k.hive == Hive::CurrentUser && k.path == "SYSTEM")
    );

    let status = status_of(&registry, &state, Some((X64, X86)));
    assert_eq!(
        status.state,
        InstallState::Installed,
        "{:?}",
        status.details
    );
    assert!(status.architectures.iter().all(|a| a.ready));
    assert!(status.wheels.iter().all(|w| w.ready));
    assert_eq!(status.wheels.len(), 4);
    assert_eq!(status.wheels[0].model, "Driving Force GT");
    assert_eq!(status.manifest.state, "complete");

    let report = engine::unregister(&mut registry, &state).unwrap();
    assert_eq!(report.left_alone(), 0);
    assert!(report.keys.iter().all(|(_, o)| *o == KeyOutcome::Deleted));
    assert_eq!(
        registry.snapshot(),
        start,
        "no values and no empty keys left"
    );
    assert_eq!(registry.snapshot().key_count(), 0);
    assert!(!state.manifest_path().exists());
    assert_eq!(
        status_of(&registry, &state, None).state,
        InstallState::NotInstalled
    );

    // Idempotent.
    assert!(
        engine::unregister(&mut registry, &state)
            .unwrap()
            .nothing_registered
    );
}

#[test]
fn neighbours_are_untouched_and_only_created_parents_are_removed() {
    let (_dir, state) = crate::common::state();
    let mut registry = with_neighbours();
    let start = registry.snapshot();
    let report = register(&mut registry, &state, X64, X86, false).unwrap();
    // HKLM OEM and HKCU OEM already existed (neighbours), so they are not ours.
    let oem = hklm(OEM);
    assert!(
        !report
            .created_keys
            .iter()
            .any(|k| k.identity() == oem.identity())
    );
    assert!(
        report
            .created_keys
            .iter()
            .any(|k| k.identity() == plan::oem_root(Hive::CurrentUser, 0xC29A).identity())
    );
    engine::unregister(&mut registry, &state).unwrap();
    assert_eq!(registry.snapshot(), start);
}

#[test]
fn foreign_provider_is_refused_then_replaced_and_restored() {
    let (_dir, state) = crate::common::state();
    let mut registry = with_neighbours();
    let ff = plan::force_feedback_key(Hive::LocalMachine, 0xC29B);
    registry.seed(&ff, "CLSID", RegValue::string(OTHER_CLSID));
    registry.seed(&ff, "Attributes", RegValue::binary(vec![9, 9, 9]));
    registry.seed(
        &ff.child("Effects")
            .child("{DEADBEEF-0000-0000-0000-000000000000}"),
        "",
        RegValue::string("Vendor effect"),
    );
    registry.seed(
        &ff.child("Effects")
            .child("{DEADBEEF-0000-0000-0000-000000000000}")
            .child("Deep"),
        "X",
        RegValue::Raw {
            kind: 4,
            data: vec![1, 0, 0, 0],
        },
    );
    registry.seed(
        &ff.child("Effects")
            .child(pr::EFFECT_REGISTRATIONS[0].guid_string),
        "Attributes",
        RegValue::binary(vec![1]),
    );
    let start = registry.snapshot();

    let status = status_of(&registry, &state, None);
    assert_eq!(status.state, InstallState::ForeignProvider);
    assert!(status.install_needs_confirmation);
    assert!(
        status
            .foreign
            .iter()
            .any(|f| f.kind == ForeignKind::WheelProvider && f.current == OTHER_CLSID)
    );
    assert!(
        status
            .foreign
            .iter()
            .any(|f| f.kind == ForeignKind::UnknownEffects)
    );
    assert!(status.details.iter().any(|d| d.contains("backed up first")));

    let Err(RegisterError::Conflict(conflicts)) = register(&mut registry, &state, X64, X86, false)
    else {
        panic!("expected a conflict");
    };
    assert!(
        conflicts
            .iter()
            .any(|c| matches!(c, Conflict::OtherProvider { clsid, .. } if clsid == OTHER_CLSID))
    );
    assert!(
        conflicts
            .iter()
            .any(|c| matches!(c, Conflict::ForeignEffects { .. }))
    );
    assert_eq!(registry.snapshot(), start, "nothing written");
    assert!(
        state_files(&state).is_empty(),
        "no backup or manifest left behind"
    );

    let report = register(&mut registry, &state, X64, X86, true).unwrap();
    assert_eq!(report.removed_subtrees.len(), 1);
    assert_eq!(
        registry.read_value(&ff, "CLSID").unwrap(),
        Some(RegValue::string(pr::PROVIDER_CLSID_STRING))
    );
    assert!(
        !registry
            .key_exists(
                &ff.child("Effects")
                    .child("{DEADBEEF-0000-0000-0000-000000000000}")
            )
            .unwrap()
    );
    assert_eq!(
        status_of(&registry, &state, None).state,
        InstallState::Installed
    );

    engine::unregister(&mut registry, &state).unwrap();
    assert_eq!(
        registry.snapshot(),
        start,
        "foreign provider restored exactly"
    );
}

#[test]
fn live_legacy_registration_is_refused_stale_one_is_replaced() {
    // Live: the old C++ DLL still exists.
    let (_dir, state) = crate::common::state();
    let mut registry = MemoryRegistry::new();
    seed_legacy(&mut registry, "C:\\repo\\out\\LogiControl.Ffb.dll");
    let start = registry.snapshot();
    let status = status_of(&registry, &state, None);
    assert_eq!(status.state, InstallState::ForeignProvider);
    assert!(
        status
            .architectures
            .iter()
            .all(|a| a.ownership == Ownership::UnmanagedLogicontrol)
    );
    let Err(RegisterError::Conflict(conflicts)) = register(&mut registry, &state, X64, X86, false)
    else {
        panic!("expected a conflict");
    };
    assert!(
        conflicts
            .iter()
            .all(|c| c.is_legacy_logicontrol() && !c.is_stale())
    );
    assert_eq!(registry.snapshot(), start);
    assert!(state_files(&state).is_empty());
    register(&mut registry, &state, X64, X86, true).unwrap();
    engine::unregister(&mut registry, &state).unwrap();
    assert_eq!(registry.snapshot(), start, "legacy registration put back");

    // Stale: its DLL is gone, so install replaces it without the flag.
    let (_dir, state) = crate::common::state();
    let mut registry = MemoryRegistry::new();
    seed_legacy(&mut registry, "C:\\missing\\LogiControl.Ffb.dll");
    let start = registry.snapshot();
    let status = status_of(&registry, &state, None);
    assert_eq!(status.state, InstallState::NeedsRepair);
    assert!(!status.install_needs_confirmation);
    assert!(status.foreign.iter().all(|f| f.stale));
    let report = register(&mut registry, &state, X64, X86, false).unwrap();
    assert!(!report.replaced.is_empty() && report.replaced.iter().all(Conflict::is_stale));
    assert_eq!(
        status_of(&registry, &state, None).state,
        InstallState::Installed
    );
    engine::unregister(&mut registry, &state).unwrap();
    assert_eq!(
        registry.snapshot(),
        start,
        "backed up and restored like any prior state"
    );
}

#[test]
fn third_party_changes_are_left_alone_and_reported() {
    let (_dir, state) = crate::common::state();
    let mut registry = MemoryRegistry::new();
    register(&mut registry, &state, X64, X86, false).unwrap();
    let ff = plan::force_feedback_key(Hive::LocalMachine, 0xC29A);
    registry.seed(&ff, "CLSID", RegValue::string(OTHER_CLSID));
    let vid = plan::oem_root(Hive::CurrentUser, 0xC299);
    registry.seed(&vid, "OEMName", RegValue::string("added later"));

    let status = status_of(&registry, &state, None);
    assert_eq!(status.state, InstallState::ForeignProvider);

    let report = engine::unregister(&mut registry, &state).unwrap();
    assert!(
        report
            .values
            .iter()
            .any(|(k, n, o)| k.identity() == ff.identity()
                && n == "CLSID"
                && matches!(o, ValueOutcome::LeftAlone { .. }))
    );
    assert!(
        report
            .keys
            .iter()
            .any(|(k, o)| k.identity() == vid.identity()
                && matches!(
                    o,
                    KeyOutcome::LeftAlone {
                        values: 1,
                        subkeys: 0
                    }
                ))
    );
    // The CLSID, plus the created keys that still hold it or the new value
    // (and their created parents up to the hive roots).
    assert!(report.left_alone() >= 3);
    let kept: Vec<_> = report
        .keys
        .iter()
        .filter(|(_, o)| matches!(o, KeyOutcome::LeftAlone { .. }))
        .map(|(k, _)| k.clone())
        .collect();
    assert!(kept.iter().any(|k| k.identity() == ff.identity()));
    assert!(
        kept.iter().all(|k| ff.is_within(k) || vid.is_within(k)),
        "{kept:?}"
    );
    assert_eq!(
        registry.read_value(&ff, "CLSID").unwrap(),
        Some(RegValue::string(OTHER_CLSID))
    );
    assert_eq!(
        registry.read_value(&vid, "OEMName").unwrap(),
        Some(RegValue::string("added later"))
    );
    // Everything else of ours is gone.
    assert!(
        !registry
            .key_exists(&plan::com_class_key(View::Bits64))
            .unwrap()
    );
    assert!(
        !registry
            .key_exists(&plan::force_feedback_key(Hive::CurrentUser, 0xC29A))
            .unwrap()
    );
}

fn count_writes() -> usize {
    let (_dir, state) = crate::common::state();
    let mut registry = with_neighbours();
    register(&mut registry, &state, X64, X86, false).unwrap();
    registry.write_count()
}

#[test]
fn every_failing_write_rolls_back_to_the_start() {
    let total = count_writes();
    assert!(total > 200);
    // Every index is checked; threads only spread the (fsync-bound) runs.
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(16));
    std::thread::scope(|scope| {
        for worker in 0..threads {
            scope.spawn(move || {
                for index in (worker..total).step_by(threads) {
                    fail_at(index);
                }
            });
        }
    });
}

fn fail_at(index: usize) {
    {
        let (_dir, state) = crate::common::state();
        let mut registry = with_neighbours();
        let start = registry.snapshot();
        registry.set_fault_hook(Box::new(move |n| {
            if n == index {
                Err(format!("injected failure at write {n}"))
            } else {
                Ok(())
            }
        }));
        match register(&mut registry, &state, X64, X86, false) {
            Err(RegisterError::RolledBack { cause }) => assert!(cause.message.contains("injected")),
            other => panic!("write {index}: expected rollback, got {other:?}"),
        }
        assert_eq!(registry.snapshot(), start, "write {index}");
        assert!(
            state_files(&state).is_empty(),
            "write {index}: no manifest, no backup"
        );
    }
}

#[test]
fn failed_update_rolls_back_to_the_previous_registration() {
    let (_dir, state) = crate::common::state();
    let mut registry = MemoryRegistry::new();
    register(&mut registry, &state, X64, X86, false).unwrap();
    let before = registry.snapshot();
    let manifest = std::fs::read(state.manifest_path()).unwrap();
    let files = state_files(&state);
    let base = registry.write_count();
    registry.set_fault_hook(Box::new(move |n| {
        if n == base {
            Err("injected".into())
        } else {
            Ok(())
        }
    }));
    let new_x64 = "C:\\Moved\\LogiControl.Ffb.x64.dll";
    assert!(matches!(
        register(&mut registry, &state, new_x64, X86, false),
        Err(RegisterError::RolledBack { .. })
    ));
    assert_eq!(registry.snapshot(), before);
    assert_eq!(std::fs::read(state.manifest_path()).unwrap(), manifest);
    assert_eq!(state_files(&state), files);
}

#[test]
fn failing_rollback_is_reported_and_uninstall_recovers() {
    let total = count_writes();
    for index in [1, total / 3, total - 1] {
        let (_dir, state) = crate::common::state();
        let mut registry = with_neighbours();
        let start = registry.snapshot();
        // Fail the chosen write and every later one, so the undo fails too.
        registry.set_fault_hook(Box::new(move |n| {
            if n >= index {
                Err("disk on fire".into())
            } else {
                Ok(())
            }
        }));
        match register(&mut registry, &state, X64, X86, false) {
            Err(RegisterError::RollbackFailed(failure)) => {
                assert!(!failure.rollback_errors.is_empty());
                assert!(failure.manifest.exists() && failure.backup.exists());
            }
            other => panic!("write {index}: expected rollback failure, got {other:?}"),
        }
        let manifest = state.load_manifest().unwrap().unwrap();
        assert_eq!(manifest.state, ManifestState::Pending);
        registry.clear_fault_hook();
        assert_eq!(
            status_of(&registry, &state, None).state,
            InstallState::NeedsRepair
        );
        engine::unregister(&mut registry, &state).unwrap();
        assert_eq!(
            registry.snapshot(),
            start,
            "write {index}: uninstall recovers"
        );
    }
}

#[test]
fn double_install_is_idempotent_and_path_change_updates_only_owned_values() {
    let (_dir, state) = crate::common::state();
    let mut registry = with_neighbours();
    let start = registry.snapshot();
    register(&mut registry, &state, X64, X86, false).unwrap();
    let once = registry.snapshot();
    let again = register(&mut registry, &state, X64, X86, false).unwrap();
    assert!(again.written.is_empty() && again.created_keys.is_empty());
    assert!(again.updated_existing);
    assert_eq!(registry.snapshot(), once);

    let moved = "D:\\New\\LogiControl.Ffb.x64.dll";
    let update = register(&mut registry, &state, moved, X86, false).unwrap();
    assert_eq!(update.written.len(), 1);
    assert_eq!(update.written[0].2, RegValue::string(moved));
    let status = status_of(&registry, &state, Some((moved, X86)));
    assert_eq!(
        status.state,
        InstallState::Installed,
        "{:?}",
        status.details
    );

    engine::unregister(&mut registry, &state).unwrap();
    assert_eq!(
        registry.snapshot(),
        start,
        "priors from the first install were kept"
    );
}

#[test]
fn damaged_or_missing_state_is_refused_without_changes() {
    let edit = |state: &StateDir, from: &str, to: &str| {
        let text = std::fs::read_to_string(state.manifest_path()).unwrap();
        assert!(text.contains(from), "{from}");
        std::fs::write(state.manifest_path(), text.replacen(from, to, 1)).unwrap();
    };
    type Damage = Box<dyn Fn(&StateDir)>;
    let cases: Vec<(&str, Damage)> = vec![
        (
            "claims another DLL value",
            Box::new(move |s: &StateDir| {
                edit(
                    s,
                    &format!("\"data\": \"{}\"", X64.replace('\\', "\\\\")),
                    "\"data\": \"C:\\\\evil.dll\"",
                )
            }),
        ),
        (
            "claims a key outside the plan",
            Box::new(move |s: &StateDir| {
                edit(
                    s,
                    "\"path\": \"SYSTEM\"",
                    "\"path\": \"SOFTWARE\\\\Microsoft\"",
                )
            }),
        ),
        (
            "corrupt JSON",
            Box::new(|s: &StateDir| std::fs::write(s.manifest_path(), b"{ not json").unwrap()),
        ),
        (
            "future version",
            Box::new(move |s: &StateDir| {
                edit(s, "\"format_version\": 1", "\"format_version\": 99")
            }),
        ),
        (
            "backup modified",
            Box::new(|s: &StateDir| {
                let manifest = s.load_manifest().unwrap().unwrap();
                let path = s.backup_path(&manifest.backup.file);
                let mut bytes = std::fs::read(&path).unwrap();
                bytes.push(b' ');
                std::fs::write(path, bytes).unwrap();
            }),
        ),
        (
            "backup missing",
            Box::new(|s: &StateDir| {
                let manifest = s.load_manifest().unwrap().unwrap();
                std::fs::remove_file(s.backup_path(&manifest.backup.file)).unwrap();
            }),
        ),
        (
            "backup path escapes",
            Box::new(move |s: &StateDir| {
                edit(s, "\"file\": \"backup-", "\"file\": \"..\\\\backup-")
            }),
        ),
    ];
    for (name, damage) in cases {
        let (_dir, state) = crate::common::state();
        let mut registry = MemoryRegistry::new();
        register(&mut registry, &state, X64, X86, false).unwrap();
        damage(&state);
        let before = registry.snapshot();
        let error = engine::unregister(&mut registry, &state).unwrap_err();
        assert!(
            matches!(error, UnregisterError::State(_)),
            "{name}: {error:?}"
        );
        assert_eq!(registry.snapshot(), before, "{name}");
        assert!(
            matches!(
                register(&mut registry, &state, X64, X86, false),
                Err(RegisterError::State(_))
            ),
            "{name}"
        );
        assert_eq!(
            status_of(&registry, &state, None).state,
            InstallState::Unknown,
            "{name}"
        );
    }

    // Missing manifest while registered: refuse; nothing removed.
    let (_dir, state) = crate::common::state();
    let mut registry = MemoryRegistry::new();
    register(&mut registry, &state, X64, X86, false).unwrap();
    std::fs::remove_file(state.manifest_path()).unwrap();
    let before = registry.snapshot();
    assert!(matches!(
        engine::unregister(&mut registry, &state),
        Err(UnregisterError::Unmanaged(keys)) if !keys.is_empty()
    ));
    assert_eq!(registry.snapshot(), before);
}

#[test]
fn tampering_messages_are_specific() {
    let (_dir, state) = crate::common::state();
    let mut registry = MemoryRegistry::new();
    register(&mut registry, &state, X64, X86, false).unwrap();
    std::fs::write(state.manifest_path(), b"[]").unwrap();
    let Err(UnregisterError::State(StateError::Corrupt { message, .. })) =
        engine::unregister(&mut registry, &state)
    else {
        panic!("expected corrupt");
    };
    assert!(!message.is_empty());
}

#[test]
fn partial_uninstall_keeps_the_rest_for_a_retry() {
    let (_dir, state) = crate::common::state();
    let mut registry = with_neighbours();
    let start = registry.snapshot();
    register(&mut registry, &state, X64, X86, false).unwrap();
    let base = registry.write_count();
    registry.set_fault_hook(Box::new(move |n| {
        if n == base + 5 {
            Err("injected".into())
        } else {
            Ok(())
        }
    }));
    let Err(UnregisterError::Partial { errors, .. }) = engine::unregister(&mut registry, &state)
    else {
        panic!("expected a partial uninstall");
    };
    assert_eq!(errors.len(), 1);
    let remaining = state.load_manifest().unwrap().unwrap();
    assert_eq!(remaining.values.len(), 1);
    registry.clear_fault_hook();
    engine::unregister(&mut registry, &state).unwrap();
    assert_eq!(registry.snapshot(), start);
}

#[test]
fn status_reports_each_repair_reason() {
    let (_dir, state) = crate::common::state();
    let mut registry = MemoryRegistry::new();
    register(&mut registry, &state, X64, X86, false).unwrap();

    // DLLs next to this executable differ (app folder moved).
    let status = status_of(&registry, &state, Some(("E:\\x64.dll", "E:\\x86.dll")));
    assert_eq!(status.state, InstallState::NeedsRepair);
    assert!(
        status
            .details
            .iter()
            .any(|d| d.contains("moved or updated"))
    );

    // A value changed.
    let axis = plan::oem_root(Hive::CurrentUser, 0xC298)
        .child("Axes")
        .child("0");
    registry.seed(&axis, "FFAttributes", RegValue::binary(vec![0]));
    let status = status_of(&registry, &state, None);
    assert_eq!(status.state, InstallState::NeedsRepair);
    assert!(!status.wheels[3].ready && status.wheels[0].ready);
    assert_eq!(status.wheels[3].hives[1].mismatched_values, 1);

    // The registered DLL disappeared.
    let (_dir, state) = crate::common::state();
    let mut registry = MemoryRegistry::new();
    register(&mut registry, &state, "C:\\missing\\x64.dll", X86, false).unwrap();
    let status = status_of(&registry, &state, None);
    assert_eq!(status.state, InstallState::NeedsRepair);
    assert!(!status.architectures[0].ready && status.architectures[1].ready);
    assert!(status.architectures[0].summary.contains("no longer exists"));
    let json = serde_json::to_value(&status).unwrap();
    assert_eq!(json["state"], "needsRepair");
    assert_eq!(json["architectures"][1]["architecture"], "x86");
    assert_eq!(json["wheels"][0]["productId"], "C29A");
}
