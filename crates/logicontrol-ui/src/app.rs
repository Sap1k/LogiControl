// SPDX-License-Identifier: GPL-3.0-or-later

//! Glue between Slint and the state machine: forwards every callback as a
//! [`UiEvent`], runs [`reduce`], executes the effects (workers, timers, host)
//! and applies [`present`] output to the globals and keyed models. No
//! decisions are made here.

use std::cell::{Cell, Ref, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::{Rc, Weak};
use std::sync::Arc;

use logicontrol_client::{ClientError, ControlApi};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use time::OffsetDateTime;

use crate::keyed_model::KeyedVecModel;
use crate::present::{self, Limits, View};
use crate::reduce::{Effect, Feature, TimerId, UiEvent, reduce};
use crate::state::{
    AppState as UiModel, HoldDirection, TuningField as StField, TuningTarget as StTarget,
};
use crate::worker::{ApiFactory, RequestWorker, SafetyWorker, Sink, execute, execute_safety};
use crate::*;

/// How request effects are executed.
pub enum Backend {
    /// Worker threads (production and `--mock`).
    Threaded {
        main: ApiFactory,
        safety: ApiFactory,
    },
    /// Synchronously on the UI thread (headless tests and screenshots).
    Inline {
        main: Box<dyn ControlApi>,
        safety: Box<dyn ControlApi>,
    },
    /// Requests are never answered (shows the "connecting" state).
    Silent,
}

/// Performs effects that are not broker requests or timers. The next package
/// implements dialogs, clipboard, tray, persistence and broker launching.
pub trait HostHandler {
    /// Performs `effect`; any resulting events go to `out`.
    fn handle(&mut self, effect: Effect, out: &mut Vec<UiEvent>);
}

/// Reports every host effect as "not available in this build".
#[derive(Default)]
pub struct StubHost;

/// The feature an effect needs, for "not available" messages.
pub fn feature_of(effect: &Effect) -> Option<Feature> {
    Some(match effect {
        Effect::PickFile { .. } => Feature::FilePicker,
        Effect::SaveFile { .. } => Feature::FileSave,
        Effect::CopyToClipboard(_) => Feature::Clipboard,
        Effect::OpenUrl(_) => Feature::OpenLink,
        Effect::LaunchBroker => Feature::BrokerLaunch,
        Effect::StopBroker => Feature::BrokerStop,
        Effect::SetLaunchAtSignIn(_) => Feature::LaunchAtSignIn,
        Effect::PersistPreferences(_) => Feature::Persistence,
        Effect::ShowWindow | Effect::HideWindow => Feature::WindowControl,
        _ => return None,
    })
}

impl HostHandler for StubHost {
    fn handle(&mut self, effect: Effect, out: &mut Vec<UiEvent>) {
        match effect {
            // Preferences are not persisted yet; nothing to report each time.
            Effect::PersistPreferences(_) | Effect::ShowWindow => {}
            // Without a tray icon, hiding the window would strand the
            // process: closing the window ends the program in this build.
            Effect::HideWindow => {
                let _ = slint::quit_event_loop();
            }
            Effect::SetLaunchAtSignIn(_) => out.push(UiEvent::LaunchAtSignInResult {
                enabled: false,
                error: Some(strings::not_available(Feature::LaunchAtSignIn)),
            }),
            other => {
                if let Some(feature) = feature_of(&other) {
                    out.push(UiEvent::EffectUnavailable(feature));
                }
            }
        }
    }
}

/// Demo host for `--mock`: starting and stopping the broker act on the fake,
/// and file pickers answer with demo files (no file is read or written).
pub struct MockHost {
    pub broker: crate::fake::FakeBroker,
    pub stub: StubHost,
    /// What the executable picker "chooses".
    pub executable: crate::reduce::PickOutcome,
    /// What the import picker "chooses".
    pub import: crate::reduce::PickOutcome,
}

impl HostHandler for MockHost {
    fn handle(&mut self, effect: Effect, out: &mut Vec<UiEvent>) {
        match effect {
            Effect::PickFile { token, kind } => out.push(UiEvent::FilePicked {
                token,
                outcome: match kind {
                    crate::reduce::PickKind::Executable => self.executable.clone(),
                    crate::reduce::PickKind::ImportFile => self.import.clone(),
                },
            }),
            Effect::LaunchBroker => {
                self.broker.set_running(true);
                out.push(UiEvent::Host(crate::reduce::HostEvent::BrokerStarted {
                    started_by_us: true,
                }));
            }
            Effect::StopBroker => {
                self.broker.set_running(false);
                out.push(UiEvent::Host(crate::reduce::HostEvent::BrokerExited {
                    exit_code: Some(0),
                }));
            }
            other => self.stub.handle(other, out),
        }
    }
}

enum Exec {
    Threaded {
        main: RequestWorker,
        safety: SafetyWorker,
    },
    Inline {
        main: Box<dyn ControlApi>,
        safety: Box<dyn ControlApi>,
    },
    Silent,
}

/// The list models behind the globals. Each keeps the same `Rc` forever.
#[derive(Default)]
pub struct Models {
    pub messages: KeyedVecModel<InfoMessage>,
    pub wheels: KeyedVecModel<WheelRow>,
    pub profiles: KeyedVecModel<ProfileRow>,
    pub recent: KeyedVecModel<RecentAppRow>,
    pub import_entries: KeyedVecModel<ImportEntryRow>,
    pub axes: KeyedVecModel<AxisRow>,
    pub buttons: KeyedVecModel<ButtonTile>,
    pub events: KeyedVecModel<EventRow>,
    pub health: KeyedVecModel<DetailRow>,
    pub counters: KeyedVecModel<DetailRow>,
    pub wheel_names: Rc<VecModel<SharedString>>,
}

struct Inner {
    ui: slint::Weak<MainWindow>,
    state: RefCell<UiModel>,
    queue: RefCell<VecDeque<UiEvent>>,
    dispatching: Cell<bool>,
    exec: RefCell<Exec>,
    host: RefCell<Box<dyn HostHandler>>,
    timers: RefCell<HashMap<TimerId, Timer>>,
    models: Models,
    last: RefCell<Option<View>>,
    clock: Rc<dyn Fn() -> OffsetDateTime>,
}

thread_local! {
    /// The app on this (UI) thread, for completions posted by workers.
    static CURRENT: RefCell<Weak<Inner>> = const { RefCell::new(Weak::new()) };
}

/// The running control panel.
pub struct App {
    inner: Rc<Inner>,
}

impl App {
    /// Wires `ui` to a new state machine. Call [`App::start`] next.
    pub fn new(
        ui: &MainWindow,
        backend: Backend,
        host: Box<dyn HostHandler>,
        clock: Rc<dyn Fn() -> OffsetDateTime>,
    ) -> std::io::Result<Self> {
        let sink: Sink = Arc::new(|event: UiEvent| {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(inner) = CURRENT.with(|c| c.borrow().upgrade()) {
                    inner.dispatch(event);
                }
            });
        });
        let exec = match backend {
            Backend::Threaded { main, safety } => Exec::Threaded {
                main: RequestWorker::spawn(main, sink.clone())?,
                safety: SafetyWorker::spawn(safety, sink)?,
            },
            Backend::Inline { main, safety } => Exec::Inline { main, safety },
            Backend::Silent => Exec::Silent,
        };
        let inner = Rc::new(Inner {
            ui: ui.as_weak(),
            state: RefCell::new(UiModel::default()),
            queue: RefCell::new(VecDeque::new()),
            dispatching: Cell::new(false),
            exec: RefCell::new(exec),
            host: RefCell::new(host),
            timers: RefCell::new(HashMap::new()),
            models: Models::default(),
            last: RefCell::new(None),
            clock,
        });
        CURRENT.with(|c| *c.borrow_mut() = Rc::downgrade(&inner));
        install_helpers(ui);
        bind_models(ui, &inner.models);
        wire(ui, &inner);
        Ok(Self { inner })
    }

    pub fn start(&self, startup: crate::reduce::Startup) {
        self.dispatch(UiEvent::Started(startup));
    }

    /// Feeds an event (as a callback would).
    pub fn dispatch(&self, event: UiEvent) {
        self.inner.dispatch(event);
    }

    pub fn state(&self) -> Ref<'_, UiModel> {
        self.inner.state.borrow()
    }

    pub fn models(&self) -> &Models {
        &self.inner.models
    }
}

