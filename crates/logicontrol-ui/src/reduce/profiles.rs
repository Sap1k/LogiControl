// SPDX-License-Identifier: GPL-3.0-or-later

//! The profile set, the two editors and the unsaved-changes guard.

use super::*;

pub(super) fn load_profiles(s: &mut AppState, fx: &mut Fx) {
    if !s.connection.is_connected() {
        return;
    }
    let Some(wheel) = s.workspace.wheel else {
        return;
    };
    if let Some(old) = s.workspace.set_loading.take() {
        s.pending.remove(&old);
    }
    let id = send(
        s,
        fx,
        Purpose::LoadProfiles(wheel),
        Request::Profiles { wheel },
    );
    s.workspace.set_loading = Some(id);
}

pub(super) fn install_set(s: &mut AppState, set: WheelProfileSet) {
    let wheel = set.wheel_configuration_id;
    let default = set.default_settings;
    s.workspace.set = Some(set);
    s.workspace.switching = false;

    let same_wheel = s.wheel_editor.wheel == Some(wheel);
    if !same_wheel || !s.wheel_editor.is_dirty() {
        let keep_status = same_wheel && s.wheel_editor.save == SaveStatus::Saved;
        s.wheel_editor = WheelDefaultEditor {
            wheel: Some(wheel),
            loaded: Some(default),
            draft: default,
            save: if keep_status {
                SaveStatus::Saved
            } else {
                SaveStatus::Idle
            },
        };
    } else {
        s.wheel_editor.loaded = Some(default);
    }

    let exists = |s: &AppState, id: Uuid| {
        s.workspace
            .set
            .as_ref()
            .is_some_and(|set| set.profiles.iter().any(|p| p.id == id))
    };
    match &s.profile_editor {
        Some(editor) if editor.is_dirty() => {
            if let Some(id) = editor.id
                && !exists(s, id)
            {
                // Deleted elsewhere: keep the edits as a new profile.
                if let Some(e) = &mut s.profile_editor {
                    e.id = None;
                    e.base = None;
                }
                s.workspace.selected_profile = None;
                post(
                    s,
                    "profiles",
                    MessageKind::Warning,
                    "",
                    strings::MSG_PROFILE_GONE_KEPT,
                    None,
                );
            }
        }
        Some(editor) if !editor.is_new() => {
            // Clean: follow the store (it may have been changed elsewhere).
            let id = editor.id;
            let fresh = s
                .workspace
                .set
                .as_ref()
                .and_then(|set| set.profiles.iter().find(|p| Some(p.id) == id).cloned());
            match fresh {
                Some(p) => {
                    let save = s.profile_editor.as_ref().map(|e| e.save.clone());
                    open_profile(s, p);
                    if let (Some(e), Some(SaveStatus::Saved)) = (&mut s.profile_editor, save) {
                        e.save = SaveStatus::Saved;
                    }
                }
                None => {
                    s.profile_editor = None;
                    s.workspace.selected_profile = None;
                    open_default_profile(s);
                }
            }
        }
        Some(_) => {}
        None => open_default_profile(s),
    }

    if let Some(Confirmation {
        subject: ConfirmSubject::DeleteProfile { profile, .. },
        ..
    }) = &s.confirm
        && !exists(s, *profile)
    {
        s.confirm = None;
    }
}

/// Opens the previously selected profile, else the first, else nothing.
pub(super) fn open_default_profile(s: &mut AppState) {
    let Some(set) = s.profile_set() else {
        return;
    };
    let previous = s.workspace.selected_profile;
    let profile = previous
        .and_then(|id| set.profiles.iter().find(|p| p.id == id))
        .or_else(|| set.profiles.first())
        .cloned();
    match profile {
        Some(p) => open_profile(s, p),
        None => {
            s.profile_editor = None;
            s.workspace.selected_profile = None;
        }
    }
}

pub(super) fn open_profile(s: &mut AppState, p: GameProfileInfo) {
    s.workspace.selected_profile = Some(p.id);
    s.profile_editor = Some(ProfileEditor {
        id: Some(p.id),
        draft: ProfileDraft::from_profile(&p),
        base: Some(p),
        revision: 0,
        broker_issues: Vec::new(),
        save: SaveStatus::Idle,
    });
}

pub(super) fn open_new(s: &mut AppState, draft: ProfileDraft, fx: &mut Fx) {
    s.workspace.selected_profile = None;
    s.profile_editor = Some(ProfileEditor {
        id: None,
        base: None,
        draft,
        revision: 1,
        broker_issues: Vec::new(),
        save: SaveStatus::Idle,
    });
    start_timer(fx, TimerId::Validate);
}

