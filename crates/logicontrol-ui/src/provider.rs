// SPDX-License-Identifier: GPL-3.0-or-later

//! The DirectInput force-feedback provider as the control panel sees it:
//! plain data for the state model, converted from `logicontrol-setup`'s
//! read-only [`StatusReport`] and from the result document the elevated
//! setup tool writes. No I/O here; the host reads the status and runs the
//! tool (see [`crate::host::setup`]).

use logicontrol_setup::status::{InstallState, StatusReport};
use serde::Deserialize;

/// Which of the five provider states to show.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum ProviderState {
    /// Nothing registered: the first-run card leads the Overview.
    NotInstalled,
    Installed,
    /// Ours, but something is missing, moved or changed. Repair fixes it.
    NeedsRepair,
    /// Another provider is registered for the wheels; replacing it needs an
    /// explicit confirmation (it is backed up and restored on uninstall).
    ForeignProvider,
    /// The status could not be read; the reason is shown with a Retry.
    Unknown,
}

/// One DLL architecture: 64-bit games use the x64 entry, 32-bit games x86.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct ArchitectureLine {
    /// 64 or 32.
    pub bits: u8,
    pub ready: bool,
    /// The tool's sentence for this architecture.
    pub summary: String,
}

/// One wheel presentation (native USB product ID).
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct WheelLine {
    /// e.g. "Driving Force GT".
    pub model: String,
    /// Upper-case hex, e.g. "C29A".
    pub product_id: String,
    pub ready: bool,
}

/// What the status reader found.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct ProviderInfo {
    pub state: ProviderState,
    /// One sentence from the tool (shown as detail, not as the headline).
    pub summary: String,
    /// Further sentences: why repair is needed, what is in the way, or the
    /// read error.
    pub details: Vec<String>,
    pub architectures: Vec<ArchitectureLine>,
    pub wheels: Vec<WheelLine>,
    /// Plain explanations of the registrations that would be replaced.
    pub foreign: Vec<String>,
}

impl ProviderInfo {
    /// Converts the setup library's report.
    pub fn from_report(report: &StatusReport) -> Self {
        let state = match report.state {
            InstallState::NotInstalled => ProviderState::NotInstalled,
            InstallState::Installed => ProviderState::Installed,
            InstallState::NeedsRepair => ProviderState::NeedsRepair,
            InstallState::ForeignProvider => ProviderState::ForeignProvider,
            InstallState::Unknown => ProviderState::Unknown,
        };
        Self {
            state,
            summary: report.summary.clone(),
            details: report.details.clone(),
            architectures: report
                .architectures
                .iter()
                .map(|a| ArchitectureLine {
                    bits: if a.architecture == "x86" { 32 } else { 64 },
                    ready: a.ready,
                    summary: a.summary.clone(),
                })
                .collect(),
            wheels: report
                .wheels
                .iter()
                .map(|w| WheelLine {
                    model: w.model.to_owned(),
                    product_id: w.product_id.clone(),
                    ready: w.ready,
                })
                .collect(),
            foreign: report
                .foreign
                .iter()
                .filter(|f| !f.stale)
                .map(|f| f.explanation.clone())
                .collect(),
        }
    }

    /// A report in state [`ProviderState::Unknown`] with `error` as its detail.
    pub fn unknown(summary: &str, error: String) -> Self {
        Self {
            state: ProviderState::Unknown,
            summary: summary.to_owned(),
            details: vec![error],
            architectures: Vec::new(),
            wheels: Vec::new(),
            foreign: Vec::new(),
        }
    }
}

/// A setup action the user can start.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum SetupAction {
    Install,
    Repair,
    /// Install over another provider (`--replace-existing-provider`).
    Replace,
    Uninstall,
}

impl SetupAction {
    /// The verb and flags passed to the setup tool (before `--quiet` and
    /// `--result-file`).
    pub const fn args(self) -> &'static [&'static str] {
        match self {
            Self::Install => &["install"],
            Self::Repair => &["repair"],
            Self::Replace => &["install", "--replace-existing-provider"],
            Self::Uninstall => &["uninstall"],
        }
    }
}

