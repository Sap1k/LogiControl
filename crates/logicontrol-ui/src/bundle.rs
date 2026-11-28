// SPDX-License-Identifier: GPL-3.0-or-later

//! Support bundle: privacy redaction and the ZIP archive handed to the host's
//! file-save effect.
//!
//! The redaction rules come from the legacy `PrivacyRedactor` and
//! `SupportBundleExporter`: the Windows user name becomes `[user]`, anything
//! that looks like a Windows path becomes `[redacted path]`, GUID-like text
//! becomes `[redacted identifier]`; executable and INF paths keep only their
//! file name, device paths and configuration IDs are removed.

use std::io::{Cursor, Write};
use std::sync::LazyLock;

use logicontrol_common::ConfigurationId;
use logicontrol_protocol::control::{DiagnosticEntry, DiagnosticSnapshot};
use regex::Regex;
use time::OffsetDateTime;
use uuid::Uuid;

/// Events included in a bundle at most.
pub const MAX_BUNDLE_EVENTS: usize = 256;

pub const REDACTED_PATH: &str = "[redacted path]";
pub const REDACTED_ID: &str = "[redacted identifier]";
pub const REDACTED_DEVICE_PATH: &str = "[redacted device path]";
pub const REDACTED_USER: &str = "[user]";

/// Same patterns as the legacy `PrivacyRedactor`.
static WINDOWS_PATH: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"(?i)(?:[a-z]:\\|\\\\)[^\r\n"<>|]*"#).ok());
static GUID_LIKE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b").ok()
});

/// Redacts free text: the user name, Windows paths and GUID-like identifiers.
pub fn redact_text(text: &str, user_name: &str) -> String {
    let mut result = text.to_owned();
    if !user_name.trim().is_empty()
        && let Ok(user) = Regex::new(&format!("(?i){}", regex::escape(user_name)))
    {
        result = user.replace_all(&result, REDACTED_USER).into_owned();
    }
    if let Some(path) = WINDOWS_PATH.as_ref() {
        result = path.replace_all(&result, REDACTED_PATH).into_owned();
    }
    if let Some(guid) = GUID_LIKE.as_ref() {
        result = guid.replace_all(&result, REDACTED_ID).into_owned();
    }
    result
}

/// Keeps only the file name of a path: `[redacted]\file.exe`.
pub fn redact_path(path: &str) -> String {
    if path.trim().is_empty() {
        path.to_owned()
    } else {
        format!("[redacted]\\{}", crate::document::file_name(path))
    }
}

/// The redacted copy of a diagnostics snapshot.
pub fn redact_snapshot(snapshot: &DiagnosticSnapshot, user_name: &str) -> DiagnosticSnapshot {
    let mut s = snapshot.clone();
    let o = &mut s.overview;
    o.active_executable_path = o.active_executable_path.as_deref().map(redact_path);
    o.active_application_name = o
        .active_application_name
        .as_deref()
        .map(|t| redact_text(t, user_name));
    o.active_profile_name = o
        .active_profile_name
        .as_deref()
        .map(|t| redact_text(t, user_name));
    o.active_configuration_id = o
        .active_configuration_id
        .map(|_| ConfigurationId(Uuid::nil()));
    o.lifecycle_reason = redact_text(&o.lifecycle_reason, user_name);
    o.store_warning = o
        .store_warning
        .as_deref()
        .map(|t| redact_text(t, user_name));
    for wheel in &mut o.wheels {
        wheel.configuration_id = ConfigurationId(Uuid::nil());
        wheel.device_path = REDACTED_DEVICE_PATH.to_owned();
        wheel.driver_inf_path = wheel.driver_inf_path.as_deref().map(redact_path);
        wheel.lifecycle_reason = redact_text(&wheel.lifecycle_reason, user_name);
    }
    s.recent_events = redact_events(&s.recent_events, user_name);
    s
}

pub fn redact_events(events: &[DiagnosticEntry], user_name: &str) -> Vec<DiagnosticEntry> {
    events
        .iter()
        .map(|e| DiagnosticEntry {
            message: redact_text(&e.message, user_name),
            area: redact_text(&e.area, user_name),
            ..e.clone()
        })
        .collect()
}

/// A finished support bundle.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct SupportBundle {
    pub file_name: String,
    pub bytes: Vec<u8>,
    pub event_count: usize,
}

/// Why a bundle could not be built.
#[derive(Debug)]
pub struct BundleError(pub String);

/// Builds the bundle ZIP: `manifest.json`, `diagnostics.json`,
/// `telemetry.json`, `events.json`. `events` is the newest-first event list
/// (at most [`MAX_BUNDLE_EVENTS`] are kept).
pub fn build_support_bundle(
    snapshot: &DiagnosticSnapshot,
    events: &[DiagnosticEntry],
    include_private: bool,
    user_name: &str,
    created_at: OffsetDateTime,
) -> Result<SupportBundle, BundleError> {
    let mut full = snapshot.clone();
    full.recent_events = events.iter().take(MAX_BUNDLE_EVENTS).cloned().collect();
    let output = if include_private {
        full
    } else {
        redact_snapshot(&full, user_name)
    };
    let created = created_at
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let manifest = serde_json::json!({
        "schemaVersion": 1,
        "createdAt": created,
        "privateDetailsIncluded": include_private,
        "entries": ["diagnostics.json", "telemetry.json", "events.json"],
    });
    let err = |e: &dyn std::fmt::Display| BundleError(e.to_string());
    let entries = [
        (
            "diagnostics.json",
            serde_json::to_vec_pretty(&output).map_err(|e| err(&e))?,
        ),
        (
            "telemetry.json",
            serde_json::to_vec_pretty(&output.telemetry).map_err(|e| err(&e))?,
        ),
        (
            "events.json",
            serde_json::to_vec_pretty(&output.recent_events).map_err(|e| err(&e))?,
        ),
        (
            "manifest.json",
            serde_json::to_vec_pretty(&manifest).map_err(|e| err(&e))?,
        ),
    ];
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, data) in entries {
        zip.start_file(name, options).map_err(|e| err(&e))?;
        zip.write_all(&data).map_err(|e| err(&e))?;
    }
    let bytes = zip.finish().map_err(|e| err(&e))?.into_inner();
    let file_name = format!(
        "logicontrol-support-{:04}{:02}{:02}-{:02}{:02}{:02}.zip",
        created_at.year(),
        u8::from(created_at.month()),
        created_at.day(),
        created_at.hour(),
        created_at.minute(),
        created_at.second()
    );
    Ok(SupportBundle {
        file_name,
        bytes,
        event_count: output.recent_events.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_redaction() {
        let guid = "6f1c2a10-8d4e-4b7a-9c11-000000000001";
        let text =
            format!(r#"User PrivateName failed at "C:\Users\PrivateName\x.exe" for {guid}."#);
        let out = redact_text(&text, "privatename");
        assert!(!out.to_lowercase().contains("privatename"), "{out}");
        assert!(out.contains(REDACTED_PATH), "{out}");
        assert!(out.contains(REDACTED_ID), "{out}");
        assert!(out.contains("[user] failed"), "{out}");
        assert_eq!(redact_text(r"\\server\share\f", ""), REDACTED_PATH);
        assert_eq!(redact_text("not-a-guid-1234", ""), "not-a-guid-1234");
        assert_eq!(redact_path(r"C:\a\b\game.exe"), r"[redacted]\game.exe");
    }
}