impl Inner {
    fn dispatch(self: &Rc<Self>, event: UiEvent) {
        self.queue.borrow_mut().push_back(event);
        if self.dispatching.replace(true) {
            return; // re-entrant: the outer loop drains the queue
        }
        loop {
            loop {
                let Some(event) = self.queue.borrow_mut().pop_front() else {
                    break;
                };
                let effects = reduce(&mut self.state.borrow_mut(), event);
                for effect in effects {
                    self.run(effect);
                }
            }
            self.present();
            if self.queue.borrow().is_empty() {
                break;
            }
        }
        self.dispatching.set(false);
    }

    fn push(&self, event: UiEvent) {
        self.queue.borrow_mut().push_back(event);
    }

    fn run(self: &Rc<Self>, effect: Effect) {
        match effect {
            Effect::Request { id, request } => {
                let event = match &mut *self.exec.borrow_mut() {
                    Exec::Threaded { main, .. } => {
                        if main.submit(id, request) {
                            None
                        } else {
                            Some(UiEvent::Completed {
                                id,
                                result: Err(ClientError::Disconnected),
                            })
                        }
                    }
                    Exec::Inline { main, .. } => Some(UiEvent::Completed {
                        id,
                        result: execute(main.as_mut(), &request),
                    }),
                    Exec::Silent => None,
                };
                if let Some(event) = event {
                    self.push(event);
                }
            }
            Effect::Safety { id, request } => {
                let event = match &mut *self.exec.borrow_mut() {
                    Exec::Threaded { safety, .. } => {
                        safety.submit(id, request);
                        None
                    }
                    Exec::Inline { safety, .. } => Some(UiEvent::Completed {
                        id,
                        result: execute_safety(safety.as_mut(), &request),
                    }),
                    Exec::Silent => None,
                };
                if let Some(event) = event {
                    self.push(event);
                }
            }
            Effect::StartTimer {
                timer,
                interval,
                repeat,
            } => {
                let weak = Rc::downgrade(self);
                let clock = self.clock.clone();
                let mode = if repeat {
                    TimerMode::Repeated
                } else {
                    TimerMode::SingleShot
                };
                self.timers.borrow_mut().entry(timer).or_default().start(
                    mode,
                    interval,
                    move || {
                        if let Some(inner) = weak.upgrade() {
                            inner.dispatch(UiEvent::Timer {
                                id: timer,
                                now: clock(),
                            });
                        }
                    },
                );
            }
            Effect::StopTimer(timer) => {
                if let Some(t) = self.timers.borrow().get(&timer) {
                    t.stop();
                }
            }
            Effect::Exit { stop_broker } => {
                let mut out = Vec::new();
                if stop_broker {
                    self.host.borrow_mut().handle(Effect::StopBroker, &mut out);
                }
                let _ = slint::quit_event_loop();
            }
            other => {
                let mut out = Vec::new();
                self.host.borrow_mut().handle(other, &mut out);
                self.queue.borrow_mut().extend(out);
            }
        }
    }

