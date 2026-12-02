// SPDX-License-Identifier: GPL-3.0-or-later

//! The Profiles page and the import preview.

use super::*;

/// One or two upper-case initials for the icon placeholder.
pub fn monogram(name: &str) -> String {
    name.split(|c: char| !c.is_alphanumeric())
        .filter_map(|w| w.chars().next())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect()
}

/// Recent-application search (product name, publisher or executable name,
/// case-insensitive; blank matches everything).
pub fn matches_search(app: &RecentApplicationInfo, search: &str) -> bool {
    let needle = search.trim().to_lowercase();
    needle.is_empty()
        || app.product_name.to_lowercase().contains(&needle)
        || app.publisher.to_lowercase().contains(&needle)
        || document::file_name(&app.executable_path)
            .to_lowercase()
            .contains(&needle)
}

pub(super) fn local_time(t: OffsetDateTime, s: &AppState) -> OffsetDateTime {
    t.to_offset(s.utc_offset)
}

pub(super) fn last_seen(t: OffsetDateTime, s: &AppState) -> String {
    let local = local_time(t, s);
    let today = local_time(s.now, s).date();
    if local.date() == today {
        local
            .format(format_description!("[hour]:[minute]"))
            .map(|t| strings::today_at(&t))
            .unwrap_or_default()
    } else {
        local
            .format(format_description!(
                "[day] [month repr:short], [hour]:[minute]"
            ))
            .unwrap_or_default()
    }
}

pub(super) fn profile_row(p: &GameProfileInfo, dirty: bool, active: bool) -> ProfileRow {
    ProfileRow {
        key: ss(p.id.to_string()),
        name: ss(&p.name),
        publisher: ss(if p.publisher.is_empty() {
            document::file_name(&p.executable_path)
        } else {
            &p.publisher
        }),
        monogram: ss(monogram(if p.product_name.is_empty() {
            &p.name
        } else {
            &p.product_name
        })),
        icon: slint::Image::default(),
        has_icon: false,
        icon_key: ss(&p.executable_path),
        dirty,
        active,
    }
}

pub(super) fn issue_text(kind: ErrorKind, target: FieldTarget) -> &'static str {
    match (kind, target) {
        (ErrorKind::TextTooLong, FieldTarget::Name) => strings::NAME_TOO_LONG,
        (kind, _) => strings::error_kind_text(kind),
    }
}

