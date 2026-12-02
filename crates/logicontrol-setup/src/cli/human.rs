// SPDX-License-Identifier: GPL-3.0-or-later

//! The human-readable output: what the command did, or the plan.

use super::result::{CommandResult, Outcome};
use crate::plan;
use crate::registry::display_value_name;
use std::io::Write;

/// Prints `result` for a person: to `out` on success, otherwise to `err`.
/// A plan (only `plan` produces one) is printed key by key; `verbose` adds
/// every registry change.
pub(super) fn print_human(
    result: &CommandResult,
    verbose: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) {
    let stream: &mut dyn Write = if result.outcome == Outcome::Success {
        out
    } else {
        err
    };
    if let Some(plan) = &result.plan {
        let _ = writeln!(stream, "{}", result.summary);
        let _ = writeln!(stream, "Provider CLSID {}", plan.clsid);
        for message in &result.messages {
            let _ = writeln!(stream, "{message}");
        }
        let mut section = None;
        for key in &plan.keys {
            if section != Some(key.section) {
                section = Some(key.section);
                let title = match key.section {
                    plan::Section::Com => {
                        "COM class (64-bit view for x64 games, 32-bit view for x86 games)"
                    }
                    plan::Section::OemForceFeedback => {
                        "Force feedback per wheel mode (HKLM and HKCU)"
                    }
                    plan::Section::Axes => "Steering axis per wheel mode (HKLM and HKCU)",
                };
                let _ = writeln!(stream, "\n== {title} ==");
            }
            let _ = writeln!(stream, "{}", key.key);
            for value in &key.values {
                let _ = writeln!(
                    stream,
                    "    {:<16} {:<10} {}",
                    display_value_name(value.name),
                    value.value.type_name(),
                    value.value.display_data()
                );
            }
        }
        let _ = writeln!(
            stream,
            "\nBefore writing, install saves the current data (or absence) of every value above, whether each of the {} keys on these paths exists, and any effect subkeys of another provider under the 8 Effects keys. Keys that did not exist are created and removed again by uninstall once empty.",
            plan.backup.key_existence.len()
        );
        return;
    }
    let _ = writeln!(stream, "{}", result.summary);
    for message in &result.messages {
        let _ = writeln!(stream, "  {message}");
    }
    if let Some(report) = &result.status {
        for arch in &report.architectures {
            let _ = writeln!(stream, "  {}", arch.summary);
        }
        for wheel in &report.wheels {
            let _ = writeln!(
                stream,
                "  {} ({}): {}",
                wheel.model,
                wheel.product_id,
                if wheel.ready { "ready" } else { "not ready" }
            );
        }
        let _ = writeln!(stream, "  Installation record: {}", report.manifest.path);
    }
    if verbose && !result.changes.is_empty() {
        let _ = writeln!(stream, "Every change:");
        for change in &result.changes {
            let name = change
                .name
                .as_deref()
                .map(|n| format!(" {}", display_value_name(n)))
                .unwrap_or_default();
            let value = change
                .value
                .as_ref()
                .map(|v| format!(" = {} {}", v.type_name(), v.display_data()))
                .unwrap_or_default();
            let reason = change
                .reason
                .as_deref()
                .map(|r| format!(" ({r})"))
                .unwrap_or_default();
            let _ = writeln!(
                stream,
                "  {} {}{name}{value}{reason}",
                change.action, change.key
            );
        }
    }
    for error in &result.errors {
        let _ = writeln!(stream, "  error: {error}");
    }
}
