// SPDX-License-Identifier: GPL-3.0-or-later

//! The DirectInput force-feedback provider as the control panel sees it:
//! plain data for the state model, converted from `logicontrol-setup`'s
//! read-only [`StatusReport`] and from the result document the elevated
//! setup tool writes. No I/O here; the host reads the status and runs the
//! tool (see [`crate::host::setup`]).

use logicontrol_setup::status::{InstallState, StatusReport};
pub use logicontrol_setup::value::KeyLocation;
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

/// What one registry change in the result document did
/// (`logicontrol_setup::cli::Change::action`).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChangeAction {
    WroteValue,
    CreatedKey,
    RemovedForeignEffect,
    RestoredValue,
    RemovedValue,
    ValueAlreadyGone,
    LeftValueAlone,
    RestoredSubtree,
    LeftSubtreeAlone,
    DeletedKey,
    KeyAlreadyGone,
    LeftKeyAlone,
    /// An action this version does not know (a newer tool).
    #[serde(other)]
    Other,
}

/// How the details view groups changes, in display order.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug)]
pub enum ChangeGroup {
    /// Values written and keys created.
    Written,
    /// Values, keys and other providers' effects removed.
    Removed,
    /// Entries put back from the backup.
    Restored,
    /// Entries changed by someone else since installation, kept as they are.
    LeftAlone,
    /// Entries that were already gone.
    AlreadyGone,
    /// Actions this version does not know.
    Other,
}

impl ChangeGroup {
    /// Every group, in display order.
    pub const ALL: [ChangeGroup; 6] = [
        ChangeGroup::Written,
        ChangeGroup::Removed,
        ChangeGroup::Restored,
        ChangeGroup::LeftAlone,
        ChangeGroup::AlreadyGone,
        ChangeGroup::Other,
    ];

    /// Stable key for list models and events.
    pub const fn key(self) -> &'static str {
        match self {
            ChangeGroup::Written => "written",
            ChangeGroup::Removed => "removed",
            ChangeGroup::Restored => "restored",
            ChangeGroup::LeftAlone => "left-alone",
            ChangeGroup::AlreadyGone => "already-gone",
            ChangeGroup::Other => "other",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|g| g.key() == key)
    }
}

impl ChangeAction {
    pub const fn group(self) -> ChangeGroup {
        match self {
            ChangeAction::WroteValue | ChangeAction::CreatedKey => ChangeGroup::Written,
            ChangeAction::RemovedForeignEffect
            | ChangeAction::RemovedValue
            | ChangeAction::DeletedKey => ChangeGroup::Removed,
            ChangeAction::RestoredValue | ChangeAction::RestoredSubtree => ChangeGroup::Restored,
            ChangeAction::LeftValueAlone
            | ChangeAction::LeftSubtreeAlone
            | ChangeAction::LeftKeyAlone => ChangeGroup::LeftAlone,
            ChangeAction::ValueAlreadyGone | ChangeAction::KeyAlreadyGone => {
                ChangeGroup::AlreadyGone
            }
            ChangeAction::Other => ChangeGroup::Other,
        }
    }
}

/// One registry change (or deliberate non-change) the tool reported.
#[derive(Clone, Eq, PartialEq, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupChange {
    pub action: ChangeAction,
    pub key: KeyLocation,
    /// Value name for value changes (`""` is the default value).
    #[serde(default)]
    pub name: Option<String>,
    /// Why something was left alone, when it was.
    #[serde(default)]
    pub reason: Option<String>,
}

/// A registration the tool found in its way (refused, or replaced).
#[derive(Clone, Eq, PartialEq, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupConflict {
    #[serde(default)]
    pub stale: bool,
    /// The tool's plain sentence.
    #[serde(default)]
    pub explanation: String,
}

