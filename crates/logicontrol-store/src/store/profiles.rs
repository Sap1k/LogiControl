// SPDX-License-Identifier: GPL-3.0-or-later

//! Game profiles: validation, create/update/delete and lookup by executable.

use super::{
    Commit, ProfileStore, find_wheel, find_wheel_mut, issue, to_profile_info, to_profile_set,
    wheel_not_found,
};
use crate::StoreError;
use crate::document::{Document, MAX_PROFILES_PER_WHEEL, to_stored_precision};
use crate::fields::{ExecutablePath, ProfileFields, field};
use logicontrol_common::ConfigurationId;
use logicontrol_protocol::control::{
    DeleteProfileRequest, GameProfileInfo, UpsertProfileRequest, ValidationIssue, ValidationReport,
    WheelProfileSet,
};
use logicontrol_protocol::ipc::ErrorKind;
use logicontrol_protocol::model::RuntimeSettings;
use time::OffsetDateTime;
use uuid::Uuid;

/// `Some(nil)` is treated like `None`.
fn requested_id(request: &UpsertProfileRequest) -> Option<Uuid> {
    request.id.filter(|id| !id.is_nil())
}

impl ProfileStore {
    /// The wheel's default tuning and its profiles sorted by name
    /// (case-insensitive, by lowercase). `WheelNotFound` for an unknown wheel.
    pub fn profiles(&self, wheel: ConfigurationId) -> Result<WheelProfileSet, StoreError> {
        let document = self.snapshot();
        find_wheel(&document, wheel)
            .map(to_profile_set)
            .ok_or_else(wheel_not_found)
    }

    fn validate_against(
        document: &Document,
        request: &UpsertProfileRequest,
    ) -> (Vec<StoreError>, Option<ProfileFields>) {
        let mut issues = Vec::new();
        let wheel = find_wheel(document, request.wheel_configuration_id);
        if wheel.is_none() {
            issues.push(issue(
                field::WHEEL,
                ErrorKind::WheelNotFound,
                "The wheel configuration does not exist.",
            ));
        }
        let checked = ProfileFields::check(
            wheel.map(|w| w.model),
            &request.name,
            &request.executable_path,
            &request.product_name,
            &request.publisher,
            &request.settings,
            &mut issues,
        );
        let Some(wheel) = wheel else {
            return (issues, None);
        };
        let id = requested_id(request);
        if let Some(id) = id
            && !wheel.profiles.iter().any(|p| p.id == id)
        {
            issues.push(issue(
                field::ID,
                ErrorKind::ProfileNotFound,
                "The profile does not exist.",
            ));
        }
        if let Some(checked) = &checked {
            let duplicate = wheel
                .profiles
                .iter()
                .any(|p| Some(p.id) != id && checked.executable_path.names(&p.executable_path));
            if duplicate {
                issues.push(issue(
                    field::EXECUTABLE_PATH,
                    ErrorKind::DuplicateExecutable,
                    "A profile already exists for this executable.",
                ));
            }
        }
        if id.is_none() && wheel.profiles.len() >= MAX_PROFILES_PER_WHEEL {
            issues.push(issue(
                "",
                ErrorKind::ProfileLimit,
                "The wheel profile limit has been reached.",
            ));
        }
        if issues.is_empty() {
            (issues, checked)
        } else {
            (issues, None)
        }
    }

    /// Runs exactly the checks [`ProfileStore::upsert_profile`] runs and
    /// reports every problem, each with its camelCase field path and kind.
    /// An empty report means the request would be saved.
    pub fn validate_profile(&self, request: &UpsertProfileRequest) -> ValidationReport {
        ValidationReport {
            issues: Self::validate_against(&self.snapshot(), request)
                .0
                .into_iter()
                .map(ValidationIssue::from)
                .collect(),
        }
    }

    /// Creates (`id: None`) or updates (`id: Some`) a profile and saves the
    /// store. Fails with the first issue [`ProfileStore::validate_profile`]
    /// would report, or with `StoreWriteFailed`.
    pub fn upsert_profile(
        &self,
        request: &UpsertProfileRequest,
    ) -> Result<GameProfileInfo, StoreError> {
        let now = self.now();
        self.mutate(|document| {
            let (issues, checked) = Self::validate_against(document, request);
            let checked = match (issues.into_iter().next(), checked) {
                (Some(first), _) => return Err(first),
                (None, Some(checked)) => checked,
                (None, None) => return Err(StoreError::internal("validation produced no result")),
            };
            let wheel = find_wheel_mut(document, request.wheel_configuration_id)
                .ok_or_else(wheel_not_found)?;
            let existing =
                requested_id(request).and_then(|id| wheel.profiles.iter().position(|p| p.id == id));
            let profile = match existing {
                Some(index) => {
                    let profile = &mut wheel.profiles[index];
                    checked.apply(profile, request.settings, now);
                    profile
                }
                None => {
                    let record =
                        checked.into_record(self.options.ids.new_id(), request.settings, now);
                    wheel.profiles.push(record);
                    let last = wheel.profiles.len() - 1;
                    &mut wheel.profiles[last]
                }
            };
            Ok((
                to_profile_info(wheel.configuration_id, profile),
                Commit::Save,
            ))
        })
    }

    /// Deletes a profile and saves. Returns the removed profile.
    pub fn delete_profile(
        &self,
        request: &DeleteProfileRequest,
    ) -> Result<GameProfileInfo, StoreError> {
        self.mutate(|document| {
            let wheel = find_wheel_mut(document, request.wheel_configuration_id)
                .ok_or_else(wheel_not_found)?;
            let index = wheel
                .profiles
                .iter()
                .position(|p| p.id == request.profile_id)
                .ok_or_else(|| {
                    StoreError::new(
                        ErrorKind::ProfileNotFound,
                        Some(field::PROFILE_ID),
                        "The profile does not exist.",
                    )
                })?;
            let removed = wheel.profiles.remove(index);
            Ok((
                to_profile_info(wheel.configuration_id, &removed),
                Commit::Save,
            ))
        })
    }

    /// The profile for `executable_path` on `wheel` and its runtime gains.
    /// `None` for an unknown wheel, no matching profile, or a path that is not
    /// a fully qualified `.exe` path. Matching is case-insensitive on
    /// the normalised path. Does not mark the profile used.
    pub fn resolve_for_executable(
        &self,
        wheel: ConfigurationId,
        executable_path: &str,
    ) -> Option<(GameProfileInfo, RuntimeSettings)> {
        let path = ExecutablePath::new(executable_path).ok()?;
        let document = self.snapshot();
        let wheel = find_wheel(&document, wheel)?;
        let profile = wheel
            .profiles
            .iter()
            .find(|p| path.names(&p.executable_path))?;
        let settings = profile.settings.to_runtime_settings()?;
        Some((to_profile_info(wheel.configuration_id, profile), settings))
    }

    /// Sets the profile's `lastUsedAt` to `when` (100 ns precision) and saves.
    /// An unknown wheel or profile is ignored.
    pub fn mark_used(
        &self,
        wheel: ConfigurationId,
        profile: Uuid,
        when: OffsetDateTime,
    ) -> Result<(), StoreError> {
        let when = to_stored_precision(when);
        self.mutate(|document| {
            let Some(record) = find_wheel_mut(document, wheel)
                .and_then(|w| w.profiles.iter_mut().find(|p| p.id == profile))
            else {
                return Ok(((), Commit::None));
            };
            record.last_used_at = Some(when);
            Ok(((), Commit::Save))
        })
    }
}
