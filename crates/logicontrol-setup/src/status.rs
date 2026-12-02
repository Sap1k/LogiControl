// SPDX-License-Identifier: GPL-3.0-or-later

//! Read-only report of the current registration, shaped for the control
//! panel: one state, a one-sentence summary, and per-architecture and
//! per-wheel detail.

use crate::plan::{self, Plan};
use crate::registry::{Registry, RegistryError};
use crate::state::{self, Manifest, ManifestState, StateDir};
use crate::value::{Hive, KeyLocation, RegValue, View};
use logicontrol_protocol::catalog;
use logicontrol_protocol::provider_registry as pr;
use serde::Serialize;

/// `format` of the status document.
pub const STATUS_FORMAT: &str = "logicontrol-setup.status";
/// `formatVersion` of the status document.
pub const STATUS_FORMAT_VERSION: u32 = 1;

/// The one state the control panel shows.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum InstallState {
    /// Nothing is registered and there is no manifest.
    NotInstalled,
    /// Registered by this tool, unchanged, and both DLLs exist (and are the
    /// DLLs next to this executable, when those are known).
    Installed,
    /// Registered by this tool (or a stale LogiControl registration whose DLL
    /// is gone), but something is missing, changed, interrupted, or points at
    /// DLLs that no longer exist or are not the ones next to this executable.
    /// `install`/`repair` fixes it without extra confirmation.
    NeedsRepair,
    /// The wheels' force-feedback entries or LogiControl's CLSID belong to a
    /// live registration this tool did not make. Installing needs
    /// `--replace-existing-provider` after the user agrees; see `foreign`.
    ForeignProvider,
    /// The registry or the state directory could not be read or trusted.
    Unknown,
}

/// Who an entry belongs to.
#[derive(Copy, Clone, Eq, PartialEq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Ownership {
    /// Not present.
    Absent,
    /// Present and exactly as this tool's manifest records.
    Ours,
    /// Recorded in the manifest, but changed since.
    Modified,
    /// LogiControl's CLSID without this tool's record, and its DLL is gone.
    StaleLogicontrol,
    /// LogiControl's CLSID without this tool's record, with a live DLL
    /// (typically the old development script `Register-Development.ps1` with
    /// the C++ provider DLL).
    UnmanagedLogicontrol,
    /// Another provider.
    Other,
}

/// What the file a COM registration points at looks like.
#[derive(Clone, Eq, PartialEq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DllCheck {
    /// The file exists.
    pub exists: bool,
    /// `x64`, `x86`, `machine 0x....`, or `null` if unreadable.
    pub machine: Option<String>,
    /// Why it could not be inspected, if it could not.
    pub problem: Option<String>,
}

/// The COM registration for one DLL architecture. A 64-bit game uses the
/// x64 entry, a 32-bit game the x86 entry.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchitectureStatus {
    /// `x64` or `x86`.
    pub architecture: &'static str,
    /// Registry view it lives in.
    pub view: View,
    /// The `InprocServer32` key.
    pub key: KeyLocation,
    /// Registered DLL path, if any.
    pub registered_dll: Option<String>,
    /// Registered `ThreadingModel`, if any.
    pub threading_model: Option<String>,
    /// Who the registered path belongs to.
    pub ownership: Ownership,
    /// The registered file, when a path is registered.
    pub dll_check: Option<DllCheck>,
    /// The DLL next to this executable, if the caller supplied it.
    pub expected_dll: Option<String>,
    /// This architecture works for games right now (ours, file present,
    /// right machine type, threading model set).
    pub ready: bool,
    /// One sentence about this architecture.
    pub summary: String,
}

/// One supported product ID in one hive.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HiveStatus {
    /// Hive.
    pub hive: Hive,
    /// The `OEMForceFeedback` key.
    pub key: KeyLocation,
    /// Its `CLSID`, if any.
    pub clsid: Option<String>,
    /// Who it belongs to.
    pub ownership: Ownership,
    /// Planned values for this product and hive that do not hold the
    /// planned data (0 when fully registered).
    pub mismatched_values: usize,
    /// `Effects` subkeys LogiControl does not provide.
    pub foreign_effects: Vec<String>,
}

