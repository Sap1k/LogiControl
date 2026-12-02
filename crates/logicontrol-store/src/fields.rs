// SPDX-License-Identifier: GPL-3.0-or-later

//! Field paths and the validated values of the store's text fields.
//!
//! Both boundaries of the store use these types: a control request
//! constructs them from the caller's text, and loading `profiles.v2.json`
//! checks every stored value with the same constructors, so each rule exists
//! once. The document keeps plain strings, so its JSON form does not depend
//! on these types.

use crate::StoreError;
use crate::document::{MAX_NAME_CHARS, MAX_PRODUCT_CHARS, ProfileRecord};
use crate::path::{PathError, normalize_executable_path, same_executable};
use crate::text::char_len;
use logicontrol_protocol::catalog::definition;
use logicontrol_protocol::control::{TuningValidationError, WheelTuningSettings, validate_tuning};
use logicontrol_protocol::ipc::ErrorKind;
use logicontrol_protocol::model::WheelModel;
use logicontrol_protocol::profile_rules::{NameError, normalize_name};
use time::OffsetDateTime;
use uuid::Uuid;

/// camelCase request field paths named in errors and validation issues.
pub(crate) mod field {
    pub const WHEEL: &str = "wheelConfigurationId";
    pub const ID: &str = "id";
    pub const PROFILE_ID: &str = "profileId";
    pub const NAME: &str = "name";
    pub const DISPLAY_NAME: &str = "displayName";
    pub const EXECUTABLE_PATH: &str = "executablePath";
    pub const PRODUCT_NAME: &str = "productName";
    pub const PUBLISHER: &str = "publisher";
    pub const RANGE: &str = "settings.rangeDegrees";
    pub const DOCUMENT_SCHEMA_VERSION: &str = "document.schemaVersion";
    pub const DOCUMENT_MODEL: &str = "document.model";
    pub const DOCUMENT_PROFILES: &str = "document.profiles";
    pub const COUNT: &str = "count";
}