    fn present(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let view = present::present(&self.state.borrow());
        let last = self.last.borrow_mut().replace(view.clone());
        apply(&ui, &self.models, &view, last.as_ref());
    }
}

// ============================================================================
// Applying the view
// ============================================================================

fn limits(l: &Limits) -> TuningLimits {
    TuningLimits {
        range_min: l.min,
        range_max: l.max,
        range_step: l.step,
        discrete_ranges: ModelRc::new(VecModel::from(l.discrete.clone())),
        discrete_labels: ModelRc::new(VecModel::from(l.labels.clone())),
    }
}

fn bind_models(ui: &MainWindow, m: &Models) {
    ui.global::<AppState>().set_messages(m.messages.model_rc());
    ui.global::<WheelState>().set_wheels(m.wheels.model_rc());
    let p = ui.global::<ProfilesState>();
    p.set_profiles(m.profiles.model_rc());
    p.set_recent_apps(m.recent.model_rc());
    p.set_import_entries(m.import_entries.model_rc());
    p.set_wheel_names(ModelRc::from(m.wheel_names.clone()));
    let i = ui.global::<InputTestState>();
    i.set_axes(m.axes.model_rc());
    i.set_buttons(m.buttons.model_rc());
    let d = ui.global::<DiagnosticsState>();
    d.set_events(m.events.model_rc());
    d.set_health_details(m.health.model_rc());
    d.set_counters(m.counters.model_rc());
}