/// One wheel presentation (native USB product ID).
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WheelStatus {
    /// Product ID, upper-case hex (`C29A`).
    pub product_id: String,
    /// The wheel whose native mode this is (`Driving Force GT`).
    pub model: &'static str,
    /// Other wheels that can present with this product ID (compatibility modes).
    pub also_used_by: Vec<&'static str>,
    /// `HKLM` then `HKCU`.
    pub hives: Vec<HiveStatus>,
    /// Fully registered by this tool in both hives.
    pub ready: bool,
}

/// What a [`ForeignEntry`] is. Serialized in camelCase (`comServer`, ...).
#[derive(Copy, Clone, Eq, PartialEq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ForeignKind {
    /// LogiControl's COM class names a DLL this tool did not register.
    ComServer,
    /// A wheel's `OEMForceFeedback` key names a provider this tool did not
    /// register (another provider, or LogiControl's CLSID without a record).
    WheelProvider,
    /// A wheel's `Effects` key lists effects LogiControl does not provide.
    UnknownEffects,
}

/// An entry `install` would replace only with `--replace-existing-provider`
/// (or replaces anyway because it is stale), for the UI to explain.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForeignEntry {
    /// What the entry is.
    pub kind: ForeignKind,
    /// Where it is.
    pub key: KeyLocation,
    /// What is registered there now (a DLL path, a CLSID, effect names).
    pub current: String,
    /// It is a stale LogiControl entry: replaced without confirmation.
    pub stale: bool,
    /// Plain sentence for the user.
    pub explanation: String,
}

/// Manifest summary.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestStatus {
    /// Path of the manifest.
    pub path: String,
    /// `none`, `pending`, `complete` or `error`.
    pub state: &'static str,
    /// When it was written (RFC 3339).
    pub registered_at: Option<String>,
    /// Recorded x64 DLL.
    pub x64_dll: Option<String>,
    /// Recorded x86 DLL.
    pub x86_dll: Option<String>,
    /// Recorded backup file.
    pub backup: Option<String>,
    /// Why it could not be used.
    pub error: Option<String>,
}

/// The status document (`status --json` prints it inside the result).
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusReport {
    /// [`STATUS_FORMAT`].
    pub format: &'static str,
    /// [`STATUS_FORMAT_VERSION`].
    pub format_version: u32,
    /// The state to show.
    pub state: InstallState,
    /// One sentence for the user.
    pub summary: String,
    /// Further sentences: what is wrong, what install would do.
    pub details: Vec<String>,
    /// `install` would need `--replace-existing-provider` (ask the user first).
    pub install_needs_confirmation: bool,
    /// The provider CLSID.
    pub clsid: &'static str,
    /// The state directory read.
    pub state_dir: String,
    /// The manifest.
    pub manifest: ManifestStatus,
    /// x64 then x86.
    pub architectures: Vec<ArchitectureStatus>,
    /// The four native product IDs, in registration order.
    pub wheels: Vec<WheelStatus>,
    /// Entries that are not this tool's.
    pub foreign: Vec<ForeignEntry>,
}

/// Inputs for [`status`] beyond the registry and state directory.
pub struct StatusInputs<'a> {
    /// Inspects a DLL path (read only; never loads it).
    pub check_dll: &'a dyn Fn(&str) -> DllCheck,
    /// The x64 and x86 DLLs next to this executable, if known; a manifest
    /// that names different paths means the app folder moved: `needsRepair`.
    pub expected_dlls: Option<(String, String)>,
}

/// The wheel whose native mode is `product_id`, and the others that can
/// present as it.
pub fn wheel_names(product_id: u16) -> (&'static str, Vec<&'static str>) {
    let mut native = "Logitech wheel";
    let mut others = Vec::new();
    for definition in catalog::all() {
        if definition.preferred_product_id() == product_id {
            native = definition.display_name;
        } else if definition.can_present_as(product_id) {
            others.push(definition.display_name);
        }
    }
    (native, others)
}

/// A report in state [`InstallState::Unknown`] with no detail sections.
pub fn unknown(summary: &str, detail: String) -> StatusReport {
    StatusReport {
        format: STATUS_FORMAT,
        format_version: STATUS_FORMAT_VERSION,
        state: InstallState::Unknown,
        summary: summary.to_owned(),
        details: vec![detail],
        install_needs_confirmation: false,
        clsid: pr::PROVIDER_CLSID_STRING,
        state_dir: String::new(),
        manifest: ManifestStatus {
            path: String::new(),
            state: "error",
            registered_at: None,
            x64_dll: None,
            x86_dll: None,
            backup: None,
            error: None,
        },
        architectures: Vec::new(),
        wheels: Vec::new(),
        foreign: Vec::new(),
    }
}