pub(super) fn tuning_edit(
    s: &mut AppState,
    target: TuningTarget,
    fx: &mut Fx,
    edit: impl FnOnce(&mut WheelTuningSettings),
) {
    match target {
        TuningTarget::WheelDefault => {
            if s.wheel_editor.loaded.is_none() {
                return;
            }
            edit(&mut s.wheel_editor.draft);
            if !matches!(s.wheel_editor.save, SaveStatus::Saving(_)) {
                s.wheel_editor.save = SaveStatus::Idle;
            }
        }
        TuningTarget::Profile => profile_edit(s, fx, "settings", |d| edit(&mut d.settings)),
    }
}

/// Applies an edit to the profile draft, drops the broker's issues for the
/// edited field and schedules a debounced validation.
pub(super) fn profile_edit(
    s: &mut AppState,
    fx: &mut Fx,
    field: &str,
    edit: impl FnOnce(&mut ProfileDraft),
) {
    let Some(editor) = &mut s.profile_editor else {
        return;
    };
    edit(&mut editor.draft);
    editor.revision += 1;
    let target = field_target(field);
    editor
        .broker_issues
        .retain(|i| field_target(&i.field) != target);
    if !matches!(editor.save, SaveStatus::Saving(_)) {
        editor.save = SaveStatus::Idle;
    }
    start_timer(fx, TimerId::Validate);
}

pub(super) fn save_wheel_default(s: &mut AppState, fx: &mut Fx) -> bool {
    let Some(wheel) = s.wheel_editor.wheel else {
        return false;
    };
    if !s.connection.is_connected()
        || !s.wheel_editor.is_dirty()
        || matches!(s.wheel_editor.save, SaveStatus::Saving(_))
        || wheel_default_issue(s).is_some()
    {
        return false;
    }
    let settings = s.wheel_editor.draft;
    let id = send(
        s,
        fx,
        Purpose::SaveWheelDefault(wheel),
        Request::SetWheelDefault(SetWheelDefaultRequest {
            wheel_configuration_id: wheel,
            settings,
        }),
    );
    s.wheel_editor.save = SaveStatus::Saving(id);
    true
}

pub(super) fn wheel_default_saved(
    s: &mut AppState,
    wheel: ConfigurationId,
    r: Result<Response, ClientError>,
    fx: &mut Fx,
) {
    if s.wheel_editor.wheel != Some(wheel) {
        return;
    }
    match r {
        Ok(Response::SetWheelDefault(set)) => {
            s.wheel_editor.loaded = Some(set.default_settings);
            s.wheel_editor.save = SaveStatus::Saved;
            if s.workspace.wheel == Some(wheel) {
                s.workspace.set = Some(set);
            }
            if let Some(next) = s.after_save.take() {
                guard(s, next, fx);
            }
        }
        Err(e) => {
            s.after_save = None;
            if !is_transport(&e) {
                s.wheel_editor.save = SaveStatus::Failed(strings::client_error(&e).to_owned());
            }
        }
        Ok(_) => {}
    }
}

pub(super) fn save_profile(s: &mut AppState, fx: &mut Fx) -> bool {
    if !can_save_profile(s) {
        return false;
    }
    let (Some(wheel), Some(editor)) = (s.workspace.wheel, &s.profile_editor) else {
        return false;
    };
    let request = editor.draft.request(wheel, editor.id);
    let id = send(s, fx, Purpose::SaveProfile, Request::UpsertProfile(request));
    if let Some(e) = &mut s.profile_editor {
        e.save = SaveStatus::Saving(id);
    }
    true
}

pub(super) fn profile_saved(s: &mut AppState, r: Result<Response, ClientError>, fx: &mut Fx) {
    match r {
        Ok(Response::UpsertProfile(info)) => {
            if let Some(set) = &mut s.workspace.set
                && set.wheel_configuration_id == info.wheel_configuration_id
            {
                match set.profiles.iter_mut().find(|p| p.id == info.id) {
                    Some(p) => *p = info.clone(),
                    None => set.profiles.push(info.clone()),
                }
            }
            if let Some(editor) = &mut s.profile_editor {
                editor.id = Some(info.id);
                editor.base = Some(info.clone());
                editor.save = SaveStatus::Saved;
                editor.broker_issues.clear();
            }
            s.workspace.selected_profile = Some(info.id);
            post(
                s,
                "profiles",
                MessageKind::Success,
                "",
                &strings::profile_saved(&info.name),
                None,
            );
            load_profiles(s, fx);
            if let Some(next) = s.after_save.take() {
                guard(s, next, fx);
            }
        }
        Err(e) => {
            s.after_save = None;
            if is_transport(&e) {
                return;
            }
            let Some(editor) = &mut s.profile_editor else {
                return;
            };
            match &e {
                ClientError::Broker { kind, field, .. }
                    if field
                        .as_deref()
                        .is_some_and(|f| field_target(f) != FieldTarget::Other) =>
                {
                    let field = field.clone().unwrap_or_default();
                    editor.broker_issues.retain(|i| i.field != field);
                    editor.broker_issues.push(issue(&field, *kind));
                    editor.save = SaveStatus::Idle;
                }
                _ => editor.save = SaveStatus::Failed(strings::client_error(&e).to_owned()),
            }
        }
        Ok(_) => {}
    }
}