/// Sets an in-out property only when it differs, so a widget's own state
/// (cursor, focus) is never disturbed by an equal write.
macro_rules! set_if_changed {
    ($g:expr, $get:ident, $set:ident, $value:expr) => {
        if $g.$get() != $value {
            $g.$set($value);
        }
    };
}

fn apply(ui: &MainWindow, m: &Models, v: &View, last: Option<&View>) {
    let changed = |f: &dyn Fn(&View) -> bool| last.is_none_or(f);
    if changed(&|l| l.theme != v.theme) {
        ui.global::<Theme>()
            .set_color_scheme(color_scheme(present::theme(v.theme)));
    }
    if changed(&|l| l.app != v.app) {
        let a = &v.app;
        let g = ui.global::<AppState>();
        g.set_current_page(a.page);
        g.set_broker_status(a.broker_status);
        g.set_status_text(a.status_text.clone());
        g.set_status_kind(a.status_kind);
        g.set_active_profile_text(a.active_profile_text.clone());
        g.set_emergency_stop_latched(a.emergency_stop_latched);
        g.set_emergency_stop_available(a.emergency_stop_available);
        m.messages.sync(&a.messages);
        g.set_confirm(a.confirm.clone());
        g.set_busy(a.busy);
        set_if_changed!(g, get_nav_collapsed, set_nav_collapsed, a.nav_collapsed);
    }
    if changed(&|l| l.overview != v.overview) {
        let o = &v.overview;
        let g = ui.global::<OverviewState>();
        g.set_status_title(o.status_title.clone());
        g.set_status_detail(o.status_detail.clone());
        g.set_status_kind(o.status_kind);
        g.set_launch_failure(o.launch_failure.clone());
        g.set_session(o.session.clone());
        g.set_selection_automatic(o.selection_automatic);
        g.set_active_wheel_name(o.active_wheel_name.clone());
        g.set_selection_detail(o.selection_detail.clone());
    }
    if changed(&|l| l.wheel != v.wheel) {
        let w = &v.wheel;
        let g = ui.global::<WheelState>();
        g.set_content_state(w.content_state);
        m.wheels.sync(&w.wheels);
        g.set_edited_index(w.edited_index);
        g.set_edited_is_active(w.edited_is_active);
        g.set_selection_automatic(w.selection_automatic);
        g.set_can_remove(w.can_remove);
        g.set_remove_hint(w.remove_hint.clone());
        g.set_identity_warning(w.identity_warning.clone());
        set_if_changed!(
            g,
            get_details_expanded,
            set_details_expanded,
            w.details_expanded
        );
        g.set_tuning(w.tuning.clone());
        if last.is_none_or(|l| l.wheel.limits != w.limits) {
            g.set_limits(limits(&w.limits));
        }
        g.set_editor(w.editor.clone());
        set_if_changed!(
            g,
            get_advanced_expanded,
            set_advanced_expanded,
            w.advanced_expanded
        );
    }
    if changed(&|l| l.profiles != v.profiles) {
        let p = &v.profiles;
        let g = ui.global::<ProfilesState>();
        g.set_content_state(p.content_state);
        let names: Vec<SharedString> = m.wheel_names.iter().collect();
        if names != p.wheel_names {
            m.wheel_names.set_vec(p.wheel_names.clone());
        }
        g.set_wheel_index(p.wheel_index);
        g.set_wheel_detail(p.wheel_detail.clone());
        m.profiles.sync(&p.profiles);
        g.set_selected_index(p.selected_index);
        g.set_editor(p.editor.clone());
        g.set_tuning(p.tuning.clone());
        if last.is_none_or(|l| l.profiles.limits != p.limits) {
            g.set_limits(limits(&p.limits));
        }
        g.set_editor_status(p.editor_status.clone());
        set_if_changed!(
            g,
            get_advanced_expanded,
            set_advanced_expanded,
            p.advanced_expanded
        );
        m.recent.sync(&p.recent_apps);
        set_if_changed!(
            g,
            get_recent_search,
            set_recent_search,
            p.recent_search.clone()
        );
        g.set_recent_selected_index(p.recent_selected_index);
        set_if_changed!(
            g,
            get_export_include_paths,
            set_export_include_paths,
            p.export_include_paths
        );
        g.set_import_preview(p.import_preview.clone());
        m.import_entries.sync(&p.import_entries);
    }
    if changed(&|l| l.input != v.input) {
        let i = &v.input;
        let g = ui.global::<InputTestState>();
        g.set_content_state(i.content_state);
        g.set_hint(i.hint.clone());
        g.set_steering_degrees(i.steering_degrees);
        g.set_steering_text(i.steering_text.clone());
        g.set_steering_range_text(i.steering_range_text.clone());
        m.axes.sync(&i.axes);
        m.buttons.sync(&i.buttons);
        g.set_observed_range(i.observed_range.clone());
        set_if_changed!(g, get_raw_expanded, set_raw_expanded, i.raw_expanded);
        g.set_force_target(i.force_target.clone());
        g.set_force_test_enabled(i.force_test_enabled);
        g.set_force_test_disabled_reason(i.force_test_disabled_reason.clone());
        g.set_force_release_epoch(i.force_release_epoch);
        g.set_force_status_text(i.force_status_text.clone());
        g.set_force_error(i.force_error.clone());
    }
    if changed(&|l| l.diagnostics != v.diagnostics) {
        let d = &v.diagnostics;
        let g = ui.global::<DiagnosticsState>();
        g.set_health_title(d.health_title.clone());
        g.set_health_detail(d.health_detail.clone());
        g.set_health_kind(d.health_kind);
        m.health.sync(&d.health_details);
        m.counters.sync(&d.counters);
        set_if_changed!(
            g,
            get_counters_expanded,
            set_counters_expanded,
            d.counters_expanded
        );
        set_if_changed!(
            g,
            get_bundle_include_private,
            set_bundle_include_private,
            d.bundle_include_private
        );
        m.events.sync(&d.events);
        g.set_events_summary(d.events_summary.clone());
        set_if_changed!(
            g,
            get_severity_filter,
            set_severity_filter,
            d.severity_filter
        );
    }
    if changed(&|l| l.settings != v.settings) {
        let s = &v.settings;
        let g = ui.global::<SettingsState>();
        set_if_changed!(
            g,
            get_launch_at_sign_in,
            set_launch_at_sign_in,
            s.launch_at_sign_in
        );
        g.set_launch_at_sign_in_error(s.launch_at_sign_in_error.clone());
        g.set_broker_running(s.broker_running);
        g.set_broker_detail(s.broker_detail.clone());
        set_if_changed!(
            g,
            get_stop_broker_on_exit_only_if_started,
            set_stop_broker_on_exit_only_if_started,
            s.stop_broker_on_exit_only_if_started
        );
        set_if_changed!(g, get_theme_mode, set_theme_mode, s.theme_mode);
        g.set_version_text(s.version_text.clone());
        g.set_license_text(s.license_text.clone());
        g.set_project_url(s.project_url.clone());
        g.set_issues_url(s.issues_url.clone());
    }
}