/// Most changes kept from one result document; the rest are counted only.
pub const MAX_RESULT_CHANGES: usize = 512;
/// Most conflicts, messages and errors kept from one result document.
pub const MAX_RESULT_LINES: usize = 64;
/// Longest kept text field of a result document, in bytes.
pub const MAX_RESULT_TEXT: usize = 4096;

/// The parts of the tool's result document the control panel uses.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct SetupReport {
    pub exit: SetupExit,
    /// One sentence for the user.
    pub summary: String,
    /// The tool's further sentences, in order (shown only in the technical log).
    pub messages: Vec<String>,
    /// Every change made or deliberately not made, at most [`MAX_RESULT_CHANGES`].
    pub changes: Vec<SetupChange>,
    /// Changes reported beyond [`MAX_RESULT_CHANGES`] (counted, not listed).
    pub changes_omitted: usize,
    /// Registrations that were in the way.
    pub conflicts: Vec<SetupConflict>,
    /// Where the tool saved the earlier state.
    pub backup: Option<String>,
    /// The installation record.
    pub manifest: Option<String>,
    /// The DLLs the tool registered (install and repair).
    pub x64_dll: Option<String>,
    pub x86_dll: Option<String>,
    /// Technical error details.
    pub errors: Vec<String>,
}

impl SetupReport {
    /// A report with only an exit, a summary and the tool's messages.
    pub fn new(exit: SetupExit, summary: impl Into<String>, messages: Vec<String>) -> Self {
        Self {
            exit,
            summary: summary.into(),
            messages,
            changes: Vec::new(),
            changes_omitted: 0,
            conflicts: Vec::new(),
            backup: None,
            manifest: None,
            x64_dll: None,
            x86_dll: None,
            errors: Vec::new(),
        }
    }

    /// The changes of `group`, in the tool's order.
    pub fn changes_in(&self, group: ChangeGroup) -> impl Iterator<Item = &SetupChange> {
        self.changes
            .iter()
            .filter(move |c| c.action.group() == group)
    }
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
    #[serde(default)]
    changes: Vec<SetupChange>,
    #[serde(default)]
    conflicts: Vec<SetupConflict>,
    #[serde(default)]
    backup: Option<String>,
    #[serde(default)]
    manifest: Option<String>,
    #[serde(default)]
    x64_dll: Option<String>,
    #[serde(default)]
    x86_dll: Option<String>,
    #[serde(default)]
    errors: Vec<String>,
}

/// Cuts `text` to at most [`MAX_RESULT_TEXT`] bytes on a character boundary.
fn bounded(mut text: String) -> String {
    if text.len() > MAX_RESULT_TEXT {
        let mut end = MAX_RESULT_TEXT;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push('…');
    }
    text
}

fn bounded_lines(lines: Vec<String>) -> Vec<String> {
    lines
        .into_iter()
        .take(MAX_RESULT_LINES)
        .map(bounded)
        .collect()
}

