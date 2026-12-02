// SPDX-License-Identifier: GPL-3.0-or-later

//! Wheel configurations: identity resolution, default tuning and removal.

use super::{Commit, ProfileStore, find_wheel, find_wheel_mut, to_profile_set, wheel_not_found};
use crate::StoreError;
use crate::alias::alias_hashes;
use crate::document::{Document, MAX_ALIAS_HASHES, MAX_WHEELS, WheelRecord};
use crate::fields::{Name, check_settings, field};
use logicontrol_common::ConfigurationId;
use logicontrol_protocol::control::{SetWheelDefaultRequest, WheelProfileSet, WheelTuningSettings};
use logicontrol_protocol::ipc::ErrorKind;
use logicontrol_protocol::model::{RuntimeSettings, WheelIdentityStatus, WheelModel};
/// The result of [`ProfileStore::resolve_wheel`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Resolution {
    pub configuration_id: ConfigurationId,
    /// `Conflicting` when the aliases match more than one saved wheel; the
    /// lowest configuration ID (`Uuid` order) is returned and nothing
    /// is changed. Callers must treat a conflicting wheel as read-only.
    pub identity_status: WheelIdentityStatus,
    pub default_settings: WheelTuningSettings,
    /// True when a new configuration was created.
    pub created: bool,
}

/// One saved wheel configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WheelConfigurationInfo {
    pub configuration_id: ConfigurationId,
    pub model: WheelModel,
    /// USB `bcdDevice` the configuration was created for.
    pub version_number: u16,
    pub display_name: String,
    /// True when another configuration of the same model and revision shares
    /// an alias hash with this one.
    pub has_identity_conflict: bool,
}

fn has_identity_conflict(document: &Document, wheel: &WheelRecord) -> bool {
    document.wheels.iter().any(|other| {
        other.configuration_id != wheel.configuration_id
            && other.model == wheel.model
            && other.version_number == wheel.version_number
            && wheel
                .alias_hashes
                .iter()
                .any(|hash| other.alias_hashes.contains(hash))
    })
}

fn wheel_limit() -> StoreError {
    StoreError::new(
        ErrorKind::WheelLimit,
        None,
        "The wheel configuration limit has been reached.",
    )
}

impl ProfileStore {
    /// Every saved wheel configuration, in file order, with its conflict flag.
    pub fn wheel_configurations(&self) -> Vec<WheelConfigurationInfo> {
        let document = self.snapshot();
        document
            .wheels
            .iter()
            .map(|wheel| WheelConfigurationInfo {
                configuration_id: wheel.configuration_id,
                model: wheel.model,
                version_number: wheel.version_number,
                display_name: wheel.display_name.clone(),
                has_identity_conflict: has_identity_conflict(&document, wheel),
            })
            .collect()
    }

    /// One saved wheel configuration.
    pub fn wheel_configuration(&self, wheel: ConfigurationId) -> Option<WheelConfigurationInfo> {
        self.wheel_configurations()
            .into_iter()
            .find(|info| info.configuration_id == wheel)
    }