// ============================================================================
// Callbacks
// ============================================================================

fn target(t: TuningTarget) -> StTarget {
    match t {
        TuningTarget::WheelDefault => StTarget::WheelDefault,
        TuningTarget::Profile => StTarget::Profile,
    }
}

fn field(f: TuningField) -> StField {
    match f {
        TuningField::RangeDegrees => StField::RangeDegrees,
        TuningField::MasterPercent => StField::MasterPercent,
        TuningField::IdleCenteringPercent => StField::IdleCenteringPercent,
        TuningField::SoftStopPercent => StField::SoftStopPercent,
        TuningField::PeriodicPercent => StField::PeriodicPercent,
        TuningField::SpringPercent => StField::SpringPercent,
        TuningField::DamperPercent => StField::DamperPercent,
        TuningField::FrictionPercent => StField::FrictionPercent,
    }
}

fn wire(ui: &MainWindow, inner: &Rc<Inner>) {
    // `send!(|args| event)` builds a callback that dispatches the event.
    macro_rules! send {
        (|| $event:expr) => {{
            let weak = Rc::downgrade(inner);
            move || {
                if let Some(inner) = weak.upgrade() {
                    inner.dispatch($event);
                }
            }
        }};
        (|$($arg:ident),*| $event:expr) => {{
            let weak = Rc::downgrade(inner);
            move |$($arg),*| {
                if let Some(inner) = weak.upgrade() {
                    inner.dispatch($event);
                }
            }
        }};
    }
    use UiEvent as E;

    let a = ui.global::<AppState>();
    a.on_navigate(send!(|page| E::Navigate(present::page_from(page))));
    a.on_emergency_stop(send!(|| E::EmergencyStop));
    a.on_reset_emergency_stop_requested(send!(|| E::ResetEmergencyStopRequested));
    a.on_dismiss_message(send!(|key| E::DismissMessage(key.into())));
    a.on_message_action(send!(|key| E::MessageAction(key.into())));
    a.on_confirm_accepted(send!(|token| E::ConfirmAccepted(token.into())));
    a.on_confirm_alternate(send!(|token| E::ConfirmAlternate(token.into())));
    a.on_confirm_cancelled(send!(|token| E::ConfirmCancelled(token.into())));
    a.on_nav_collapsed_changed(send!(|c| E::NavCollapsedChanged(c)));
    a.on_copy_text(send!(|text| E::CopyText(text.into())));
    a.on_open_link(send!(|url| E::OpenLink(url.into())));

    let o = ui.global::<OverviewState>();
    o.on_start_broker(send!(|| E::StartBroker));
    o.on_retry_launch(send!(|| E::RetryLaunch));
    o.on_refresh(send!(|| E::RefreshRequested));

    let w = ui.global::<WheelState>();
    w.on_edit_wheel(send!(|key| E::EditWheel(key.into())));
    w.on_use_this_wheel(send!(|key| E::UseThisWheel(key.into())));
    w.on_use_automatic_selection(send!(|| E::UseAutomaticSelection));
    w.on_remove_saved_wheel(send!(|key| E::RemoveSavedWheel(key.into())));
    w.on_start_broker(send!(|| E::StartBroker));
    w.on_details_expanded_changed(send!(|v| E::WheelDetailsExpanded(v)));
    w.on_advanced_expanded_changed(send!(|v| E::AdvancedExpanded(v)));

    let t = ui.global::<TuningActions>();
    t.on_value_changed(send!(|tg, f, value| E::TuningValueChanged(
        target(tg),
        field(f),
        value
    )));
    t.on_soft_stop_toggled(send!(|tg, on| E::SoftStopToggled(target(tg), on)));
    t.on_save(send!(|tg| E::Save(target(tg))));
    t.on_revert(send!(|tg| E::Revert(target(tg))));

    let p = ui.global::<ProfilesState>();
    p.on_wheel_selected(send!(|index| E::ProfilesWheelSelected(index)));
    p.on_recent_search_changed(send!(|text| E::RecentSearchChanged(text.into())));
    p.on_recent_selected(send!(|key| E::RecentSelected(key.into())));
    p.on_add_recent_app(send!(|key| E::AddRecentApp(key.into())));
    p.on_new_profile(send!(|| E::NewProfile));
    p.on_import_profiles(send!(|| E::ImportProfiles));
    p.on_export_profiles(send!(|include| E::ExportProfiles(include)));
    p.on_export_include_paths_changed(send!(|v| E::ExportIncludePathsChanged(v)));
    p.on_select_profile(send!(|key| E::SelectProfile(key.into())));
    p.on_name_edited(send!(|text| E::NameEdited(text.into())));
    p.on_browse_executable(send!(|| E::BrowseExecutable));
    p.on_duplicate_profile(send!(|| E::DuplicateProfile));
    p.on_delete_profile(send!(|| E::DeleteProfile));
    p.on_import_policy_changed(send!(|policy| E::ImportPolicyChanged(
        present::policy_from(policy)
    )));
    p.on_import_confirm(send!(|| E::ImportConfirm));
    p.on_import_cancel(send!(|| E::ImportCancel));
    p.on_start_broker(send!(|| E::StartBroker));
    p.on_advanced_expanded_changed(send!(|v| E::AdvancedExpanded(v)));

    let i = ui.global::<InputTestState>();
    i.on_reset_observations(send!(|| E::ResetObservations));
    i.on_raw_expanded_changed(send!(|v| E::RawExpanded(v)));
    i.on_force_test_pressed(send!(|direction, pressed| E::ForceTestPressed(
        match direction {
            ForceDirection::Left => HoldDirection::Left,
            ForceDirection::Right => HoldDirection::Right,
        },
        pressed
    )));

    let d = ui.global::<DiagnosticsState>();
    d.on_export_support_bundle(send!(|include| E::ExportSupportBundle(include)));
    d.on_bundle_include_private_changed(send!(|v| E::BundleIncludePrivateChanged(v)));
    d.on_severity_filter_changed(send!(|f| E::SeverityFilterChanged(
        present::severity_filter_from(f)
    )));
    d.on_refresh(send!(|| E::DiagnosticsRefresh));
    d.on_counters_expanded_changed(send!(|v| E::CountersExpanded(v)));

    let s = ui.global::<SettingsState>();
    s.on_launch_at_sign_in_changed(send!(|on| E::LaunchAtSignInChanged(on)));
    s.on_start_broker(send!(|| E::StartBroker));
    s.on_stop_broker(send!(|| E::StopBroker));
    s.on_stop_broker_on_exit_changed(send!(|v| E::StopBrokerOnExitChanged(v)));
    s.on_theme_mode_changed(send!(|mode| E::ThemeModeChanged(present::theme_from(mode))));

    let weak = Rc::downgrade(inner);
    ui.window().on_close_requested(move || {
        if let Some(inner) = weak.upgrade() {
            inner.dispatch(E::WindowCloseRequested);
        }
        slint::CloseRequestResponse::KeepWindowShown
    });
}
