// SPDX-License-Identifier: GPL-3.0-or-later

//! The force-feedback provider card and the setup details.

use super::*;

pub(super) fn line(key: impl AsRef<str>, label: &str, value: &str, ok: bool) -> ProviderLine {
    ProviderLine {
        key: ss(key),
        label: ss(label),
        value: ss(value),
        ok,
    }
}

pub(super) fn sentences(prefix: &str, texts: &[String]) -> Vec<ProviderLine> {
    texts
        .iter()
        .enumerate()
        .map(|(i, t)| line(format!("{prefix}{i}"), "", t, false))
        .collect()
}

/// The provider card (Overview) and the provider section (Settings).
pub fn provider(s: &AppState) -> ProviderView {
    let p = &s.provider;
    let info = p.status.as_ref();
    let state = info.map(|i| i.state);
    let (status, title, detail) = match state {
        None => (
            ProviderStatus::Checking,
            strings::PROVIDER_CHECKING.to_owned(),
            String::new(),
        ),
        Some(ProviderState::NotInstalled) => (
            ProviderStatus::NotInstalled,
            strings::PROVIDER_NOT_INSTALLED_TITLE.to_owned(),
            format!(
                "{} {}",
                strings::PROVIDER_INTRO,
                strings::PROVIDER_PERMISSION
            ),
        ),
        Some(ProviderState::Installed) => (
            ProviderStatus::Installed,
            strings::PROVIDER_INSTALLED_TITLE.to_owned(),
            strings::PROVIDER_INSTALLED_DETAIL.to_owned(),
        ),
        Some(ProviderState::NeedsRepair) => (
            ProviderStatus::NeedsRepair,
            strings::PROVIDER_REPAIR_TITLE.to_owned(),
            strings::PROVIDER_REPAIR_DETAIL.to_owned(),
        ),
        Some(ProviderState::ForeignProvider) => (
            ProviderStatus::Foreign,
            strings::PROVIDER_FOREIGN_TITLE.to_owned(),
            strings::PROVIDER_FOREIGN_DETAIL.to_owned(),
        ),
        Some(ProviderState::Unknown) => (
            ProviderStatus::Unknown,
            strings::PROVIDER_UNKNOWN_TITLE.to_owned(),
            strings::PROVIDER_UNKNOWN_DETAIL.to_owned(),
        ),
    };
    let mut lines = Vec::new();
    if let Some(info) = info {
        for a in &info.architectures {
            let label = if a.bits == 32 {
                strings::PROVIDER_BITS_32
            } else {
                strings::PROVIDER_BITS_64
            };
            let value = if a.ready {
                strings::PROVIDER_READY
            } else {
                strings::PROVIDER_NOT_READY
            };
            lines.push(line(format!("arch-{}", a.bits), label, value, a.ready));
        }
        for w in &info.wheels {
            let value = if w.ready {
                strings::PROVIDER_READY
            } else {
                strings::PROVIDER_NOT_READY
            };
            lines.push(line(
                format!("wheel-{}", w.product_id),
                &strings::provider_wheel(&w.model, &w.product_id),
                value,
                w.ready,
            ));
        }
    }
    // Why repair is needed / what is in the way / the read error: the tool's
    // own sentences, preceded by its summary when the state is unusual.
    let reasons = match info {
        Some(i) if i.state == ProviderState::ForeignProvider => sentences("reason-", &i.foreign),
        Some(i) if matches!(i.state, ProviderState::NeedsRepair | ProviderState::Unknown) => {
            // The headline already says "needs repair"; the summary adds
            // something only when the status could not be read.
            let mut all = if i.state == ProviderState::Unknown {
                vec![i.summary.clone()]
            } else {
                Vec::new()
            };
            all.extend(i.details.iter().cloned());
            all.retain(|t| !t.is_empty());
            sentences("reason-", &all)
        }
        _ => Vec::new(),
    };
    let running = p.running.is_some();
    let allowed = |a| !running && reduce::action_allowed(s, a);
    let result = setup_result(p);
    ProviderView {
        status,
        title: ss(title),
        detail: ss(detail),
        leads: matches!(
            state,
            Some(
                ProviderState::NotInstalled
                    | ProviderState::NeedsRepair
                    | ProviderState::ForeignProvider
                    | ProviderState::Unknown
            )
        ),
        lines,
        reasons,
        busy: running,
        busy_text: ss(if running {
            strings::PROVIDER_RUNNING
        } else {
            ""
        }),
        can_install: allowed(SetupAction::Install),
        can_repair: allowed(SetupAction::Repair),
        can_replace: allowed(SetupAction::Replace),
        can_uninstall: allowed(SetupAction::Uninstall),
        can_retry: state == Some(ProviderState::Unknown) && !p.reading,
        details_open: p.details_open,
        has_result: result.has_result,
        result_action: result.action,
        result_text: result.text,
        result_kind: result.kind,
        result_next_step: result.next_step,
        change_groups: result.groups,
        change_items: result.items,
        changes_note: result.note,
        files: result.files,
        conflicts: result.conflicts,
        log_text: result.log,
        log_expanded: p.log_expanded,
    }
}

