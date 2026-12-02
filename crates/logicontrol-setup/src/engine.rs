// SPDX-License-Identifier: GPL-3.0-or-later

//! `register` and `unregister` as pure logic over [`Registry`] and [`StateDir`].

use crate::plan::{self, Plan};
use crate::registry::{self, KeyTree, Registry, RegistryError};
use crate::state::{
    self, BACKUP_FORMAT, Backup, BackupRef, FORMAT_VERSION, MANIFEST_FORMAT, Manifest,
    ManifestState, OwnedValue, PriorKey, PriorTree, PriorValue, StateDir, StateError,
};
use crate::value::{KeyLocation, RegValue, View};
use logicontrol_protocol::provider_registry as pr;
use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;

/// Something already in the registry that `register` would overwrite and that
/// is not recorded in this tool's manifest. Displays as one sentence without
/// a final period.
#[derive(Clone, Eq, PartialEq, Debug, thiserror::Error)]
pub enum Conflict {
    /// The provider CLSID's `InprocServer32` already names a DLL this tool did
    /// not register (typically the C++ provider registered by the old
    /// development script).
    #[error(
        "{key} names the DLL {current}, which logicontrol-setup did not register{}",
        if *.stale { " and which no longer exists" } else { "" }
    )]
    ComServer {
        /// Registry view.
        view: View,
        /// The `InprocServer32` key.
        key: KeyLocation,
        /// Its current default value.
        current: String,
        /// The DLL it names no longer exists: replaced without the flag.
        stale: bool,
    },
    /// LogiControl's CLSID is already set for a product, but not by this tool
    /// (typically by the old development script `Register-Development.ps1`).
    #[error(
        "{key} already names LogiControl's provider {}, but logicontrol-setup has no record of writing it",
        pr::PROVIDER_CLSID_STRING
    )]
    UnmanagedLogiControl {
        /// The `OEMForceFeedback` key.
        key: KeyLocation,
        /// No live DLL is registered for the CLSID other than this tool's
        /// own: replaced without the flag.
        stale: bool,
    },
    /// Another provider is registered for a product.
    #[error("{key} names another force-feedback provider (CLSID {clsid})")]
    OtherProvider {
        /// The `OEMForceFeedback` key.
        key: KeyLocation,
        /// Its `CLSID` value.
        clsid: String,
    },
    /// The `Effects` key lists effects LogiControl does not register; they
    /// would be removed.
    #[error("{key} lists effects LogiControl does not provide: {}", .subkeys.join(", "))]
    ForeignEffects {
        /// The `Effects` key.
        key: KeyLocation,
        /// The unknown subkeys.
        subkeys: Vec<String>,
    },
}

impl Conflict {
    /// Whether this is LogiControl's own CLSID registered without this tool's
    /// record, as the old development script `Register-Development.ps1` leaves it.
    pub fn is_legacy_logicontrol(&self) -> bool {
        matches!(
            self,
            Self::ComServer { .. } | Self::UnmanagedLogiControl { .. }
        )
    }

    /// Whether this is a stale LogiControl registration that `register`
    /// replaces without `--replace-existing-provider`.
    pub fn is_stale(&self) -> bool {
        matches!(
            self,
            Self::ComServer { stale: true, .. } | Self::UnmanagedLogiControl { stale: true, .. }
        )
    }
}