/// Throws away the unsaved edits of one editor.
pub(super) fn discard(s: &mut AppState, editor: EditorKind) {
    match editor {
        EditorKind::WheelDefault => {
            if let Some(loaded) = s.wheel_editor.loaded {
                s.wheel_editor.draft = loaded;
                s.wheel_editor.save = SaveStatus::Idle;
            }
        }
        EditorKind::Profile => match &mut s.profile_editor {
            Some(e) if e.is_new() => {
                s.profile_editor = None;
                open_default_profile(s);
            }
            Some(e) => {
                if let Some(base) = &e.base {
                    e.draft = ProfileDraft::from_profile(base);
                }
                e.revision += 1;
                e.broker_issues.clear();
                e.save = SaveStatus::Idle;
            }
            None => {}
        },
    }
}

/// The dirty editor a continuation would leave behind, if any.
pub(super) fn dirty_for(s: &AppState, next: &Continuation) -> Option<EditorKind> {
    let wheel = s
        .wheel_editor
        .is_dirty()
        .then_some(EditorKind::WheelDefault);
    let profile = s
        .profile_editor
        .as_ref()
        .is_some_and(|e| e.is_dirty())
        .then_some(EditorKind::Profile);
    match next {
        Continuation::Navigate(_) => match s.page {
            Page::Wheel => wheel,
            Page::Profiles => profile,
            _ => None,
        },
        Continuation::EditWheel(_) | Continuation::CloseWindow | Continuation::Exit => {
            wheel.or(profile)
        }
        Continuation::SelectProfile(_)
        | Continuation::NewProfile
        | Continuation::AddRecent(_)
        | Continuation::Duplicate
        | Continuation::Import => profile,
    }
}

/// Runs `next` now, or first asks Save / Discard / Cancel about unsaved changes.
pub(super) fn guard(s: &mut AppState, next: Continuation, fx: &mut Fx) {
    match dirty_for(s, &next) {
        Some(editor) => ask(s, ConfirmSubject::UnsavedChanges { editor, then: next }),
        None => run(s, next, fx),
    }
}

pub(super) fn run(s: &mut AppState, next: Continuation, fx: &mut Fx) {
    match next {
        Continuation::Navigate(page) => {
            s.page = page;
            match page {
                Page::Wheel | Page::Profiles => {
                    pick_workspace_wheel(s, fx);
                    load_profiles(s, fx);
                    if page == Page::Profiles && s.connection.is_connected() {
                        send(
                            s,
                            fx,
                            Purpose::RecentApplications,
                            Request::RecentApplications,
                        );
                    }
                }
                Page::InputTest => {
                    s.input.start_allowed = true;
                    if matches!(s.input.monitor, MonitorPhase::Failed(_)) {
                        s.input.monitor = MonitorPhase::Stopped;
                    }
                }
                Page::Diagnostics => fetch_diagnostics(s, fx),
                Page::Overview | Page::Settings => {}
            }
        }
        Continuation::EditWheel(id) => {
            let had_set = s.workspace.set.is_some();
            clear_workspace(s);
            s.workspace.wheel = Some(id);
            s.workspace.switching = had_set;
            load_profiles(s, fx);
        }
        Continuation::SelectProfile(id) => {
            if let Some(p) = s
                .profile_set()
                .and_then(|set| set.profiles.iter().find(|p| p.id == id))
                .cloned()
            {
                open_profile(s, p);
            }
        }
        Continuation::NewProfile => {
            if let Some(set) = s.profile_set() {
                let draft = ProfileDraft {
                    name: strings::NEW_PROFILE_NAME.to_owned(),
                    settings: set.default_settings,
                    ..ProfileDraft::default()
                };
                open_new(s, draft, fx);
            }
        }
        Continuation::AddRecent(key) => add_recent(s, &key, fx),
        Continuation::Duplicate => {
            if let Some(e) = &s.profile_editor
                && let Some(base) = &e.base
            {
                let draft = ProfileDraft {
                    name: strings::copy_name(&base.name),
                    executable_path: String::new(),
                    product_name: base.product_name.clone(),
                    publisher: base.publisher.clone(),
                    settings: base.settings,
                };
                open_new(s, draft, fx);
                pick(s, PickPurpose::Executable, fx);
            }
        }
        Continuation::Import => {
            if s.connection.is_connected() && s.profile_set().is_some() {
                pick(s, PickPurpose::ImportFile, fx);
            }
        }
        Continuation::CloseWindow => {
            s.window.visible = false;
            fx.push(Effect::StopTimer(TimerId::Refresh));
            fx.push(Effect::HideWindow);
        }
        Continuation::Exit => {
            force_stop(s, None, fx);
            s.window.visible = false;
            s.page = Page::Overview;
            if matches!(
                s.input.monitor,
                MonitorPhase::Running | MonitorPhase::Starting(_)
            ) && s.connection.is_connected()
            {
                let id = send(s, fx, Purpose::StopMonitor, Request::StopInputMonitor);
                s.input.monitor = MonitorPhase::Stopping(id);
            }
            let stop_broker = s.connection.is_connected()
                && (s.preferences.stop_broker_on_exit == StopBrokerOnExit::Always
                    || s.host.started_by_us);
            fx.push(Effect::PersistPreferences(s.preferences.clone()));
            fx.push(Effect::Exit { stop_broker });
        }
    }
}

