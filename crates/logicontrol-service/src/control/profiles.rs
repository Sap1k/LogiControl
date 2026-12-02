// SPDX-License-Identifier: GPL-3.0-or-later

//! Profile and wheel-default edits: the identity-conflict check that guards
//! them, and applying what an edit changed to the selected wheel.

use crate::failure::Failure;
use crate::service::Service;
use logicontrol_common::{ConfigurationId, Severity};
use logicontrol_protocol::control::{UpsertProfileRequest, ValidationIssue, ValidationReport};
use logicontrol_protocol::ipc::{ErrorKind, ResultCode};
use logicontrol_store::{ProfileStore, StoreError};

fn identity_conflict() -> Failure {
    Failure::new(
        ResultCode::Conflict,
        ErrorKind::IdentityConflict,
        "wheelConfigurationId",
        "this wheel's identity matches more than one saved wheel; resolve the conflict first",
    )
}

/// Whether `wheel`'s identity matches more than one saved wheel, as the store
/// or the device layer sees it.
fn has_identity_conflict(service: &Service, wheel: ConfigurationId) -> bool {
    service
        .store
        .wheel_configuration(wheel)
        .is_some_and(|info| info.has_identity_conflict)
        || service
            .devices
            .snapshot()
            .candidates
            .iter()
            .any(|c| c.configuration_id == wheel && c.has_identity_conflict)
}

/// `ValidateProfile`: the store's report, led by the identity conflict when
/// there is one.
pub(super) fn validate_profile(
    service: &Service,
    request: &UpsertProfileRequest,
) -> ValidationReport {
    let mut report = service.store.validate_profile(request);
    if has_identity_conflict(service, request.wheel_configuration_id) {
        let failure = identity_conflict();
        report.issues.insert(
            0,
            ValidationIssue {
                field: failure.field,
                kind: failure.kind,
                message: failure.message,
            },
        );
    }
    report
}

/// One edit of `wheel`'s saved settings: refused while the wheel's identity
/// is in conflict; otherwise `operation` runs on the store. When `describe`
/// names a change (`None`: nothing was written, as in an import dry run) it
/// is logged and the settings now in effect are applied (see [`reapply`]).
pub(super) fn edit<T>(
    service: &Service,
    wheel: ConfigurationId,
    operation: impl FnOnce(&ProfileStore) -> Result<T, StoreError>,
    describe: impl FnOnce(&T) -> Option<String>,
) -> Result<T, Failure> {
    if has_identity_conflict(service, wheel) {
        return Err(identity_conflict());
    }
    let value = operation(service.store.as_ref())?;
    if let Some(change) = describe(&value) {
        service.log(Severity::Info, "profiles", change);
        reapply(service, wheel);
    }
    Ok(value)
}

/// After a profile or default change on `wheel`: when it is the selected
/// wheel, applies whatever is now in effect (the owner's profile, or the
/// wheel default when there is no owner or no matching profile) through the
/// device layer, which checks range support and remembers it for the wheel.
fn reapply(service: &Service, wheel: ConfigurationId) {
    let snapshot = service.devices.snapshot();
    if snapshot.selected().map(|c| c.configuration_id) != Some(wheel) {
        return;
    }
    let Ok((current, owner)) = service.call(|c, _| {
        (
            c.runtime_settings(),
            c.owner_executable_path().map(str::to_owned),
        )
    }) else {
        return;
    };
    // A game's profile must never become what the wheel is re-attached with,
    // so the device layer is told which kind of change this is.
    let profile = owner
        .as_deref()
        .and_then(|path| service.store.resolve_for_executable(wheel, path))
        .map(|(_, settings)| settings);
    let from_profile = profile.is_some();
    let desired = profile.or_else(|| service.store.default_runtime_settings(wheel));
    let Some(desired) = desired.filter(|desired| *desired != current) else {
        return;
    };
    let applied = match service.devices.get() {
        Some(devices) if from_profile => devices
            .apply_profile_settings(desired)
            .map_err(Failure::coordinator),
        Some(devices) => devices.set_settings(desired).map_err(Failure::coordinator),
        None => service
            .call(move |c, _| c.set_runtime_settings(desired))
            .and_then(|r| r.map_err(Failure::coordinator)),
    };
    match applied {
        Ok(()) => service.log(
            Severity::Info,
            "profiles",
            format!(
                "the edited settings are in effect now (range {} degrees)",
                desired.range_degrees
            ),
        ),
        Err(error) => service.log(
            Severity::Warning,
            "profiles",
            format!("the edited settings could not be applied now: {error}"),
        ),
    }
}