/// Parses a result document; the error is a technical sentence. Every list
/// and text is bounded ([`MAX_RESULT_CHANGES`], [`MAX_RESULT_LINES`],
/// [`MAX_RESULT_TEXT`]); the document itself is at most
/// [`MAX_RESULT_BYTES`].
pub fn parse_result(bytes: &[u8]) -> Result<SetupReport, String> {
    let doc: ResultDocument =
        serde_json::from_slice(bytes).map_err(|e| format!("unreadable result document: {e}"))?;
    if doc.format != RESULT_FORMAT || doc.format_version != 1 {
        return Err(format!(
            "unexpected result document format {} version {}",
            doc.format, doc.format_version
        ));
    }
    let changes_omitted = doc.changes.len().saturating_sub(MAX_RESULT_CHANGES);
    let changes = doc
        .changes
        .into_iter()
        .take(MAX_RESULT_CHANGES)
        .map(|c| SetupChange {
            action: c.action,
            key: KeyLocation {
                path: bounded(c.key.path),
                ..c.key
            },
            name: c.name.map(bounded),
            reason: c.reason.map(bounded),
        })
        .collect();
    Ok(SetupReport {
        exit: SetupExit::from_code(doc.exit_code),
        summary: bounded(doc.summary),
        messages: bounded_lines(doc.messages),
        changes,
        changes_omitted,
        conflicts: doc
            .conflicts
            .into_iter()
            .take(MAX_RESULT_LINES)
            .map(|c| SetupConflict {
                stale: c.stale,
                explanation: bounded(c.explanation),
            })
            .collect(),
        backup: doc.backup.map(bounded),
        manifest: doc.manifest.map(bounded),
        x64_dll: doc.x64_dll.map(bounded),
        x86_dll: doc.x86_dll.map(bounded),
        errors: bounded_lines(doc.errors),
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
    fn structured_result_is_read_and_grouped() {
        let doc = br#"{"format":"logicontrol-setup.result","formatVersion":1,"command":"uninstall",
            "outcome":"success","exitCode":0,"summary":"Done.","messages":["A."],
            "backup":"C:\\ProgramData\\LogiControl\\backup-1.json",
            "manifest":"C:\\ProgramData\\LogiControl\\manifest.json",
            "conflicts":[{"kind":"otherProvider","key":{"hive":"HKLM","view":"64-bit","path":"X"},
                "current":"{A}","stale":false,"explanation":"Another provider."}],
            "changes":[
              {"action":"removedValue","key":{"hive":"HKLM","view":"64-bit","path":"Software\\A"},"name":"CLSID"},
              {"action":"restoredValue","key":{"hive":"HKCU","view":"32-bit","path":"Software\\B"},"name":"",
               "value":{"type":"REG_SZ","data":"x"}},
              {"action":"leftKeyAlone","key":{"hive":"HKLM","view":"64-bit","path":"Software\\C"},"reason":"kept"},
              {"action":"deletedKey","key":{"hive":"HKLM","view":"64-bit","path":"Software\\D"}},
              {"action":"somethingNew","key":{"hive":"HKLM","view":"64-bit","path":"Software\\E"}}
            ],"errors":[]}"#;
        let report = parse_result(doc).unwrap();
        assert_eq!(
            report.backup.as_deref(),
            Some(r"C:\ProgramData\LogiControl\backup-1.json")
        );
        assert_eq!(report.conflicts[0].explanation, "Another provider.");
        let count = |g| report.changes_in(g).count();
        assert_eq!(count(ChangeGroup::Removed), 2);
        assert_eq!(count(ChangeGroup::Restored), 1);
        assert_eq!(count(ChangeGroup::LeftAlone), 1);
        assert_eq!(count(ChangeGroup::Other), 1);
        assert_eq!(count(ChangeGroup::Written), 0);
        let left = report.changes_in(ChangeGroup::LeftAlone).next().unwrap();
        assert_eq!(left.reason.as_deref(), Some("kept"));
        for group in ChangeGroup::ALL {
            assert_eq!(ChangeGroup::from_key(group.key()), Some(group));
        }
    }

    #[test]
    fn result_lists_and_texts_are_bounded() {
        let change = r#"{"action":"wroteValue","key":{"hive":"HKLM","view":"64-bit","path":"P"},"name":"N"}"#;
        let changes = vec![change; MAX_RESULT_CHANGES + 3].join(",");
        let long = "é".repeat(MAX_RESULT_TEXT);
        let doc = format!(
            r#"{{"format":"logicontrol-setup.result","formatVersion":1,"exitCode":0,
            "summary":"{long}","changes":[{changes}]}}"#
        );
        let report = parse_result(doc.as_bytes()).unwrap();
        assert_eq!(report.changes.len(), MAX_RESULT_CHANGES);
        assert_eq!(report.changes_omitted, 3);
        assert!(report.summary.len() <= MAX_RESULT_TEXT + '…'.len_utf8());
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