/// Why `register` stopped.
///
/// The `From` conversions are for the steps before the first registry write:
/// a [`StateError`] there is [`RegisterError::State`] and a [`RegistryError`]
/// is a read, [`RegisterError::Read`].
#[derive(Debug, thiserror::Error)]
pub enum RegisterError {
    /// The state directory could not be read or written; nothing was written
    /// to the registry.
    #[error("the installation record could not be used: {0}")]
    State(#[from] StateError),
    /// Reading the registry failed; nothing was written.
    #[error("the registry could not be read: {0}")]
    Read(#[from] RegistryError),
    /// Existing entries belong to someone else; nothing was written.
    #[error("{} existing entries belong to a registration this tool did not make", .0.len())]
    Conflict(Vec<Conflict>),
    /// A write failed and every write of this run was undone.
    #[error("{cause}; every write of the run was undone")]
    RolledBack {
        /// The failed write.
        #[source]
        cause: RegistryError,
    },
    /// A write failed and undoing this run's writes failed too.
    #[error("{}; undoing the run's writes failed too", .0.cause)]
    RollbackFailed(Box<RollbackFailure>),
    /// Every registry write succeeded but the manifest could not be marked
    /// complete. The pending manifest already lists every write.
    #[error("the installation record could not be completed: {0}")]
    Finalise(#[source] StateError),
}

/// Details of [`RegisterError::RollbackFailed`].
#[derive(Debug)]
pub struct RollbackFailure {
    /// The failed write.
    pub cause: RegistryError,
    /// The undo steps that failed.
    pub rollback_errors: Vec<RegistryError>,
    /// The (pending) manifest, which lists everything this run intended.
    pub manifest: PathBuf,
    /// The backup of the prior state.
    pub backup: PathBuf,
}

/// What `register` did.
#[derive(Clone, Debug, Default)]
pub struct RegisterReport {
    /// Values written (those already holding the planned data are skipped).
    pub written: Vec<(KeyLocation, String, RegValue)>,
    /// Values that already held the planned data.
    pub unchanged: usize,
    /// Keys created.
    pub created_keys: Vec<KeyLocation>,
    /// Another provider's subtrees removed (backed up first).
    pub removed_subtrees: Vec<KeyLocation>,
    /// Conflicts overridden by `--replace-existing-provider`.
    pub replaced: Vec<Conflict>,
    /// The manifest.
    pub manifest: PathBuf,
    /// The backup.
    pub backup: PathBuf,
    /// An earlier registration by this tool was updated.
    pub updated_existing: bool,
}

/// Options for [`register`].
#[derive(Copy, Clone)]
pub struct RegisterOptions<'a> {
    /// Back up and replace entries that belong to a live provider someone
    /// else registered (`--replace-existing-provider`).
    pub replace_existing_provider: bool,
    /// Whether a DLL path exists on disk. A registration of LogiControl's
    /// CLSID whose DLL is gone is stale and is replaced without the flag.
    pub dll_exists: &'a dyn Fn(&str) -> bool,
}

impl fmt::Debug for RegisterOptions<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisterOptions")
            .field("replace_existing_provider", &self.replace_existing_provider)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
enum Operation {
    CreateKey(KeyLocation),
    SetValue {
        key: KeyLocation,
        name: String,
        value: RegValue,
        before: Option<RegValue>,
    },
    DeleteTree {
        key: KeyLocation,
        tree: KeyTree,
    },
}

fn apply(registry: &mut dyn Registry, operation: &Operation) -> Result<(), RegistryError> {
    match operation {
        Operation::CreateKey(key) => registry.create_key(key),
        Operation::SetValue {
            key, name, value, ..
        } => registry.set_value(key, name, value),
        Operation::DeleteTree { key, .. } => registry::delete_tree(registry, key),
    }
}

fn undo(registry: &mut dyn Registry, operation: &Operation) -> Result<(), RegistryError> {
    match operation {
        Operation::CreateKey(key) => registry.delete_key(key),
        Operation::SetValue {
            key, name, before, ..
        } => match before {
            Some(value) => registry.set_value(key, name, value),
            None => registry.delete_value(key, name),
        },
        Operation::DeleteTree { key, tree } => {
            // A partial delete may have left part of the tree; finish removing
            // it so the restore starts from an absent key.
            if registry.key_exists(key)? {
                registry::delete_tree(registry, key)?;
            }
            registry::write_tree(registry, key, tree)
        }
    }
}

/// Loads the manifest and its backup and validates both against the plan.
fn load_owned_state(state: &StateDir) -> Result<Option<(Manifest, Backup)>, StateError> {
    let Some(manifest) = state.load_manifest()? else {
        return Ok(None);
    };
    let backup = state.load_backup(&manifest)?;
    state::validate(state, &manifest, &backup)?;
    Ok(Some((manifest, backup)))
}

fn is_planned_effect(name: &str) -> bool {
    pr::EFFECT_REGISTRATIONS
        .iter()
        .any(|e| e.guid_string.eq_ignore_ascii_case(name))
}

/// What [`find_conflicts`] found.
struct Conflicts {
    /// Every conflict, stale ones included.
    conflicts: Vec<Conflict>,
    /// Each effect subkey LogiControl does not provide, with its contents.
    extras: Vec<(KeyLocation, KeyTree)>,
}

/// The entries `plan` would overwrite that `manifest` does not own, and a
/// snapshot of every effect subkey LogiControl does not provide (which only
/// `--replace-existing-provider` lets `register` remove). Reads only.
fn find_conflicts(
    registry: &dyn Registry,
    plan: &Plan,
    manifest: Option<&Manifest>,
    dll_exists: &dyn Fn(&str) -> bool,
) -> Result<Conflicts, RegistryError> {
    let owned = |key: &KeyLocation, name: &str, current: &RegValue| {
        manifest.is_some_and(|manifest| {
            manifest
                .owned(key, name)
                .is_some_and(|o| &o.value == current)
        })
    };
    let mut conflicts = Vec::new();
    for (view, key, _) in plan.com_servers() {
        if let Some(current) = registry.read_value(&key, plan::DEFAULT)?
            && !owned(&key, plan::DEFAULT, &current)
        {
            let path = current.display_data();
            conflicts.push(Conflict::ComServer {
                view,
                stale: !dll_exists(&path),
                key,
                current: path,
            });
        }
    }
    // An unmanaged OEM entry naming our CLSID only matters if that CLSID
    // still resolves to a live DLL this tool did not register.
    let live_foreign_server = conflicts
        .iter()
        .any(|c| matches!(c, Conflict::ComServer { stale: false, .. }));
    let ours = RegValue::string(pr::PROVIDER_CLSID_STRING);
    for (hive, product) in plan::oem_targets() {
        let key = plan::force_feedback_key(hive, product);
        if let Some(current) = registry.read_value(&key, plan::CLSID)?
            && !owned(&key, plan::CLSID, &current)
        {
            conflicts.push(if current == ours {
                Conflict::UnmanagedLogiControl {
                    key,
                    stale: !live_foreign_server,
                }
            } else {
                Conflict::OtherProvider {
                    key,
                    clsid: current.display_data(),
                }
            });
        }
    }
    let mut extras = Vec::new();
    for effects in plan.effects_keys() {
        let foreign: Vec<String> = registry
            .subkeys(&effects)?
            .into_iter()
            .filter(|name| !is_planned_effect(name))
            .collect();
        if !foreign.is_empty() {
            for name in &foreign {
                let key = effects.child(name);
                let tree = registry::snapshot_tree(registry, &key)?.unwrap_or_default();
                extras.push((key, tree));
            }
            conflicts.push(Conflict::ForeignEffects {
                key: effects,
                subkeys: foreign,
            });
        }
    }
    Ok(Conflicts { conflicts, extras })
}

/// Applies `operations` in order. If one fails, it and every earlier one are
/// undone in reverse order; the error is the failure and the undo steps that
/// failed.
fn apply_all(
    registry: &mut dyn Registry,
    operations: &[Operation],
) -> Result<(), (RegistryError, Vec<RegistryError>)> {
    for (index, operation) in operations.iter().enumerate() {
        if let Err(cause) = apply(registry, operation) {
            let rollback_errors: Vec<RegistryError> = operations[..=index]
                .iter()
                .rev()
                .filter_map(|done| undo(registry, done).err())
                .collect();
            return Err((cause, rollback_errors));
        }
    }
    Ok(())
}

/// Registers `plan`: conflict check, backup, writes in plan order, manifest.
///
/// Nothing is written to the registry before the backup and a pending
/// manifest are on disk. If a write fails, every write of this run is undone
/// in reverse order and the previous manifest is put back.
pub fn register(
    registry: &mut dyn Registry,
    state: &StateDir,
    plan: &Plan,
    options: RegisterOptions<'_>,
) -> Result<RegisterReport, RegisterError> {
    let existing = load_owned_state(state)?;
    let Conflicts { conflicts, extras } = find_conflicts(
        registry,
        plan,
        existing.as_ref().map(|(manifest, _)| manifest),
        options.dll_exists,
    )?;
    if conflicts.iter().any(|c| !c.is_stale()) && !options.replace_existing_provider {
        return Err(RegisterError::Conflict(conflicts));
    }

    // Snapshot and operations, in plan order.
    let mut operations = Vec::new();
    let mut created = BTreeSet::new();
    let mut prior_values = Vec::new();
    let mut prior_keys = Vec::new();
    let mut owned_values = Vec::new();
    let mut report = RegisterReport {
        replaced: conflicts,
        updated_existing: existing.is_some(),
        ..RegisterReport::default()
    };
    for key in plan.creatable_keys() {
        prior_keys.push(PriorKey {
            existed: registry.key_exists(&key)?,
            key,
        });
    }
    let existed = |key: &KeyLocation| {
        prior_keys
            .iter()
            .any(|p| p.existed && p.key.identity() == key.identity())
    };
    for planned in &plan.keys {
        for ancestor in planned.key.lineage() {
            if !existed(&ancestor) && created.insert(ancestor.identity()) {
                operations.push(Operation::CreateKey(ancestor));
            }
        }
        if planned.section == plan::Section::OemForceFeedback
            && planned.key.leaf().eq_ignore_ascii_case(plan::EFFECTS)
        {
            for (key, tree) in &extras {
                if key.parent().map(|p| p.identity()) == Some(planned.key.identity()) {
                    operations.push(Operation::DeleteTree {
                        key: key.clone(),
                        tree: tree.clone(),
                    });
                }
            }
        }
        for value in &planned.values {
            let current = registry.read_value(&planned.key, value.name)?;
            let prior = match (&current, &existing) {
                (Some(current), Some((manifest, backup)))
                    if manifest
                        .owned(&planned.key, value.name)
                        .is_some_and(|o| &o.value == current) =>
                {
                    backup
                        .prior(&planned.key, value.name)
                        .and_then(|p| p.prior.clone())
                }
                _ => current.clone(),
            };
            prior_values.push(PriorValue {
                key: planned.key.clone(),
                name: value.name.to_owned(),
                prior,
            });
            owned_values.push(OwnedValue {
                key: planned.key.clone(),
                name: value.name.to_owned(),
                value: value.value.clone(),
            });
            if current.as_ref() == Some(&value.value) {
                report.unchanged += 1;
            } else {
                operations.push(Operation::SetValue {
                    key: planned.key.clone(),
                    name: value.name.to_owned(),
                    value: value.value.clone(),
                    before: current,
                });
            }
        }
    }

    // Keys this tool owns after the run: those it creates now, plus those an
    // earlier run created that still exist.
    let created_keys: Vec<KeyLocation> = plan
        .creatable_keys()
        .into_iter()
        .filter(|key| {
            created.contains(&key.identity())
                || (existed(key)
                    && existing
                        .as_ref()
                        .is_some_and(|(manifest, _)| manifest.created(key)))
        })
        .collect();
    let mut removed_subtrees = Vec::new();
    let mut prior_trees = Vec::new();
    if let Some((manifest, backup)) = &existing {
        for key in &manifest.removed_subtrees {
            if let Some(tree) = backup.tree(key) {
                removed_subtrees.push(key.clone());
                prior_trees.push(PriorTree {
                    key: key.clone(),
                    tree: tree.clone(),
                });
            }
        }
    }
    for (key, tree) in &extras {
        if !removed_subtrees
            .iter()
            .any(|k| k.identity() == key.identity())
        {
            removed_subtrees.push(key.clone());
            prior_trees.push(PriorTree {
                key: key.clone(),
                tree: tree.clone(),
            });
        }
    }

    // Backup first, then a pending manifest, then the registry.
    let backup = Backup {
        format: BACKUP_FORMAT.to_owned(),
        format_version: FORMAT_VERSION,
        created_at: state::now_rfc3339(),
        values: prior_values,
        keys: prior_keys,
        removed_subtrees: prior_trees,
    };
    let backup_ref = state.write_backup(&backup)?;
    let previous_manifest = match state.manifest_bytes() {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = state.remove_backup(&backup_ref);
            return Err(RegisterError::State(error));
        }
    };
    let mut manifest = Manifest {
        format: MANIFEST_FORMAT.to_owned(),
        format_version: FORMAT_VERSION,
        state: ManifestState::Pending,
        tool_version: env!("CARGO_PKG_VERSION").to_owned(),
        registered_at: state::now_rfc3339(),
        clsid: pr::PROVIDER_CLSID_STRING.to_owned(),
        x64_dll: plan.x64_dll.clone(),
        x86_dll: plan.x86_dll.clone(),
        backup: backup_ref.clone(),
        created_keys: created_keys.clone(),
        values: owned_values,
        removed_subtrees: removed_subtrees.clone(),
    };
    if let Err(error) = state.write_manifest(&manifest) {
        let _ = state.remove_backup(&backup_ref);
        return Err(RegisterError::State(error));
    }

    if let Err((cause, rollback_errors)) = apply_all(registry, &operations) {
        if !rollback_errors.is_empty() {
            return Err(RegisterError::RollbackFailed(Box::new(RollbackFailure {
                cause,
                rollback_errors,
                manifest: state.manifest_path(),
                backup: state.backup_path(&backup_ref.file),
            })));
        }
        return Err(restore_previous_manifest(
            state,
            previous_manifest,
            &backup_ref,
            cause,
        ));
    }
    for operation in &operations {
        match operation {
            Operation::CreateKey(key) => report.created_keys.push(key.clone()),
            Operation::SetValue {
                key, name, value, ..
            } => report
                .written
                .push((key.clone(), name.clone(), value.clone())),
            Operation::DeleteTree { key, .. } => report.removed_subtrees.push(key.clone()),
        }
    }

    manifest.state = ManifestState::Complete;
    state
        .write_manifest(&manifest)
        .map_err(RegisterError::Finalise)?;
    report.manifest = state.manifest_path();
    report.backup = state.backup_path(&backup_ref.file);
    Ok(report)
}

fn restore_previous_manifest(
    state: &StateDir,
    previous: Option<Vec<u8>>,
    backup: &BackupRef,
    cause: RegistryError,
) -> RegisterError {
    let restored = match previous {
        Some(bytes) => state.write_manifest_bytes(&bytes),
        None => state.remove_manifest(),
    };
    match restored {
        // The registry is back where it started and the previous manifest is in
        // place, so this run's backup is unreferenced.
        Ok(()) => {
            let _ = state.remove_backup(backup);
            RegisterError::RolledBack { cause }
        }
        Err(error) => RegisterError::State(error),
    }
}

/// What happened to one manifest entry during `unregister`.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum ValueOutcome {
    /// Still as written; the prior value was written back.
    Restored(RegValue),
    /// Still as written; there was no prior value, so it was deleted.
    Removed,
    /// Already absent.
    AlreadyAbsent,
    /// Changed since registration; left alone.
    LeftAlone {
        /// What is there now.
        current: RegValue,
        /// What this tool wrote.
        recorded: RegValue,
    },
}