/// The last setup run as the details view shows it.
#[derive(Default)]
pub(super) struct SetupResultView {
    has_result: bool,
    action: SharedString,
    text: SharedString,
    kind: MessageKind,
    next_step: SharedString,
    groups: Vec<ChangeGroupRow>,
    items: Vec<ChangeItemRow>,
    note: SharedString,
    files: Vec<ProviderLine>,
    conflicts: Vec<ProviderLine>,
    log: SharedString,
}

/// Builds the details view of the last setup run from the tool's
/// structured result: outcome, change groups (with items for open groups),
/// file locations, conflicts, and the raw messages only as the log.
pub(super) fn setup_result(p: &st::ProviderFlow) -> SetupResultView {
    let Some((action, outcome)) = &p.last else {
        return SetupResultView::default();
    };
    let (kind, text) = strings::setup_headline(*action, outcome);
    let mut view = SetupResultView {
        has_result: true,
        action: ss(strings::setup_action_name(*action)),
        text: ss(text),
        kind: kind.into(),
        next_step: ss(strings::setup_next_step(outcome).unwrap_or("")),
        log: ss(strings::setup_details(outcome).join("\n")),
        ..SetupResultView::default()
    };
    let crate::provider::SetupOutcome::Finished(report) = outcome else {
        return view;
    };
    for group in ChangeGroup::ALL {
        let changes: Vec<_> = report.changes_in(group).collect();
        if changes.is_empty() {
            continue;
        }
        let expanded = p.open_groups.contains(&group);
        view.groups.push(ChangeGroupRow {
            key: ss(group.key()),
            title: ss(strings::change_group_title(group)),
            count_text: ss(strings::entry_count(changes.len())),
            expanded,
        });
        if expanded {
            view.items.extend(changes.iter().enumerate().map(|(i, c)| {
                ChangeItemRow {
                    key: ss(format!("{}-{i}", group.key())),
                    group: ss(group.key()),
                    location: ss(c.key.to_string()),
                    name: ss(c
                        .name
                        .as_deref()
                        .map_or_else(|| strings::WHOLE_KEY.to_owned(), strings::value_name)),
                    note: ss(c.reason.as_deref().unwrap_or("")),
                }
            }));
        }
    }
    if report.changes_omitted > 0 {
        view.note = ss(strings::changes_omitted(report.changes_omitted));
    }
    let files = [
        ("backup", strings::SETUP_LABEL_BACKUP, &report.backup),
        ("record", strings::SETUP_LABEL_RECORD, &report.manifest),
        ("dll-64", strings::SETUP_LABEL_DLL_64, &report.x64_dll),
        ("dll-32", strings::SETUP_LABEL_DLL_32, &report.x86_dll),
    ];
    view.files = files
        .into_iter()
        .filter_map(|(key, label, value)| {
            value
                .as_deref()
                .filter(|v| !v.is_empty())
                .map(|v| line(key, label, v, false))
        })
        .collect();
    let label = if report.exit == crate::provider::SetupExit::Success {
        strings::SETUP_REPLACED
    } else {
        strings::SETUP_IN_THE_WAY
    };
    view.conflicts = report
        .conflicts
        .iter()
        .filter(|c| !c.explanation.is_empty())
        .enumerate()
        .map(|(i, c)| line(format!("conflict-{i}"), label, &c.explanation, false))
        .collect();
    view
}
