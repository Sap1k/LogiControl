// SPDX-License-Identifier: GPL-3.0-or-later

//! Export and import of a wheel's profiles.

use super::{
    Commit, ProfileStore, find_wheel, find_wheel_mut, issue, sorted_profiles, wheel_not_found,
};
use crate::StoreError;
use crate::document::MAX_PROFILES_PER_WHEEL;
use crate::fields::{ExecutablePath, ProfileFields, field};
use crate::path::file_name;
use logicontrol_common::ConfigurationId;
use logicontrol_protocol::control::{
    ExportedProfile, ImportAction, ImportConflictPolicy, ImportEntry, ImportRequest, ImportSummary,
    ProfileExportDocument,
};
use logicontrol_protocol::ipc::ErrorKind;

impl ProfileStore {
    /// Exports the wheel's profiles in name order. With
    /// `include_paths` false the path is empty and only the file name is kept.
    pub fn export_profiles(
        &self,
        wheel: ConfigurationId,
        include_paths: bool,
    ) -> Result<ProfileExportDocument, StoreError> {
        let document = self.snapshot();
        let wheel = find_wheel(&document, wheel).ok_or_else(wheel_not_found)?;
        Ok(ProfileExportDocument {
            schema_version: ProfileExportDocument::SCHEMA_VERSION,
            model: wheel.model,
            profiles: sorted_profiles(wheel)
                .into_iter()
                .map(|profile| ExportedProfile {
                    name: profile.name.clone(),
                    executable_path: if include_paths {
                        profile.executable_path.clone()
                    } else {
                        String::new()
                    },
                    executable_name: file_name(&profile.executable_path).to_owned(),
                    product_name: profile.product_name.clone(),
                    publisher: profile.publisher.clone(),
                    settings: profile.settings,
                })
                .collect(),
        })
    }

    /// Imports an export document into a wheel (see `docs/ipc-v2.md`).
    ///
    /// Document-level problems fail the whole call: unknown wheel
    /// (`WheelNotFound`), `schemaVersion` other than 1
    /// (`ImportSchemaUnsupported`), a model other than the wheel's
    /// (`ImportModelMismatch`), more than 256 profiles (`ImportTooLarge`).
    /// Otherwise every entry is checked like an upsert, in document order:
    /// invalid fields (an empty path is `PathRequired`), a path already used
    /// by an earlier entry (`DuplicateExecutable`), and the 256-profile limit
    /// (`ProfileLimit`) reject it; an existing profile for the same
    /// executable is skipped or replaced (keeping its ID and creation time)
    /// per `conflict`; anything else is added. With `dry_run`, or when any
    /// entry is rejected, nothing is written and `committed` is false.
    pub fn import_profiles(&self, request: &ImportRequest) -> Result<ImportSummary, StoreError> {
        let now = self.now();
        self.mutate(|document| {
            let wheel = find_wheel_mut(document, request.wheel_configuration_id)
                .ok_or_else(wheel_not_found)?;
            let import = &request.document;
            if import.schema_version != ProfileExportDocument::SCHEMA_VERSION {
                return Err(StoreError::new(
                    ErrorKind::ImportSchemaUnsupported,
                    Some(field::DOCUMENT_SCHEMA_VERSION),
                    format!(
                        "Profile export schema {} is not supported.",
                        import.schema_version
                    ),
                ));
            }
            if import.model != wheel.model {
                return Err(StoreError::new(
                    ErrorKind::ImportModelMismatch,
                    Some(field::DOCUMENT_MODEL),
                    "The profiles were exported for a different wheel model.",
                ));
            }
            if import.profiles.len() > MAX_PROFILES_PER_WHEEL {
                return Err(StoreError::new(
                    ErrorKind::ImportTooLarge,
                    Some(field::DOCUMENT_PROFILES),
                    format!("An import can contain at most {MAX_PROFILES_PER_WHEEL} profiles."),
                ));
            }

            let mut entries = Vec::with_capacity(import.profiles.len());
            // (entry index, checked fields, existing profile index)
            let mut accepted: Vec<(usize, ProfileFields, Option<usize>)> = Vec::new();
            let mut seen_paths: Vec<ExecutablePath> = Vec::new();
            let (mut added, mut replaced, mut skipped, mut rejected) = (0u32, 0u32, 0u32, 0u32);
            for (index, profile) in import.profiles.iter().enumerate() {
                let mut issues = Vec::new();
                let checked = ProfileFields::check(
                    Some(wheel.model),
                    &profile.name,
                    &profile.executable_path,
                    &profile.product_name,
                    &profile.publisher,
                    &profile.settings,
                    &mut issues,
                );
                let reject = |issue: StoreError, path: String| ImportEntry {
                    index: index as u32,
                    name: profile.name.clone(),
                    executable_path: path,
                    action: ImportAction::Reject,
                    issue: Some(issue.into()),
                };
                let Some(checked) = checked else {
                    rejected += 1;
                    let first = issues.into_iter().next().unwrap_or_else(|| {
                        issue("", ErrorKind::Unspecified, "The profile is invalid.")
                    });
                    entries.push(reject(first, profile.executable_path.clone()));
                    continue;
                };
                let path = checked.executable_path.as_str();
                if seen_paths.iter().any(|seen| seen.names(path)) {
                    rejected += 1;
                    entries.push(reject(
                        issue(
                            field::EXECUTABLE_PATH,
                            ErrorKind::DuplicateExecutable,
                            "The import contains another profile for this executable.",
                        ),
                        path.to_owned(),
                    ));
                    continue;
                }
                seen_paths.push(checked.executable_path.clone());
                let existing = wheel
                    .profiles
                    .iter()
                    .position(|p| checked.executable_path.names(&p.executable_path));
                let action = match (existing, request.conflict) {
                    (Some(_), ImportConflictPolicy::Skip) => ImportAction::Skip,
                    (Some(_), ImportConflictPolicy::Replace) => ImportAction::Replace,
                    (None, _)
                        if wheel.profiles.len() + added as usize >= MAX_PROFILES_PER_WHEEL =>
                    {
                        rejected += 1;
                        entries.push(reject(
                            issue(
                                "",
                                ErrorKind::ProfileLimit,
                                "The wheel profile limit has been reached.",
                            ),
                            path.to_owned(),
                        ));
                        continue;
                    }
                    (None, _) => ImportAction::Add,
                };
                match action {
                    ImportAction::Add => added += 1,
                    ImportAction::Replace => replaced += 1,
                    _ => skipped += 1,
                }
                entries.push(ImportEntry {
                    index: index as u32,
                    name: checked.name.as_str().to_owned(),
                    executable_path: path.to_owned(),
                    action,
                    issue: None,
                });
                if action != ImportAction::Skip {
                    accepted.push((index, checked, existing));
                }
            }

            let commit = !request.dry_run && rejected == 0;
            if commit {
                for (index, checked, existing) in accepted {
                    let settings = import.profiles[index].settings;
                    match existing {
                        Some(existing) => {
                            checked.apply(&mut wheel.profiles[existing], settings, now);
                        }
                        None => {
                            let id = self.options.ids.new_id();
                            wheel.profiles.push(checked.into_record(id, settings, now));
                        }
                    }
                }
            }
            let summary = ImportSummary {
                added,
                replaced,
                skipped,
                rejected,
                committed: commit,
                entries,
            };
            let write = if commit && added + replaced > 0 {
                Commit::Save
            } else {
                Commit::None
            };
            Ok((summary, write))
        })
    }
}
