// SPDX-License-Identifier: GPL-3.0-or-later

//! Completed requests.

use super::*;

pub(super) fn completed(
    s: &mut AppState,
    purpose: Purpose,
    result: Result<Response, ClientError>,
    fx: &mut Fx,
) {
    // A transport failure first updates the connection; the purpose then
    // cleans up its own state below.
    if let Err(e) = &result
        && is_transport(e)
    {
        connection_failed(s, e.clone(), fx);
    } else if result.is_ok() && !matches!(purpose, Purpose::EmergencyStop | Purpose::ForceStop) {
        on_connected(s, fx);
    }
    match (purpose, result) {
        (Purpose::Refresh, r) => {
            s.refresh_in_flight = None;
            if let Ok(Response::Overview(Some(overview))) = r {
                apply_overview(s, overview, fx);
            }
        }
        (Purpose::SelectWheel, Ok(Response::SelectWheel(overview))) => {
            apply_overview(s, overview, fx);
        }
        (Purpose::LoadProfiles(wheel), r) => {
            if s.workspace
                .set_loading
                .is_some_and(|id| !s.pending.contains_key(&id))
            {
                s.workspace.set_loading = None;
            }
            match r {
                Ok(Response::Profiles(set)) if Some(wheel) == s.workspace.wheel => {
                    install_set(s, set)
                }
                Err(e) if !is_transport(&e) => report_error(s, "profiles", &e),
                _ => {}
            }
        }
        (Purpose::RecentApplications, Ok(Response::RecentApplications(list))) => {
            s.workspace.recent = list;
        }
        (Purpose::BrokerInfo, Ok(Response::BrokerInfo(info))) => s.broker_info = Some(info),
        (Purpose::Validate { revision }, Ok(Response::ValidateProfile(report))) => {
            if let Some(editor) = &mut s.profile_editor
                && editor.revision == revision
            {
                editor.broker_issues = report.issues;
            }
        }
        (Purpose::SaveProfile, r) => profile_saved(s, r, fx),
        (Purpose::SaveWheelDefault(wheel), r) => wheel_default_saved(s, wheel, r, fx),
        (Purpose::DeleteProfile(id), r) => match r {
            Ok(_) => {
                if let Some(set) = &mut s.workspace.set {
                    set.profiles.retain(|p| p.id != id);
                }
                if s.profile_editor.as_ref().and_then(|e| e.id) == Some(id) {
                    s.profile_editor = None;
                    s.workspace.selected_profile = None;
                    open_default_profile(s);
                }
                post(
                    s,
                    "profiles",
                    MessageKind::Success,
                    "",
                    strings::MSG_PROFILE_DELETED,
                    None,
                );
                load_profiles(s, fx);
            }
            Err(e) if !is_transport(&e) => report_error(s, "profiles", &e),
            Err(_) => {}
        },
        (Purpose::RemoveWheel(wheel), r) => match r {
            Ok(_) => {
                if s.workspace.wheel == Some(wheel) {
                    clear_workspace(s);
                }
                if let Some(o) = &mut s.overview {
                    o.wheels.retain(|w| w.configuration_id != wheel);
                }
                post(
                    s,
                    "wheel",
                    MessageKind::Success,
                    "",
                    strings::MSG_WHEEL_REMOVED,
                    None,
                );
                pick_workspace_wheel(s, fx);
                refresh_now(s, fx);
            }
            Err(e) if !is_transport(&e) => report_error(s, "wheel", &e),
            Err(_) => {}
        },
        (Purpose::ImportDryRun, r) => {
            if let Some(flow) = &mut s.import {
                match r {
                    Ok(Response::ImportProfiles(summary)) => {
                        flow.summary = Some(summary);
                        flow.phase = ImportPhase::Preview;
                        flow.error = None;
                    }
                    Err(e) if !is_transport(&e) => {
                        s.import = None;
                        report_error(s, "import", &e);
                    }
                    _ => {}
                }
            }
        }
        (Purpose::ImportCommit, r) => import_committed(s, r, fx),
        (Purpose::Export { include_paths }, r) => {
            s.export_busy = false;
            match r {
                Ok(Response::Profiles(set)) => {
                    let doc = document::build_export(set.model, &set.profiles, include_paths);
                    let count = doc.profiles.len();
                    save_file(
                        s,
                        SaveKind::ExportProfiles { count },
                        document::export_file_name(set.model),
                        document::export_bytes(&doc),
                        fx,
                    );
                }
                Err(e) if !is_transport(&e) => report_error(s, "export", &e),
                _ => {}
            }
        }
        (Purpose::StartMonitor, r) => match r {
            Ok(_) => {
                if matches!(s.input.monitor, MonitorPhase::Starting(_)) {
                    s.input.monitor = MonitorPhase::Running;
                }
            }
            Err(e) => {
                s.input.monitor = if is_transport(&e) {
                    MonitorPhase::Stopped
                } else {
                    MonitorPhase::Failed(strings::client_error(&e).to_owned())
                };
                s.input.start_allowed = false;
            }
        },
        (Purpose::StopMonitor, _) => {
            if matches!(s.input.monitor, MonitorPhase::Stopping(_)) {
                s.input.monitor = MonitorPhase::Stopped;
            }
        }
        (Purpose::InputPoll, r) => {
            s.input.poll_in_flight = None;
            match r {
                Ok(Response::InputSnapshot(Some(snapshot))) => {
                    if s.input.monitor == MonitorPhase::Running {
                        apply_snapshot(s, snapshot);
                    }
                }
                Err(e) if !is_transport(&e) => {
                    s.input.monitor = MonitorPhase::Failed(strings::client_error(&e).to_owned());
                    s.input.start_allowed = false;
                }
                _ => {}
            }
        }
        (Purpose::Diagnostics, r) => {
            s.diagnostics.snapshot_in_flight = None;
            if let Ok(Response::Diagnostics(snapshot)) = r {
                s.diagnostics.snapshot = Some(snapshot);
            }
        }
        (Purpose::DiagnosticEvents, r) => {
            s.diagnostics.events_in_flight = None;
            if let Ok(Response::DiagnosticEvents(page)) = r {
                s.diagnostics.events = Some(page);
            } else if s.diagnostics.events_stale {
                // Rows of another filter must not stay as if they matched.
                s.diagnostics.events = None;
            }
            s.diagnostics.events_stale = false;
        }
        (Purpose::BundleDiagnostics { include_private }, r) => match r {
            Ok(Response::Diagnostics(snapshot)) => {
                s.diagnostics.bundle_snapshot = Some(snapshot);
                send(
                    s,
                    fx,
                    Purpose::BundleEvents { include_private },
                    Request::DiagnosticEvents(DiagnosticPageRequest {
                        offset: 0,
                        count: crate::bundle::MAX_BUNDLE_EVENTS as u32,
                        min_severity: None,
                    }),
                );
            }
            Err(e) => {
                s.diagnostics.bundle_busy = false;
                if !is_transport(&e) {
                    report_error(s, "bundle", &e);
                }
            }
            _ => s.diagnostics.bundle_busy = false,
        },
        (Purpose::BundleEvents { include_private }, r) => {
            s.diagnostics.bundle_busy = false;
            let snapshot = s.diagnostics.bundle_snapshot.take();
            match (r, snapshot) {
                (Ok(Response::DiagnosticEvents(page)), Some(snapshot)) => {
                    match crate::bundle::build_support_bundle(
                        &snapshot,
                        &page.entries,
                        include_private,
                        &s.user_name,
                        s.now.to_offset(s.utc_offset),
                    ) {
                        Ok(bundle) => save_file(
                            s,
                            SaveKind::SupportBundle {
                                events: bundle.event_count,
                            },
                            bundle.file_name,
                            bundle.bytes,
                            fx,
                        ),
                        Err(e) => post(
                            s,
                            "bundle",
                            MessageKind::Error,
                            "",
                            &strings::bundle_failed(&e.0),
                            None,
                        ),
                    }
                }
                (Err(e), _) if !is_transport(&e) => report_error(s, "bundle", &e),
                _ => {}
            }
        }
        (Purpose::ResetEmergencyStop, r) => match r {
            Ok(_) => {
                dismiss(s, "estop");
                refresh_now(s, fx);
            }
            Err(e) if !is_transport(&e) => report_error(s, "estop", &e),
            Err(_) => {}
        },
        (Purpose::EmergencyStop, r) => match r {
            Ok(_) => {
                if let Some(o) = &mut s.overview {
                    o.emergency_stop_latched = true;
                }
                refresh_now(s, fx);
            }
            Err(e) => post(
                s,
                "estop",
                MessageKind::Error,
                strings::MSG_EMERGENCY_FAILED_TITLE,
                &strings::emergency_failed(&e),
                None,
            ),
        },
        (Purpose::ForceTest { generation, index }, r) => force_result(s, generation, index, r, fx),
        (Purpose::ForceStop | Purpose::Validate { .. }, _) => {}
        (_, Err(e)) if !is_transport(&e) => report_error(s, "error", &e),
        _ => {}
    }
}

/// Shows a broker refusal as a specific sentence in the info bar.
pub(super) fn report_error(s: &mut AppState, key: &str, error: &ClientError) {
    post(
        s,
        key,
        MessageKind::Error,
        "",
        strings::client_error(error),
        None,
    );
}