/// Each percentage of `settings` with its field path, in report order.
fn percentages(settings: &WheelTuningSettings) -> [(&'static str, i32); 7] {
    [
        ("settings.masterPercent", settings.master_percent),
        ("settings.periodicPercent", settings.periodic_percent),
        ("settings.springPercent", settings.spring_percent),
        ("settings.damperPercent", settings.damper_percent),
        ("settings.frictionPercent", settings.friction_percent),
        (
            "settings.idleAutocenterPercent",
            settings.idle_autocenter_percent,
        ),
        ("settings.softStopPercent", settings.soft_stop_percent),
    ]
}

/// Appends one issue per invalid part of `settings` for a wheel of `model`:
/// an unsupported range first, then each percentage outside `0..=100`.
/// [`validate_tuning`] stops at the first problem; a request reports them all.
pub(crate) fn check_settings(
    model: WheelModel,
    settings: &WheelTuningSettings,
    issues: &mut Vec<StoreError>,
) {
    if let Err(error @ TuningValidationError::RangeUnsupported { .. }) =
        validate_tuning(settings, definition(model))
    {
        issues.push(StoreError::new(
            error.error_kind(),
            Some(field::RANGE),
            error.to_string(),
        ));
    }
    let out_of_range = TuningValidationError::PercentOutOfRange;
    for (field, value) in percentages(settings) {
        if !(0..=100).contains(&value) {
            issues.push(StoreError::new(
                out_of_range.error_kind(),
                Some(field),
                out_of_range.to_string(),
            ));
        }
    }
}

fn text_too_long(field: &'static str, maximum: usize) -> StoreError {
    StoreError::new(
        ErrorKind::TextTooLong,
        Some(field),
        format!("Text cannot exceed {maximum} characters."),
    )
}

/// A profile name or wheel display name: trimmed, not empty, at most
/// [`MAX_NAME_CHARS`] characters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Name(String);

impl Name {
    /// A profile name (field `name`).
    pub fn profile(raw: &str) -> Result<Self, StoreError> {
        Self::new(raw, field::NAME, "A profile name is required.")
    }

    /// A wheel display name (field `displayName`).
    pub fn display(raw: &str) -> Result<Self, StoreError> {
        Self::new(
            raw,
            field::DISPLAY_NAME,
            "A wheel display name is required.",
        )
    }

    fn new(raw: &str, field: &'static str, required: &str) -> Result<Self, StoreError> {
        match normalize_name(raw) {
            Ok(trimmed) => Ok(Self(trimmed.to_owned())),
            Err(error @ NameError::Required) => {
                Err(StoreError::new(error.error_kind(), Some(field), required))
            }
            Err(NameError::TooLong) => Err(text_too_long(field, MAX_NAME_CHARS)),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

/// A product name or publisher: at most [`MAX_PRODUCT_CHARS`] characters.
///
/// Request text is trimmed before it is checked ([`Text::trimmed`]); a
/// stored value is checked as stored ([`Text::new`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Text(String);

impl Text {
    /// `text` unchanged, reported as `field` when too long.
    pub fn new(field: &'static str, text: &str) -> Result<Self, StoreError> {
        if char_len(text) > MAX_PRODUCT_CHARS {
            Err(text_too_long(field, MAX_PRODUCT_CHARS))
        } else {
            Ok(Self(text.to_owned()))
        }
    }

    /// `raw` without surrounding whitespace.
    pub fn trimmed(field: &'static str, raw: &str) -> Result<Self, StoreError> {
        Self::new(field, raw.trim())
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl From<PathError> for StoreError {
    fn from(error: PathError) -> Self {
        StoreError::new(
            error.error_kind(),
            Some(field::EXECUTABLE_PATH),
            error.message(),
        )
    }
}

/// A normalised executable path (see [`crate::path`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExecutablePath(String);

impl ExecutablePath {
    /// Validates and normalises `raw`.
    pub fn new(raw: &str) -> Result<Self, PathError> {
        normalize_executable_path(raw).map(Self)
    }

    /// Whether `stored` is a valid path already in normalised form.
    pub fn is_normalized(stored: &str) -> bool {
        Self::new(stored).is_ok_and(|path| path.0 == stored)
    }

    /// Whether this path and the normalised `other` name the same executable.
    pub fn names(&self, other: &str) -> bool {
        same_executable(&self.0, other)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

/// The checked text fields of a profile (an upsert request or an import entry).
#[derive(Clone, Debug)]
pub(crate) struct ProfileFields {
    pub name: Name,
    pub executable_path: ExecutablePath,
    pub product_name: Text,
    pub publisher: Text,
}

impl ProfileFields {
    /// Checks every field and appends one issue per problem, in report order:
    /// name, path, product name, publisher, then `settings` for a wheel of
    /// `model` (`None` when the wheel is unknown, which skips the settings).
    /// `None` when an issue was appended.
    pub fn check(
        model: Option<WheelModel>,
        name: &str,
        executable_path: &str,
        product_name: &str,
        publisher: &str,
        settings: &WheelTuningSettings,
        issues: &mut Vec<StoreError>,
    ) -> Option<Self> {
        fn note<T>(result: Result<T, StoreError>, issues: &mut Vec<StoreError>) -> Option<T> {
            result.map_err(|error| issues.push(error)).ok()
        }
        let before = issues.len();
        let name = note(Name::profile(name), issues);
        let executable_path = note(
            ExecutablePath::new(executable_path).map_err(StoreError::from),
            issues,
        );
        let product_name = note(Text::trimmed(field::PRODUCT_NAME, product_name), issues);
        let publisher = note(Text::trimmed(field::PUBLISHER, publisher), issues);
        if let Some(model) = model {
            check_settings(model, settings, issues);
        }
        if issues.len() != before {
            return None;
        }
        Some(Self {
            name: name?,
            executable_path: executable_path?,
            product_name: product_name?,
            publisher: publisher?,
        })
    }

    /// Writes the fields and `settings` into `profile` and stamps it updated
    /// at `now`; its ID, creation and last-use times are kept.
    pub fn apply(
        self,
        profile: &mut ProfileRecord,
        settings: WheelTuningSettings,
        now: OffsetDateTime,
    ) {
        profile.name = self.name.into_string();
        profile.executable_path = self.executable_path.into_string();
        profile.product_name = self.product_name.into_string();
        profile.publisher = self.publisher.into_string();
        profile.settings = settings;
        profile.updated_at = now;
    }

    /// A new, never used profile `id` with these fields, created at `now`.
    pub fn into_record(
        self,
        id: Uuid,
        settings: WheelTuningSettings,
        now: OffsetDateTime,
    ) -> ProfileRecord {
        ProfileRecord {
            id,
            name: self.name.into_string(),
            executable_path: self.executable_path.into_string(),
            product_name: self.product_name.into_string(),
            publisher: self.publisher.into_string(),
            settings,
            created_at: now,
            updated_at: now,
            last_used_at: None,
        }
    }
}