/// The tool's exit codes (`logicontrol_setup::cli::Outcome`), plus anything else.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum SetupExit {
    Success,
    Failure,
    UsageError,
    /// Started without elevation. Nothing changed.
    NotElevated,
    /// Another provider is registered and `--replace-existing-provider` was
    /// not given. Nothing changed.
    Conflict,
    /// A provider DLL is missing or wrong. Nothing changed.
    ValidationError,
    /// A write failed and everything was undone.
    RolledBack,
    /// A write failed and undoing failed too.
    RollbackFailed,
    /// Installation record missing or damaged. Nothing changed.
    StateError,
    /// Any other process exit code.
    Other(i64),
}

impl SetupExit {
    pub fn from_code(code: i64) -> Self {
        match code {
            0 => Self::Success,
            1 => Self::Failure,
            2 => Self::UsageError,
            3 => Self::NotElevated,
            4 => Self::Conflict,
            5 => Self::ValidationError,
            6 => Self::RolledBack,
            7 => Self::RollbackFailed,
            8 => Self::StateError,
            other => Self::Other(other),
        }
    }
}

/// The parts of the tool's result document the control panel uses.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct SetupReport {
    pub exit: SetupExit,
    /// One sentence for the user.
    pub summary: String,
    /// Further sentences for the details expander.
    pub messages: Vec<String>,
}

/// How a setup run ended.
#[derive(Clone, Eq, PartialEq, Debug)]
pub enum SetupOutcome {
    /// The tool ran and wrote its result document.
    Finished(SetupReport),
    /// The user declined the Windows permission prompt. A normal outcome.
    Declined,
    /// No setup executable next to the control panel.
    NotFound { searched: Vec<String> },
    /// Windows could not start the tool.
    LaunchFailed(String),
    /// The tool ran but left no readable result document.
    NoResult {
        exit_code: Option<i64>,
        error: String,
    },
}

/// `format` of the result document.
pub const RESULT_FORMAT: &str = "logicontrol-setup.result";
/// The largest result document read (the real one is a few kilobytes).
pub const MAX_RESULT_BYTES: u64 = 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResultDocument {
    format: String,
    format_version: u32,
    exit_code: i64,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    messages: Vec<String>,
}

/// Parses a result document; the error is a technical sentence.
pub fn parse_result(bytes: &[u8]) -> Result<SetupReport, String> {
    let doc: ResultDocument =
        serde_json::from_slice(bytes).map_err(|e| format!("unreadable result document: {e}"))?;
    if doc.format != RESULT_FORMAT || doc.format_version != 1 {
        return Err(format!(
            "unexpected result document format {} version {}",
            doc.format, doc.format_version
        ));
    }
    Ok(SetupReport {
        exit: SetupExit::from_code(doc.exit_code),
        summary: doc.summary,
        messages: doc.messages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use logicontrol_setup::status;

    #[test]
    fn exit_codes_map_to_outcomes() {
        assert_eq!(SetupExit::from_code(0), SetupExit::Success);
        assert_eq!(SetupExit::from_code(3), SetupExit::NotElevated);
        assert_eq!(SetupExit::from_code(4), SetupExit::Conflict);
        assert_eq!(SetupExit::from_code(8), SetupExit::StateError);
        assert_eq!(SetupExit::from_code(-5), SetupExit::Other(-5));
    }

    #[test]
    fn result_document_parses_and_rejects_other_formats() {
        let doc = br#"{"format":"logicontrol-setup.result","formatVersion":1,"command":"install",
            "outcome":"success","exitCode":0,"summary":"Done.","messages":["A.","B."],"changes":[]}"#;
        let report = parse_result(doc).unwrap();
        assert_eq!(report.exit, SetupExit::Success);
        assert_eq!(report.messages, vec!["A.", "B."]);
        assert!(parse_result(b"{}").is_err());
        assert!(parse_result(b"not json").is_err());
        assert!(parse_result(br#"{"format":"other","formatVersion":1,"exitCode":0}"#).is_err());
    }

    #[test]
    fn unknown_report_converts() {
        let report = status::unknown("Cannot tell.", "registry error".into());
        let info = ProviderInfo::from_report(&report);
        assert_eq!(info.state, ProviderState::Unknown);
        assert_eq!(info.details, vec!["registry error"]);
    }

    #[test]
    fn replace_passes_the_replace_flag() {
        assert_eq!(
            SetupAction::Replace.args(),
            ["install", "--replace-existing-provider"]
        );
        assert_eq!(SetupAction::Repair.args(), ["repair"]);
    }
}