pub(super) fn profiles(s: &AppState) -> ProfilesView {
    let set = s.profile_set();
    // Loading only for the first set. Switching wheels keeps the page (with
    // empty lists until the new set arrives): replacing it with the loading
    // card destroyed the page, the wheel selector included, and reset the
    // scroll position.
    let content_state = content_base(s).unwrap_or(if s.wheels().is_empty() {
        ContentState::NoWheel
    } else if set.is_none() && !s.workspace.switching {
        ContentState::Loading
    } else {
        ContentState::Ready
    });
    let o = s.overview.as_ref().filter(|_| s.connection.is_connected());
    let edited = s.edited_wheel();
    let editor = s.profile_editor.as_ref();
    let active_exe = o
        .and_then(|o| o.active_executable_path.as_deref())
        .filter(|_| edited.is_some_and(|w| w.is_selected));

    let mut rows: Vec<ProfileRow> = set
        .map(|set| {
            set.profiles
                .iter()
                .map(|p| {
                    let dirty = editor.is_some_and(|e| e.id == Some(p.id) && e.is_dirty());
                    let active =
                        active_exe.is_some_and(|a| a.eq_ignore_ascii_case(&p.executable_path));
                    let mut row = profile_row(p, dirty, active);
                    if let Some(e) = editor.filter(|e| e.id == Some(p.id)) {
                        row.name = ss(&e.draft.name);
                    }
                    row
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some(e) = editor.filter(|e| e.is_new()) {
        rows.push(ProfileRow {
            key: SharedString::default(),
            name: ss(&e.draft.name),
            publisher: ss(&e.draft.publisher),
            monogram: ss(monogram(&e.draft.name)),
            icon: slint::Image::default(),
            has_icon: false,
            icon_key: ss(&e.draft.executable_path),
            dirty: true,
            active: false,
        });
    }
    let selected_index = match editor {
        Some(e) => {
            let key = e.id.map(|id| id.to_string()).unwrap_or_default();
            rows.iter()
                .position(|r| r.key == key.as_str())
                .map_or(-1, |i| i as i32)
        }
        None => -1,
    };

    let issues = reduce::profile_issues(s);
    let field_error = |target: FieldTarget| {
        issues
            .iter()
            .find(|i| reduce::field_target(&i.field) == target)
            .map(|i| issue_text(i.kind, target))
            .unwrap_or("")
    };
    let editor_view = match editor {
        Some(e) => ProfileEditor {
            open: true,
            is_new: e.is_new(),
            name: ss(&e.draft.name),
            name_error: ss(field_error(FieldTarget::Name)),
            executable_path: ss(&e.draft.executable_path),
            executable_error: ss(field_error(FieldTarget::Executable)),
            product_name: ss(&e.draft.product_name),
            publisher: ss(&e.draft.publisher),
            monogram: ss(monogram(if e.draft.product_name.is_empty() {
                &e.draft.name
            } else {
                &e.draft.product_name
            })),
        },
        None => ProfileEditor::default(),
    };
    let editor_status = match editor {
        Some(e) => EditorStatus {
            enabled: editable(s) && set.is_some(),
            dirty: e.is_dirty(),
            busy: matches!(e.save, SaveStatus::Saving(_)),
            apply_on_save: active_exe.is_some_and(|a| {
                !e.draft.executable_path.is_empty()
                    && a.eq_ignore_ascii_case(&e.draft.executable_path)
            }),
            can_save: reduce::can_save_profile(s),
            saved_text: saved_text(&e.save),
            error_text: ss(match &e.save {
                SaveStatus::Failed(t) => t.as_str(),
                _ => field_error(FieldTarget::Settings),
            }),
        },
        None => EditorStatus::default(),
    };

    let has_profile = |path: &str| {
        set.is_some_and(|set| {
            set.profiles
                .iter()
                .any(|p| p.executable_path.eq_ignore_ascii_case(path))
        })
    };
    let recent_apps: Vec<RecentAppRow> = s
        .workspace
        .recent
        .iter()
        .filter(|a| matches_search(a, &s.workspace.recent_search))
        .map(|a| RecentAppRow {
            key: ss(&a.executable_path),
            product_name: ss(if a.product_name.is_empty() {
                document::file_name(&a.executable_path)
            } else {
                &a.product_name
            }),
            publisher: ss(&a.publisher),
            executable_name: ss(document::file_name(&a.executable_path)),
            last_seen: ss(last_seen(a.last_seen_at, s)),
            monogram: ss(monogram(&a.product_name)),
            icon: slint::Image::default(),
            has_icon: false,
            icon_key: ss(&a.executable_path),
            has_profile: has_profile(&a.executable_path),
        })
        .collect();
    let recent_selected_index = s
        .workspace
        .recent_selected
        .as_deref()
        .and_then(|k| recent_apps.iter().position(|r| r.key == k))
        .map_or(-1, |i| i as i32);

    let (import_preview, import_entries) = import(s);
    ProfilesView {
        content_state,
        wheel_names: s.wheels().iter().map(|w| ss(&w.display_name)).collect(),
        wheel_index: s
            .workspace
            .wheel
            .and_then(|id| s.wheels().iter().position(|w| w.configuration_id == id))
            .map_or(-1, |i| i as i32),
        wheel_detail: ss(if edited.is_some_and(|w| w.device_id.is_none()) {
            strings::PROFILE_WHEEL_DISCONNECTED
        } else {
            strings::PROFILE_WHEEL_DETAIL
        }),
        profiles: rows,
        selected_index,
        editor: editor_view,
        tuning: tuning(&editor.map(|e| e.draft.settings).unwrap_or_default()),
        limits: limits(edited),
        editor_status,
        advanced_expanded: s.preferences.advanced_expanded,
        recent_apps,
        recent_search: ss(&s.workspace.recent_search),
        recent_selected_index,
        export_include_paths: s.preferences.export_include_paths,
        import_preview,
        import_entries,
    }
}

pub(super) fn import(s: &AppState) -> (ImportPreview, Vec<ImportEntryRow>) {
    let Some(flow) = &s.import else {
        return (ImportPreview::default(), Vec::new());
    };
    let existing_name = |path: &str| {
        s.profile_set().and_then(|set| {
            set.profiles
                .iter()
                .find(|p| p.executable_path.eq_ignore_ascii_case(path))
                .map(|p| p.name.clone())
        })
    };
    let rows: Vec<ImportEntryRow> = match &flow.summary {
        Some(summary) => summary
            .entries
            .iter()
            .map(|e| {
                let doc = flow.document.profiles.get(e.index as usize);
                let executable = if e.executable_path.is_empty() {
                    doc.map(|d| d.executable_name.clone()).unwrap_or_default()
                } else {
                    e.executable_path.clone()
                };
                let (action, reason) = match e.action {
                    control::ImportAction::Add => (ImportAction::Add, String::new()),
                    control::ImportAction::Skip => {
                        (ImportAction::Skip, strings::IMPORT_REASON_KEEP.to_owned())
                    }
                    control::ImportAction::Replace => (
                        ImportAction::Replace,
                        strings::import_reason_replace(
                            existing_name(&e.executable_path)
                                .as_deref()
                                .unwrap_or(&e.name),
                        ),
                    ),
                    control::ImportAction::Reject => (
                        ImportAction::Reject,
                        match e.issue.as_ref().map(|i| i.kind) {
                            Some(ErrorKind::PathRequired) => {
                                strings::IMPORT_NEEDS_RELINK.to_owned()
                            }
                            Some(kind) => strings::error_kind_text(kind).to_owned(),
                            None => strings::error_kind_text(ErrorKind::Unspecified).to_owned(),
                        },
                    ),
                };
                ImportEntryRow {
                    key: ss(e.index.to_string()),
                    name: ss(&e.name),
                    executable: ss(executable),
                    action,
                    reason: ss(reason),
                }
            })
            .collect(),
        None => Vec::new(),
    };
    let count = |a: ImportAction| rows.iter().filter(|r| r.action == a).count();
    let summary = if let Some(error) = &flow.error {
        error.clone()
    } else if flow.summary.is_none() {
        strings::IMPORT_CHECKING.to_owned()
    } else {
        strings::import_summary(
            count(ImportAction::Add),
            count(ImportAction::Replace),
            count(ImportAction::Skip),
            count(ImportAction::Reject),
        )
    };
    (
        ImportPreview {
            open: true,
            file_name: ss(&flow.file_name),
            policy: flow.policy.into(),
            summary: ss(summary),
            can_import: reduce::can_commit(flow) && s.connection.is_connected(),
            busy: flow.phase != ImportPhase::Preview,
        },
        rows,
    )
}
