// SPDX-License-Identifier: GPL-3.0-or-later

//! The per-user profile store (`profiles.v2.json`).
//!
//! # Locking
//!
//! Two locks, always taken in this order:
//!
//! 1. `write_gate` (`Mutex<()>`) serialises every mutation. A mutation clones
//!    the current document, changes the clone, writes it to disk while
//!    holding only this gate, and then publishes it.
//! 2. `state` (`RwLock<Arc<Document>>`) is held only for the instant needed to
//!    clone or swap the `Arc`. Readers take only this lock, so a slow disk
//!    never blocks a reader, and a reader never blocks a save.
//!
//! No lock is held while calling out of the store (diagnostics are recorded
//! after the locks are released), so the store cannot deadlock with a
//! diagnostic sink that itself uses the store.

mod open;
mod profiles;
mod recent;
mod transfer;
mod wheels;

pub use wheels::{Resolution, WheelConfigurationInfo};

use crate::document::{self, Document, ProfileRecord, WheelRecord, to_stored_precision};
use crate::fields::field;
use crate::fsio;
use crate::{IdGenerator, StoreError, WallClock};
use logicontrol_common::{ConfigurationId, DiagnosticSink, ignore_poison, lock};
use logicontrol_protocol::control::{GameProfileInfo, WheelProfileSet};
use logicontrol_protocol::ipc::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use time::OffsetDateTime;

/// Diagnostic area used by the store.
pub const DIAGNOSTIC_AREA: &str = "profiles";

/// Injected dependencies of a [`ProfileStore`].
#[derive(Clone)]
pub struct StoreOptions {
    /// Wall-clock source for created/updated/used/seen timestamps.
    pub clock: Arc<dyn WallClock>,
    /// Source of new profile and wheel configuration IDs.
    pub ids: Arc<dyn IdGenerator>,
    /// Receives load, recovery and quarantine events.
    pub diagnostics: Arc<dyn DiagnosticSink>,
}

impl StoreOptions {
    /// Production defaults: the system UTC clock and random v4 IDs.
    pub fn system(diagnostics: Arc<dyn DiagnosticSink>) -> Self {
        Self {
            clock: Arc::new(crate::SystemWallClock),
            ids: Arc::new(crate::RandomIds),
            diagnostics,
        }
    }
}

/// A problem found while opening the store. Exposed for `Overview.storeWarning`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreWarning {
    /// `StoreCorrupt` or `StoreSchemaUnsupported`.
    pub kind: ErrorKind,
    /// English, user-facing text naming where the unreadable data was preserved.
    pub message: String,
    /// Files the unreadable content was moved (or copied) to.
    pub preserved: Vec<PathBuf>,
}

enum Commit {
    /// Nothing changed.
    None,
    /// Publish in memory without writing (a display-name refresh).
    MemoryOnly,
    /// Write to disk, then publish.
    Save,
}

/// The persistent profile store. `Send + Sync`; see the module docs for locking.
pub struct ProfileStore {
    path: PathBuf,
    options: StoreOptions,
    write_gate: Mutex<()>,
    state: RwLock<Arc<Document>>,
    warning: Option<StoreWarning>,
}

impl std::fmt::Debug for ProfileStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProfileStore")
            .field("path", &self.path)
            .field("warning", &self.warning)
            .finish_non_exhaustive()
    }
}

/// One validation issue; `field` is `""` when no single field is at fault.
fn issue(field: &'static str, kind: ErrorKind, message: impl Into<String>) -> StoreError {
    StoreError::new(kind, Some(field).filter(|f| !f.is_empty()), message)
}

fn wheel_not_found() -> StoreError {
    StoreError::new(
        ErrorKind::WheelNotFound,
        Some(field::WHEEL),
        "The wheel configuration does not exist.",
    )
}

fn write_failed(error: &std::io::Error) -> StoreError {
    StoreError::new(
        ErrorKind::StoreWriteFailed,
        None,
        format!("Could not save the profile store: {error}"),
    )
}

fn find_wheel(document: &Document, id: ConfigurationId) -> Option<&WheelRecord> {
    document.wheels.iter().find(|w| w.configuration_id == id)
}

fn find_wheel_mut(document: &mut Document, id: ConfigurationId) -> Option<&mut WheelRecord> {
    document
        .wheels
        .iter_mut()
        .find(|w| w.configuration_id == id)
}

fn to_profile_info(wheel: ConfigurationId, profile: &ProfileRecord) -> GameProfileInfo {
    GameProfileInfo {
        id: profile.id,
        wheel_configuration_id: wheel,
        name: profile.name.clone(),
        executable_path: profile.executable_path.clone(),
        product_name: profile.product_name.clone(),
        publisher: profile.publisher.clone(),
        settings: profile.settings,
        created_at: profile.created_at,
        updated_at: profile.updated_at,
        last_used_at: profile.last_used_at,
    }
}

/// Profiles ordered by lowercase name (stable).
fn sorted_profiles(wheel: &WheelRecord) -> Vec<&ProfileRecord> {
    let mut profiles: Vec<&ProfileRecord> = wheel.profiles.iter().collect();
    profiles.sort_by_cached_key(|profile| profile.name.to_lowercase());
    profiles
}

fn to_profile_set(wheel: &WheelRecord) -> WheelProfileSet {
    WheelProfileSet {
        wheel_configuration_id: wheel.configuration_id,
        model: wheel.model,
        wheel_display_name: wheel.display_name.clone(),
        default_settings: wheel.default_settings,
        profiles: sorted_profiles(wheel)
            .into_iter()
            .map(|profile| to_profile_info(wheel.configuration_id, profile))
            .collect(),
    }
}

impl ProfileStore {
    /// Name of the store file inside the store directory.
    pub const FILE_NAME: &'static str = "profiles.v2.json";

    /// Full path of `profiles.v2.json`.
    pub fn storage_path(&self) -> &Path {
        &self.path
    }

    /// The text for `Overview.storeWarning`: set when an unreadable store file
    /// was moved aside while opening.
    pub fn store_warning(&self) -> Option<String> {
        self.warning.as_ref().map(|w| w.message.clone())
    }

    /// The full warning, including its kind and the preserved file names.
    #[cfg(feature = "testing")]
    pub fn store_warning_detail(&self) -> Option<StoreWarning> {
        self.warning.clone()
    }

    fn snapshot(&self) -> Arc<Document> {
        ignore_poison(self.state.read()).clone()
    }

    fn gate(&self) -> MutexGuard<'_, ()> {
        lock(&self.write_gate)
    }

    fn now(&self) -> OffsetDateTime {
        to_stored_precision(self.options.clock.now())
    }

    /// Runs a mutation on a copy of the document. The copy is written (for
    /// [`Commit::Save`]) and only then published, so a failed save leaves
    /// memory and disk unchanged.
    fn mutate<R>(
        &self,
        change: impl FnOnce(&mut Document) -> Result<(R, Commit), StoreError>,
    ) -> Result<R, StoreError> {
        let _gate = self.gate();
        let mut next = (*self.snapshot()).clone();
        let (result, commit) = change(&mut next)?;
        match commit {
            Commit::None => {}
            Commit::MemoryOnly => self.publish(next),
            Commit::Save => {
                let bytes = document::to_bytes(&next)
                    .map_err(|error| write_failed(&std::io::Error::other(error)))?;
                fsio::atomic_save(&self.path, &bytes).map_err(|error| write_failed(&error))?;
                self.publish(next);
            }
        }
        Ok(result)
    }

    fn publish(&self, document: Document) {
        *ignore_poison(self.state.write()) = Arc::new(document);
    }
}