/// What happened to a key this tool created.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum KeyOutcome {
    /// Empty, deleted.
    Deleted,
    /// Already absent.
    AlreadyAbsent,
    /// Holds values or subkeys this tool did not write; left alone.
    LeftAlone {
        /// Values it still holds.
        values: usize,
        /// Subkeys it still holds.
        subkeys: usize,
    },
}

/// What happened to a subtree removed at registration.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum TreeOutcome {
    /// Recreated from the backup.
    Restored,
    /// Something exists there now; left alone.
    LeftAlone,
}

/// What `unregister` did.
#[derive(Clone, Debug, Default)]
pub struct UnregisterReport {
    /// No manifest and no LogiControl registration: nothing to do.
    pub nothing_registered: bool,
    /// Every manifest value and its outcome.
    pub values: Vec<(KeyLocation, String, ValueOutcome)>,
    /// Every removed subtree and its outcome.
    pub subtrees: Vec<(KeyLocation, TreeOutcome)>,
    /// Every created key and its outcome, children first.
    pub keys: Vec<(KeyLocation, KeyOutcome)>,
    /// The backup the prior state came from (kept on disk).
    pub backup: Option<PathBuf>,
}

impl UnregisterReport {
    /// Entries left alone because someone else changed them.
    pub fn left_alone(&self) -> usize {
        self.values
            .iter()
            .filter(|(_, _, o)| matches!(o, ValueOutcome::LeftAlone { .. }))
            .count()
            + self
                .subtrees
                .iter()
                .filter(|(_, o)| *o == TreeOutcome::LeftAlone)
                .count()
            + self
                .keys
                .iter()
                .filter(|(_, o)| matches!(o, KeyOutcome::LeftAlone { .. }))
                .count()
    }
}