/// Builds the report. Never writes anything; read errors become
/// [`InstallState::Unknown`].
pub fn status(
    registry: &dyn Registry,
    state: &StateDir,
    inputs: &StatusInputs<'_>,
) -> StatusReport {
    let mut manifest_status = ManifestStatus {
        path: state.manifest_path().display().to_string(),
        state: "none",
        registered_at: None,
        x64_dll: None,
        x86_dll: None,
        backup: None,
        error: None,
    };
    let loaded = state.load_manifest().and_then(|manifest| match manifest {
        Some(manifest) => {
            let backup = state.load_backup(&manifest)?;
            state::validate(state, &manifest, &backup)?;
            Ok(Some(manifest))
        }
        None => Ok(None),
    });
    let manifest = match loaded {
        Ok(manifest) => manifest,
        Err(error) => {
            manifest_status.state = "error";
            manifest_status.error = Some(error.to_string());
            None
        }
    };
    if let Some(manifest) = &manifest {
        manifest_status.state = match manifest.state {
            ManifestState::Pending => "pending",
            ManifestState::Complete => "complete",
        };
        manifest_status.registered_at = Some(manifest.registered_at.clone());
        manifest_status.x64_dll = Some(manifest.x64_dll.clone());
        manifest_status.x86_dll = Some(manifest.x86_dll.clone());
        manifest_status.backup = Some(
            state
                .backup_path(&manifest.backup.file)
                .display()
                .to_string(),
        );
    }
    let mut report = StatusReport {
        format: STATUS_FORMAT,
        format_version: STATUS_FORMAT_VERSION,
        state: InstallState::Unknown,
        summary: String::new(),
        details: Vec::new(),
        install_needs_confirmation: false,
        clsid: pr::PROVIDER_CLSID_STRING,
        state_dir: state.root().display().to_string(),
        manifest: manifest_status,
        architectures: Vec::new(),
        wheels: Vec::new(),
        foreign: Vec::new(),
    };
    if let Some(error) = report.manifest.error.clone() {
        report.summary = "LogiControl cannot tell whether the force-feedback provider is installed, because its installation record is damaged.".to_owned();
        report.details.push(format!(
            "{error}. Install and uninstall refuse to run until this is fixed."
        ));
        return report;
    }
    if let Err(error) = fill(registry, manifest.as_ref(), inputs, &mut report) {
        report.state = InstallState::Unknown;
        report.summary =
            "LogiControl cannot tell whether the force-feedback provider is installed, because the registry could not be read."
                .to_owned();
        report.details.push(error.to_string());
    }
    report
}