    /// Finds or creates the configuration for a connected wheel.
    ///
    /// Aliases are filtered (blank dropped, first 32), hashed and
    /// de-duplicated. A saved wheel matches when model and revision are equal
    /// and it shares at least one hash. One match: new hashes are added (up
    /// to 64, saved only when the set grew) and the display name refreshed.
    /// Several matches: the lowest ID is returned as `Conflicting` and
    /// nothing changes. No match (including no usable alias): a new
    /// configuration with default settings is created and saved.
    pub fn resolve_wheel(
        &self,
        model: WheelModel,
        revision: u16,
        display_name: &str,
        aliases: &[String],
    ) -> Result<Resolution, StoreError> {
        let hashes = alias_hashes(aliases);
        self.mutate(|document| {
            let matches: Vec<usize> = if hashes.is_empty() {
                // A wheel without usable aliases reuses the alias-less
                // configuration of the same model and revision (with
                // several, it is a conflict) instead of creating a new one
                // on every connect.
                document
                    .wheels
                    .iter()
                    .enumerate()
                    .filter(|(_, wheel)| {
                        wheel.model == model
                            && wheel.version_number == revision
                            && wheel.alias_hashes.is_empty()
                    })
                    .map(|(index, _)| index)
                    .collect()
            } else {
                document
                    .wheels
                    .iter()
                    .enumerate()
                    .filter(|(_, wheel)| {
                        wheel.model == model
                            && wheel.version_number == revision
                            && wheel.alias_hashes.iter().any(|hash| hashes.contains(hash))
                    })
                    .map(|(index, _)| index)
                    .collect()
            };
            if let Some(&first) = matches.first() {
                // The lowest ID wins (first in file order on a tie).
                let selected = matches.iter().copied().fold(first, |best, index| {
                    if document.wheels[index].configuration_id
                        < document.wheels[best].configuration_id
                    {
                        index
                    } else {
                        best
                    }
                });
                let wheel = &mut document.wheels[selected];
                if matches.len() > 1 {
                    return Ok((
                        Resolution {
                            configuration_id: wheel.configuration_id,
                            identity_status: WheelIdentityStatus::Conflicting,
                            default_settings: wheel.default_settings,
                            created: false,
                        },
                        Commit::None,
                    ));
                }
                let display_name = Name::display(display_name)?.into_string();
                let previous = wheel.alias_hashes.len();
                for hash in &hashes {
                    if wheel.alias_hashes.len() >= MAX_ALIAS_HASHES {
                        break;
                    }
                    if !wheel.alias_hashes.contains(hash) {
                        wheel.alias_hashes.push(hash.clone());
                    }
                }
                let display_changed = wheel.display_name != display_name;
                wheel.display_name = display_name;
                let commit = if wheel.alias_hashes.len() != previous {
                    Commit::Save
                } else if display_changed {
                    Commit::MemoryOnly
                } else {
                    Commit::None
                };
                return Ok((
                    Resolution {
                        configuration_id: wheel.configuration_id,
                        identity_status: WheelIdentityStatus::Confirmed,
                        default_settings: wheel.default_settings,
                        created: false,
                    },
                    commit,
                ));
            }
            let display_name = Name::display(display_name)?.into_string();
            if document.wheels.len() >= MAX_WHEELS {
                return Err(wheel_limit());
            }
            let id = ConfigurationId(self.options.ids.new_id());
            document.wheels.push(WheelRecord {
                configuration_id: id,
                model,
                version_number: revision,
                display_name,
                alias_hashes: hashes.clone(),
                default_settings: WheelTuningSettings::DEFAULT,
                profiles: Vec::new(),
            });
            Ok((
                Resolution {
                    configuration_id: id,
                    identity_status: WheelIdentityStatus::Confirmed,
                    default_settings: WheelTuningSettings::DEFAULT,
                    created: true,
                },
                Commit::Save,
            ))
        })
    }

    /// Creates a configuration with a caller-chosen ID if it does not exist
    /// (used for the synthetic fake-HID wheel).
    /// Returns true when it was created (and saved). An existing
    /// configuration is left unchanged.
    pub fn ensure_wheel(
        &self,
        wheel: ConfigurationId,
        model: WheelModel,
        display_name: &str,
    ) -> Result<bool, StoreError> {
        if wheel.0.is_nil() {
            return Err(StoreError::new(
                ErrorKind::MalformedRequest,
                Some(field::WHEEL),
                "A wheel configuration identifier is required.",
            ));
        }
        self.mutate(|document| {
            if find_wheel(document, wheel).is_some() {
                return Ok((false, Commit::None));
            }
            let display_name = Name::display(display_name)?.into_string();
            if document.wheels.len() >= MAX_WHEELS {
                return Err(wheel_limit());
            }
            document.wheels.push(WheelRecord {
                configuration_id: wheel,
                model,
                version_number: 0,
                display_name,
                alias_hashes: Vec::new(),
                default_settings: WheelTuningSettings::DEFAULT,
                profiles: Vec::new(),
            });
            Ok((true, Commit::Save))
        })
    }

    /// The wheel's default tuning, or `None` for an unknown wheel.
    pub fn default_settings(&self, wheel: ConfigurationId) -> Option<WheelTuningSettings> {
        find_wheel(&self.snapshot(), wheel).map(|w| w.default_settings)
    }

    /// The wheel's default tuning as runtime gains, or `None` for an unknown wheel.
    pub fn default_runtime_settings(&self, wheel: ConfigurationId) -> Option<RuntimeSettings> {
        self.default_settings(wheel)
            .and_then(|settings| settings.to_runtime_settings())
    }

    /// Replaces the wheel's default tuning and saves.
    pub fn set_wheel_default(
        &self,
        request: &SetWheelDefaultRequest,
    ) -> Result<WheelProfileSet, StoreError> {
        self.mutate(|document| {
            let wheel = find_wheel_mut(document, request.wheel_configuration_id)
                .ok_or_else(wheel_not_found)?;
            let mut issues = Vec::new();
            check_settings(wheel.model, &request.settings, &mut issues);
            if let Some(first) = issues.into_iter().next() {
                return Err(first);
            }
            wheel.default_settings = request.settings;
            Ok((to_profile_set(wheel), Commit::Save))
        })
    }

    /// Forgets a wheel configuration with its profiles, defaults and aliases,
    /// and saves. The caller must first check the wheel is not connected.
    pub fn remove_wheel_configuration(&self, wheel: ConfigurationId) -> Result<(), StoreError> {
        self.mutate(|document| {
            let index = document
                .wheels
                .iter()
                .position(|w| w.configuration_id == wheel)
                .ok_or_else(wheel_not_found)?;
            document.wheels.remove(index);
            Ok(((), Commit::Save))
        })
    }
}