pub(super) fn add_recent(s: &mut AppState, key: &str, fx: &mut Fx) {
    let Some(app) = s
        .workspace
        .recent
        .iter()
        .find(|a| a.executable_path == key)
        .cloned()
    else {
        return;
    };
    let Some(set) = s.profile_set() else {
        return;
    };
    if let Some(existing) = set
        .profiles
        .iter()
        .find(|p| p.executable_path.eq_ignore_ascii_case(&app.executable_path))
        .cloned()
    {
        let name = existing.name.clone();
        open_profile(s, existing);
        post(
            s,
            "profiles",
            MessageKind::Info,
            "",
            &strings::already_has_profile(&name),
            None,
        );
        return;
    }
    let name = if app.product_name.trim().is_empty() {
        document::file_stem(&app.executable_path).to_owned()
    } else {
        app.product_name.clone()
    };
    let draft = ProfileDraft {
        name,
        executable_path: app.executable_path.clone(),
        product_name: app.product_name.clone(),
        publisher: app.publisher.clone(),
        settings: set.default_settings,
    };
    open_new(s, draft, fx);
}

pub(super) enum Answer {
    Accept,
    Alternate,
    Cancel,
}

pub(super) fn confirm_answer(s: &mut AppState, token: &str, answer: Answer, fx: &mut Fx) {
    if s.confirm.as_ref().is_none_or(|c| c.token != token) {
        return; // stale or duplicate
    }
    let Some(Confirmation { subject, .. }) = s.confirm.take() else {
        return;
    };
    match (subject, answer) {
        (_, Answer::Cancel) => {}
        (ConfirmSubject::UnsavedChanges { editor, then }, Answer::Accept) => {
            let started = match editor {
                EditorKind::WheelDefault => save_wheel_default(s, fx),
                EditorKind::Profile => save_profile(s, fx),
            };
            if started {
                s.after_save = Some(then);
            }
        }
        (ConfirmSubject::UnsavedChanges { editor, then }, Answer::Alternate) => {
            discard(s, editor);
            guard(s, then, fx);
        }
        (_, Answer::Alternate) => {}
        (ConfirmSubject::ResetEmergencyStop, Answer::Accept) => {
            if s.connection.is_connected() {
                send(
                    s,
                    fx,
                    Purpose::ResetEmergencyStop,
                    Request::ResetEmergencyStop,
                );
            }
        }
        (ConfirmSubject::DeleteProfile { wheel, profile, .. }, Answer::Accept) => {
            if s.connection.is_connected() {
                send(
                    s,
                    fx,
                    Purpose::DeleteProfile(profile),
                    Request::DeleteProfile(DeleteProfileRequest {
                        wheel_configuration_id: wheel,
                        profile_id: profile,
                    }),
                );
            }
        }
        (ConfirmSubject::RemoveWheel { wheel, .. }, Answer::Accept) => {
            if s.connection.is_connected() && s.wheel(wheel).is_some_and(|w| w.device_id.is_none())
            {
                send(
                    s,
                    fx,
                    Purpose::RemoveWheel(wheel),
                    Request::RemoveWheelConfiguration { wheel },
                );
            }
        }
        (ConfirmSubject::StopBroker, Answer::Accept) => stop_broker(s, fx),
        (ConfirmSubject::Setup(action), Answer::Accept) => {
            if s.provider.running.is_none() && action_allowed(s, action) {
                s.provider.running = Some(action);
                fx.push(Effect::RunSetup(action));
            }
        }
        (ConfirmSubject::RestartBroker { .. }, Answer::Accept) => {
            if s.connection.is_connected() && s.host.started_by_us {
                s.host.restart_after_stop = true;
                stop_broker(s, fx);
            }
        }
    }
}