fn fill(
    registry: &dyn Registry,
    manifest: Option<&Manifest>,
    inputs: &StatusInputs<'_>,
    report: &mut StatusReport,
) -> Result<(), RegistryError> {
    let ownership = |key: &KeyLocation, name: &str, current: Option<&RegValue>, stale: bool| {
        let Some(current) = current else {
            return Ownership::Absent;
        };
        match manifest.and_then(|m| m.owned(key, name)) {
            Some(owned) if &owned.value == current => Ownership::Ours,
            Some(_) => Ownership::Modified,
            None if stale => Ownership::StaleLogicontrol,
            None => Ownership::UnmanagedLogicontrol,
        }
    };

    for (view, architecture) in [(View::Bits64, "x64"), (View::Bits32, "x86")] {
        let key = plan::com_class_key(view).child(plan::IN_PROC_SERVER_32);
        let dll = registry
            .read_value(&key, plan::DEFAULT)?
            .map(|d| d.display_data());
        let threading = registry
            .read_value(&key, plan::THREADING_MODEL)?
            .map(|t| t.display_data());
        let check = dll.as_deref().map(|d| (inputs.check_dll)(d));
        let stale = check.as_ref().is_some_and(|c| !c.exists);
        let owner = ownership(
            &key,
            plan::DEFAULT,
            dll.clone().map(RegValue::string).as_ref(),
            stale,
        );
        let expected = inputs.expected_dlls.as_ref().map(|(x64, x86)| {
            if view == View::Bits64 {
                x64.clone()
            } else {
                x86.clone()
            }
        });
        let machine_ok = check
            .as_ref()
            .is_some_and(|c| c.exists && c.machine.as_deref() == Some(architecture));
        let ready = owner == Ownership::Ours
            && machine_ok
            && threading.as_deref() == Some(pr::COM_THREADING_MODEL);
        let bitness = if view == View::Bits64 { "64" } else { "32" };
        let path = dll.clone().unwrap_or_default();
        let summary = match (&owner, &check) {
            (Ownership::Absent, _) => {
                format!("{bitness}-bit games: the provider is not registered.")
            }
            (_, Some(check)) if !check.exists => format!(
                "{bitness}-bit games: the provider is registered at {path}, but that file no longer exists."
            ),
            (Ownership::Ours, _) if !machine_ok => format!(
                "{bitness}-bit games: {path} is registered, but it is not an {architecture} DLL."
            ),
            (Ownership::Ours, _) if !ready => format!(
                "{bitness}-bit games: the provider registration at {path} was changed and needs repair."
            ),
            (Ownership::Ours, _) => {
                format!("{bitness}-bit games: ready (using {path}).")
            }
            (Ownership::Modified, _) => format!(
                "{bitness}-bit games: the registration was changed after installation and now names {path}."
            ),
            _ => format!(
                "{bitness}-bit games: LogiControl's provider is registered at {path}, but not by this installer (probably the old development script)."
            ),
        };
        if matches!(
            owner,
            Ownership::UnmanagedLogicontrol | Ownership::StaleLogicontrol
        ) {
            report.foreign.push(ForeignEntry {
                kind: ForeignKind::ComServer,
                key: key.clone(),
                current: path.clone(),
                stale,
                explanation: if stale {
                    format!(
                        "An old LogiControl registration for {bitness}-bit games points at {path}, which no longer exists. Installing replaces it; it is backed up first and put back on uninstall."
                    )
                } else {
                    format!(
                        "LogiControl's provider for {bitness}-bit games is already registered to {path} by something other than this installer (probably the old development script). Installing replaces it after you agree; it is backed up first and put back on uninstall."
                    )
                },
            });
        }
        report.architectures.push(ArchitectureStatus {
            architecture,
            view,
            key,
            registered_dll: dll,
            threading_model: threading,
            ownership: owner,
            dll_check: check,
            expected_dll: expected,
            ready,
            summary,
        });
    }

    let live_unmanaged_server = report
        .architectures
        .iter()
        .any(|a| a.ownership == Ownership::UnmanagedLogicontrol);
    let reference = Plan::new("", "");
    let ours = RegValue::string(pr::PROVIDER_CLSID_STRING);
    for product in pr::SUPPORTED_PRODUCT_IDS {
        let (model, also_used_by) = wheel_names(product);
        let mut hives = Vec::new();
        for hive in plan::OEM_HIVES {
            let key = plan::force_feedback_key(hive, product);
            let clsid = registry.read_value(&key, plan::CLSID)?;
            let owner = match &clsid {
                Some(value) if *value != ours => Ownership::Other,
                other => ownership(&key, plan::CLSID, other.as_ref(), !live_unmanaged_server),
            };
            let root = plan::oem_root(hive, product);
            let mut mismatched_values = 0;
            for (planned_key, value) in reference.values() {
                if planned_key.is_within(&root)
                    && registry.read_value(planned_key, value.name)?.as_ref() != Some(&value.value)
                {
                    mismatched_values += 1;
                }
            }
            let effects = plan::effects_key(hive, product);
            let foreign_effects: Vec<String> = registry
                .subkeys(&effects)?
                .into_iter()
                .filter(|name| {
                    !pr::EFFECT_REGISTRATIONS
                        .iter()
                        .any(|e| e.guid_string.eq_ignore_ascii_case(name))
                })
                .collect();
            let clsid_text = clsid.as_ref().map(RegValue::display_data);
            match owner {
                Ownership::Other => report.foreign.push(ForeignEntry {
                    kind: ForeignKind::WheelProvider,
                    key: key.clone(),
                    current: clsid_text.clone().unwrap_or_default(),
                    stale: false,
                    explanation: format!(
                        "Force feedback for the {model} ({}) is currently handled by another provider (CLSID {}). Installing replaces it after you agree; it is backed up first and put back on uninstall.",
                        hive_words(hive),
                        clsid_text.clone().unwrap_or_default()
                    ),
                }),
                Ownership::UnmanagedLogicontrol | Ownership::StaleLogicontrol => {
                    report.foreign.push(ForeignEntry {
                        kind: ForeignKind::WheelProvider,
                        key: key.clone(),
                        current: clsid_text.clone().unwrap_or_default(),
                        stale: owner == Ownership::StaleLogicontrol,
                        explanation: format!(
                            "The {model} ({}) is set up for LogiControl's provider, but not by this installer. Installing takes it over; the current entries are backed up first and put back on uninstall.",
                            hive_words(hive)
                        ),
                    });
                }
                _ => {}
            }
            if !foreign_effects.is_empty() {
                report.foreign.push(ForeignEntry {
                    kind: ForeignKind::UnknownEffects,
                    key: effects.clone(),
                    current: foreign_effects.join(", "),
                    stale: false,
                    explanation: format!(
                        "The {model} ({}) lists force-feedback effects LogiControl does not provide ({}). Installing removes them after you agree; they are backed up first and put back on uninstall.",
                        hive_words(hive),
                        foreign_effects.join(", ")
                    ),
                });
            }
            hives.push(HiveStatus {
                hive,
                key,
                clsid: clsid_text,
                ownership: owner,
                mismatched_values,
                foreign_effects,
            });
        }
        let ready = hives.iter().all(|h| {
            h.ownership == Ownership::Ours
                && h.mismatched_values == 0
                && h.foreign_effects.is_empty()
        });
        report.wheels.push(WheelStatus {
            product_id: format!("{product:04X}"),
            model,
            also_used_by,
            hives,
            ready,
        });
    }

    decide(manifest, report);
    Ok(())
}