/// Why `unregister` stopped.
///
/// The `From` conversions are for the steps before the first registry change:
/// loading the record ([`UnregisterError::State`]) and looking for an
/// unrecorded registration ([`UnregisterError::Read`]).
#[derive(Debug, thiserror::Error)]
pub enum UnregisterError {
    /// The manifest or backup is missing, corrupt or not trustworthy; nothing
    /// was changed.
    #[error("the installation record could not be trusted: {0}")]
    State(#[from] StateError),
    /// There is no manifest, but LogiControl's CLSID is registered: this tool
    /// does not remove what it has no record of writing. Nothing was changed.
    #[error("{} LogiControl registration entries have no installation record", .0.len())]
    Unmanaged(Vec<KeyLocation>),
    /// Reading the registry failed before anything was changed.
    #[error("the registry could not be read: {0}")]
    Read(#[from] RegistryError),
    /// Some steps failed. The manifest now lists only the unfinished entries,
    /// so running `unregister` again retries them.
    #[error("{} uninstall steps failed", .errors.len())]
    Partial {
        /// The failures.
        errors: Vec<RegistryError>,
        /// What did succeed.
        report: Box<UnregisterReport>,
    },
}

/// Locations where LogiControl's provider is registered right now.
pub fn find_logicontrol_registration(
    registry: &dyn Registry,
) -> Result<Vec<KeyLocation>, RegistryError> {
    let mut found = Vec::new();
    for view in [View::Bits64, View::Bits32] {
        let key = plan::com_class_key(view);
        if registry.key_exists(&key)? {
            found.push(key);
        }
    }
    let ours = RegValue::string(pr::PROVIDER_CLSID_STRING);
    for (hive, product) in plan::oem_targets() {
        let key = plan::force_feedback_key(hive, product);
        if registry.read_value(&key, plan::CLSID)?.as_ref() == Some(&ours) {
            found.push(key);
        }
    }
    Ok(found)
}

/// Removes what the manifest records, where it is unchanged, and restores
/// the prior state from the backup. Never deletes a key it did not create or
/// a key that is not empty.
pub fn unregister(
    registry: &mut dyn Registry,
    state: &StateDir,
) -> Result<UnregisterReport, UnregisterError> {
    let Some((manifest, backup)) = load_owned_state(state)? else {
        let found = find_logicontrol_registration(registry)?;
        if found.is_empty() {
            return Ok(UnregisterReport {
                nothing_registered: true,
                ..UnregisterReport::default()
            });
        }
        return Err(UnregisterError::Unmanaged(found));
    };

    let mut report = UnregisterReport {
        backup: Some(state.backup_path(&manifest.backup.file)),
        ..UnregisterReport::default()
    };
    let mut errors = Vec::new();
    let mut remaining = manifest.clone();
    remaining.values.clear();
    remaining.removed_subtrees.clear();
    remaining.created_keys.clear();

    for owned in manifest.values.iter().rev() {
        let prior = backup
            .prior(&owned.key, &owned.name)
            .and_then(|p| p.prior.clone());
        let step = || -> Result<ValueOutcome, RegistryError> {
            Ok(match registry.read_value(&owned.key, &owned.name)? {
                None => ValueOutcome::AlreadyAbsent,
                Some(current) if current != owned.value => ValueOutcome::LeftAlone {
                    current,
                    recorded: owned.value.clone(),
                },
                Some(_) => match prior {
                    Some(prior) => {
                        registry.set_value(&owned.key, &owned.name, &prior)?;
                        ValueOutcome::Restored(prior)
                    }
                    None => {
                        registry.delete_value(&owned.key, &owned.name)?;
                        ValueOutcome::Removed
                    }
                },
            })
        };
        match step() {
            Ok(outcome) => report
                .values
                .push((owned.key.clone(), owned.name.clone(), outcome)),
            Err(error) => {
                errors.push(error);
                remaining.values.insert(0, owned.clone());
            }
        }
    }

    for key in &manifest.removed_subtrees {
        let Some(tree) = backup.tree(key) else {
            continue;
        };
        let mut step = || -> Result<TreeOutcome, RegistryError> {
            if registry.key_exists(key)? {
                return Ok(TreeOutcome::LeftAlone);
            }
            registry::write_tree(registry, key, tree)?;
            Ok(TreeOutcome::Restored)
        };
        match step() {
            Ok(outcome) => report.subtrees.push((key.clone(), outcome)),
            Err(error) => {
                errors.push(error);
                remaining.removed_subtrees.push(key.clone());
            }
        }
    }

    for key in manifest.created_keys.iter().rev() {
        let mut step = || -> Result<KeyOutcome, RegistryError> {
            if !registry.key_exists(key)? {
                return Ok(KeyOutcome::AlreadyAbsent);
            }
            let values = registry.values(key)?.len();
            let subkeys = registry.subkeys(key)?.len();
            if values > 0 || subkeys > 0 {
                return Ok(KeyOutcome::LeftAlone { values, subkeys });
            }
            registry.delete_key(key)?;
            Ok(KeyOutcome::Deleted)
        };
        match step() {
            Ok(outcome) => {
                // A key kept only because a failed step left our value in it
                // must be retried; keep every kept key until a clean run.
                if matches!(outcome, KeyOutcome::LeftAlone { .. }) {
                    remaining.created_keys.insert(0, key.clone());
                }
                report.keys.push((key.clone(), outcome));
            }
            Err(error) => {
                errors.push(error);
                remaining.created_keys.insert(0, key.clone());
            }
        }
    }

    if errors.is_empty() {
        state.remove_manifest()?;
        Ok(report)
    } else {
        state.write_manifest(&remaining)?;
        Err(UnregisterError::Partial {
            errors,
            report: Box::new(report),
        })
    }
}
