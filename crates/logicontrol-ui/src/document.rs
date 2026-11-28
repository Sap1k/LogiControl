// SPDX-License-Identifier: GPL-3.0-or-later

//! Profile export documents: building them from a profile set and parsing and
//! checking them before an import. Reading and writing the file is a host
//! effect; everything decided about the content happens here.

use logicontrol_protocol::control::{ExportedProfile, GameProfileInfo, ProfileExportDocument};
use logicontrol_protocol::model::WheelModel;

/// Largest import file accepted, in bytes (matches the control payload limit).
pub const MAX_IMPORT_BYTES: usize = 4 * 1024 * 1024;
/// Most profiles one document may hold (the per-wheel profile limit).
pub const MAX_IMPORT_PROFILES: usize = 256;

/// Why an import file was refused before anything was sent to the broker.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum ImportFileError {
    Empty,
    TooLarge { bytes: usize },
    Malformed(String),
    SchemaUnsupported(u32),
    TooManyProfiles(usize),
    ModelMismatch { file: WheelModel, wheel: WheelModel },
}

/// Executable file name of a Windows path (`C:\a\b.exe` -> `b.exe`).
pub fn file_name(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// File name without extension (`C:\a\Game.exe` -> `Game`).
pub fn file_stem(path: &str) -> &str {
    let name = file_name(path);
    match name.rfind('.') {
        Some(dot) if dot > 0 => &name[..dot],
        _ => name,
    }
}

/// Builds an export document. Without `include_paths` every `executablePath`
/// is empty and only `executableName` identifies the game.
pub fn build_export(
    model: WheelModel,
    profiles: &[GameProfileInfo],
    include_paths: bool,
) -> ProfileExportDocument {
    ProfileExportDocument {
        schema_version: ProfileExportDocument::SCHEMA_VERSION,
        model,
        profiles: profiles
            .iter()
            .map(|p| ExportedProfile {
                name: p.name.clone(),
                executable_path: if include_paths {
                    p.executable_path.clone()
                } else {
                    String::new()
                },
                executable_name: file_name(&p.executable_path).to_owned(),
                product_name: p.product_name.clone(),
                publisher: p.publisher.clone(),
                settings: p.settings,
            })
            .collect(),
    }
}

/// Pretty JSON bytes for an export file.
pub fn export_bytes(document: &ProfileExportDocument) -> Vec<u8> {
    serde_json::to_vec_pretty(document).unwrap_or_default()
}

/// Suggested export file name, e.g. `logicontrol-profiles-driving-force-gt.json`.
pub fn export_file_name(model: WheelModel) -> String {
    let slug = match model {
        WheelModel::DrivingForcePro => "driving-force-pro",
        WheelModel::G25 => "g25",
        WheelModel::DrivingForceGT => "driving-force-gt",
        WheelModel::G27 => "g27",
    };
    format!("logicontrol-profiles-{slug}.json")
}

/// Parses and checks an import file against the target wheel's model.
pub fn parse_import(
    bytes: &[u8],
    wheel_model: WheelModel,
) -> Result<ProfileExportDocument, ImportFileError> {
    if bytes.len() > MAX_IMPORT_BYTES {
        return Err(ImportFileError::TooLarge { bytes: bytes.len() });
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|e| ImportFileError::Malformed(e.to_string()))?
        .trim_start_matches('\u{feff}');
    if text.trim().is_empty() {
        return Err(ImportFileError::Empty);
    }
    // Check the schema version first so a newer file gets the right message
    // even when its shape changed.
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| ImportFileError::Malformed(e.to_string()))?;
    let version = value
        .get("schemaVersion")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| ImportFileError::Malformed("schemaVersion is missing".into()))?;
    if version != u64::from(ProfileExportDocument::SCHEMA_VERSION) {
        return Err(ImportFileError::SchemaUnsupported(
            u32::try_from(version).unwrap_or(u32::MAX),
        ));
    }
    let document: ProfileExportDocument =
        serde_json::from_value(value).map_err(|e| ImportFileError::Malformed(e.to_string()))?;
    if document.profiles.len() > MAX_IMPORT_PROFILES {
        return Err(ImportFileError::TooManyProfiles(document.profiles.len()));
    }
    if document.model != wheel_model {
        return Err(ImportFileError::ModelMismatch {
            file: document.model,
            wheel: wheel_model,
        });
    }
    Ok(document)
}

/// Indices of document entries that have no executable path and must be
/// relinked before the import can be committed.
pub fn needs_relink(document: &ProfileExportDocument) -> Vec<usize> {
    document
        .profiles
        .iter()
        .enumerate()
        .filter(|(_, p)| p.executable_path.trim().is_empty())
        .map(|(i, _)| i)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use logicontrol_common::ConfigurationId;
    use logicontrol_protocol::control::WheelTuningSettings;
    use time::macros::datetime;
    use uuid::Uuid;

    fn profile(path: &str) -> GameProfileInfo {
        GameProfileInfo {
            id: Uuid::from_u128(1),
            wheel_configuration_id: ConfigurationId(Uuid::from_u128(2)),
            name: "Game".into(),
            executable_path: path.into(),
            product_name: "Game".into(),
            publisher: "Studio".into(),
            settings: WheelTuningSettings::DEFAULT,
            created_at: datetime!(2026-01-01 0:00 UTC),
            updated_at: datetime!(2026-01-01 0:00 UTC),
            last_used_at: None,
        }
    }

    #[test]
    fn export_without_paths_keeps_executable_name() {
        let doc = build_export(
            WheelModel::G27,
            &[profile(r"C:\Users\Me\Games\Game.exe")],
            false,
        );
        assert_eq!(doc.profiles[0].executable_path, "");
        assert_eq!(doc.profiles[0].executable_name, "Game.exe");
        let with = build_export(WheelModel::G27, &[profile(r"C:\G\Game.exe")], true);
        assert_eq!(with.profiles[0].executable_path, r"C:\G\Game.exe");
        let bytes = export_bytes(&doc);
        assert_eq!(parse_import(&bytes, WheelModel::G27), Ok(doc.clone()));
        assert_eq!(needs_relink(&doc), vec![0]);
    }

    #[test]
    fn import_checks() {
        assert_eq!(
            parse_import(b"", WheelModel::G27),
            Err(ImportFileError::Empty)
        );
        assert!(matches!(
            parse_import(b"{", WheelModel::G27),
            Err(ImportFileError::Malformed(_))
        ));
        assert_eq!(
            parse_import(br#"{"schemaVersion":2}"#, WheelModel::G27),
            Err(ImportFileError::SchemaUnsupported(2))
        );
        let big = vec![b' '; MAX_IMPORT_BYTES + 1];
        assert!(matches!(
            parse_import(&big, WheelModel::G27),
            Err(ImportFileError::TooLarge { .. })
        ));
        let doc = export_bytes(&build_export(WheelModel::G27, &[], true));
        assert_eq!(
            parse_import(&doc, WheelModel::DrivingForceGT),
            Err(ImportFileError::ModelMismatch {
                file: WheelModel::G27,
                wheel: WheelModel::DrivingForceGT
            })
        );
    }

    #[test]
    fn names() {
        assert_eq!(file_stem(r"C:\a\Game.Name.exe"), "Game.Name");
        assert_eq!(file_name("x"), "x");
        assert_eq!(
            export_file_name(WheelModel::DrivingForceGT),
            "logicontrol-profiles-driving-force-gt.json"
        );
    }
}