fn hive_words(hive: Hive) -> &'static str {
    match hive {
        Hive::LocalMachine => "all users",
        Hive::CurrentUser => "this user account",
    }
}

fn decide(manifest: Option<&Manifest>, report: &mut StatusReport) {
    let live_foreign: Vec<&ForeignEntry> = report.foreign.iter().filter(|f| !f.stale).collect();
    let anything_present = report
        .architectures
        .iter()
        .any(|a| a.ownership != Ownership::Absent)
        || report
            .wheels
            .iter()
            .flat_map(|w| &w.hives)
            .any(|h| h.ownership != Ownership::Absent);
    if !live_foreign.is_empty() {
        report.state = InstallState::ForeignProvider;
        report.install_needs_confirmation = true;
        report.summary = "Another force-feedback registration is in the way; installing LogiControl's provider will replace it after you confirm, and uninstalling puts it back.".to_owned();
        let details: Vec<String> = live_foreign.iter().map(|f| f.explanation.clone()).collect();
        report.details.extend(details);
        return;
    }
    let Some(manifest) = manifest else {
        if anything_present {
            report.state = InstallState::NeedsRepair;
            report.summary = "An old LogiControl force-feedback registration whose files no longer exist is present; installing will replace it.".to_owned();
            let details: Vec<String> = report
                .foreign
                .iter()
                .map(|f| f.explanation.clone())
                .collect();
            report.details.extend(details);
        } else {
            report.state = InstallState::NotInstalled;
            report.summary = "The LogiControl force-feedback provider is not installed.".to_owned();
        }
        return;
    };
    let mut problems = Vec::new();
    if manifest.state == ManifestState::Pending {
        problems.push(
            "The last installation did not finish; installing again completes it.".to_owned(),
        );
    }
    for arch in &report.architectures {
        if !arch.ready {
            problems.push(arch.summary.clone());
        }
        if let (Some(expected), Some(registered)) = (&arch.expected_dll, &arch.registered_dll)
            && !expected.eq_ignore_ascii_case(registered)
        {
            problems.push(format!(
                "The {} provider is registered at {registered}, but this copy of LogiControl has it at {expected} (the app folder was probably moved or updated).",
                arch.architecture
            ));
        }
    }
    for wheel in &report.wheels {
        if !wheel.ready {
            problems.push(format!(
                "Force-feedback entries for the {} ({}) are missing or were changed.",
                wheel.model, wheel.product_id
            ));
        }
    }
    if problems.is_empty() {
        report.state = InstallState::Installed;
        report.summary = "The LogiControl force-feedback provider is installed for 64-bit and 32-bit games and all four wheel modes.".to_owned();
    } else {
        report.state = InstallState::NeedsRepair;
        report.summary =
            "The LogiControl force-feedback provider is installed but needs repair.".to_owned();
        report.details.extend(problems);
    }
}
