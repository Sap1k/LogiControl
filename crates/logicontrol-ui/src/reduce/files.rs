// SPDX-License-Identifier: GPL-3.0-or-later

//! Picked and saved files, profile import and export.

use super::*;

pub(super) fn file_picked(s: &mut AppState, token: u64, outcome: PickOutcome, fx: &mut Fx) {
    let Some((expected, purpose)) = s.pick.clone() else {
        return;
    };
    if expected != token {
        return;
    }
    s.pick = None;
    match (purpose, outcome) {
        (
            PickPurpose::Executable,
            PickOutcome::Executable {
                path,
                product_name,
                publisher,
            },
        ) => {
            let product = product_name
                .filter(|p| !p.trim().is_empty())
                .unwrap_or_else(|| document::file_stem(&path).to_owned());
            let is_new = s.profile_editor.as_ref().is_some_and(ProfileEditor::is_new);
            profile_edit(s, fx, "executablePath", |d| {
                d.executable_path = path;
                d.product_name = product.clone();
                d.publisher = publisher.unwrap_or_default();
            });
            // Only a new profile takes its name from the executable; renaming
            // an existing profile because its executable moved would surprise.
            if is_new {
                profile_edit(s, fx, "name", |d| d.name = product);
            }
        }
        (PickPurpose::ImportFile, PickOutcome::ImportFile { file_name, bytes }) => {
            let (Some(set), true) = (s.profile_set(), s.connection.is_connected()) else {
                return;
            };
            let wheel = set.wheel_configuration_id;
            match document::parse_import(&bytes, set.model) {
                Ok(document) => {
                    s.import = Some(ImportFlow {
                        file_name,
                        wheel,
                        document,
                        policy: ImportConflictPolicy::Skip,
                        summary: None,
                        phase: ImportPhase::Preview,
                        error: None,
                    });
                    dry_run(s, fx);
                }
                Err(e) => post(
                    s,
                    "import",
                    MessageKind::Error,
                    strings::IMPORT_FAILED_TITLE,
                    &strings::import_file_error(&e),
                    None,
                ),
            }
        }
        (_, PickOutcome::Failed(error)) => post(
            s,
            "file",
            MessageKind::Error,
            "",
            &strings::file_failed(&error),
            None,
        ),
        _ => {}
    }
}

pub(super) fn dry_run(s: &mut AppState, fx: &mut Fx) {
    let Some(flow) = &s.import else { return };
    if let ImportPhase::DryRun(old) = flow.phase {
        s.pending.remove(&old);
    }
    let request = ImportRequest {
        wheel_configuration_id: flow.wheel,
        document: flow.document.clone(),
        conflict: flow.policy,
        dry_run: true,
    };
    let id = send(
        s,
        fx,
        Purpose::ImportDryRun,
        Request::ImportProfiles(request),
    );
    if let Some(flow) = &mut s.import {
        flow.phase = ImportPhase::DryRun(id);
    }
}

/// Whether the previewed import may be committed: a preview exists, nothing
/// is rejected and every entry has an executable path.
pub fn can_commit(flow: &ImportFlow) -> bool {
    flow.phase == ImportPhase::Preview
        && flow.summary.as_ref().is_some_and(|s| s.rejected == 0)
        && document::needs_relink(&flow.document).is_empty()
}

pub(super) fn import_commit(s: &mut AppState, fx: &mut Fx) {
    let Some(flow) = &s.import else { return };
    if !can_commit(flow) || !s.connection.is_connected() {
        return;
    }
    let request = ImportRequest {
        wheel_configuration_id: flow.wheel,
        document: flow.document.clone(),
        conflict: flow.policy,
        dry_run: false,
    };
    let id = send(
        s,
        fx,
        Purpose::ImportCommit,
        Request::ImportProfiles(request),
    );
    if let Some(flow) = &mut s.import {
        flow.phase = ImportPhase::Committing(id);
    }
}

pub(super) fn import_committed(s: &mut AppState, r: Result<Response, ClientError>, fx: &mut Fx) {
    let Some(flow) = &mut s.import else { return };
    match r {
        Ok(Response::ImportProfiles(summary)) if summary.committed => {
            let text = strings::import_done(summary.added, summary.replaced, summary.skipped);
            s.import = None;
            post(
                s,
                "import",
                MessageKind::Success,
                strings::IMPORT_DONE_TITLE,
                &text,
                None,
            );
            load_profiles(s, fx);
        }
        Ok(Response::ImportProfiles(summary)) => {
            flow.summary = Some(summary);
            flow.phase = ImportPhase::Preview;
            flow.error = Some(strings::IMPORT_NOT_COMMITTED.to_owned());
        }
        Err(e) if !is_transport(&e) => {
            flow.phase = ImportPhase::Preview;
            flow.error = Some(strings::client_error(&e).to_owned());
        }
        _ => {}
    }
}

pub(super) fn export_profiles(s: &mut AppState, include_paths: bool, fx: &mut Fx) {
    s.preferences.export_include_paths = include_paths;
    persist(fx);
    if s.export_busy || !s.connection.is_connected() {
        return;
    }
    let Some(wheel) = s.workspace.wheel else {
        return;
    };
    s.export_busy = true;
    send(
        s,
        fx,
        Purpose::Export { include_paths },
        Request::Profiles { wheel },
    );
}

pub(super) fn file_saved(s: &mut AppState, token: u64, outcome: Result<String, String>) {
    let Some((expected, kind)) = s.saving_file else {
        return;
    };
    if expected != token {
        return;
    }
    s.saving_file = None;
    if outcome.as_ref().is_err_and(String::is_empty) {
        return; // the save dialog was cancelled
    }
    let (key, text, kind_ok) = match (&outcome, kind) {
        (Ok(path), SaveKind::ExportProfiles { count }) => (
            "export",
            strings::exported(count, path),
            MessageKind::Success,
        ),
        (Ok(path), SaveKind::SupportBundle { events }) => (
            "bundle",
            strings::bundle_saved(events, path),
            MessageKind::Success,
        ),
        (Err(e), SaveKind::ExportProfiles { .. }) => {
            ("export", strings::file_failed(e), MessageKind::Error)
        }
        (Err(e), SaveKind::SupportBundle { .. }) => {
            ("bundle", strings::file_failed(e), MessageKind::Error)
        }
    };
    post(s, key, kind_ok, "", &text, None);
}
