// SPDX-License-Identifier: GPL-3.0-or-later

//! [`InlineDriver`]: runs a [`DeviceMachine`] on the caller's thread with a
//! manual clock. Operations execute inline through the same executor as the
//! threaded driver, or are held for the caller to complete. Deterministic;
//! intended for tests here and in other crates.

use crate::executor::{Executor, HidBackend, OpControl};
use crate::link::{AttachId, OutputLink, WheelConfigResolver};
use crate::machine::{
    DeviceAction, DeviceEvent, DeviceMachine, ReplyId, ReplyOutcome, SelectResult, SettingsOrigin,
    TimerId,
};
use crate::options::DeviceOptions;
use crate::snapshot::DeviceSnapshot;
use logicontrol_common::{ConfigurationId, DeviceId, DiagnosticSink, Micros};
use logicontrol_protocol::RuntimeSettings;
use logicontrol_protocol::ipc::ResultCode;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

/// Upper bound of timer firings per [`InlineDriver::settle`] call.
const SETTLE_LIMIT: usize = 100_000;

/// A single-threaded, manual-time driver for a [`DeviceMachine`].
pub struct InlineDriver {
    machine: DeviceMachine,
    executor: Executor,
    now: Micros,
    timers: BTreeMap<TimerId, Micros>,
    queue: VecDeque<DeviceAction>,
    cancelled: HashSet<u64>,
    hold: bool,
    next_reply: u64,
    replies: HashMap<ReplyId, ReplyOutcome>,
    log: Vec<DeviceAction>,
    last_ready: bool,
}

impl InlineDriver {
    /// A driver at time zero.
    pub fn new(
        options: DeviceOptions,
        backend: HidBackend,
        link: Arc<dyn OutputLink>,
        resolver: Arc<dyn WheelConfigResolver>,
        diagnostics: Arc<dyn DiagnosticSink>,
    ) -> Self {
        let machine = DeviceMachine::new(options, resolver, diagnostics);
        let options = *machine.options();
        Self {
            machine,
            executor: Executor {
                backend,
                link,
                options,
            },
            now: Micros::ZERO,
            timers: BTreeMap::new(),
            queue: VecDeque::new(),
            cancelled: HashSet::new(),
            hold: false,
            next_reply: 1,
            replies: HashMap::new(),
            log: Vec::new(),
            last_ready: false,
        }
    }

    /// The machine.
    pub fn machine(&self) -> &DeviceMachine {
        &self.machine
    }

    /// The current snapshot.
    pub fn snapshot(&self) -> &DeviceSnapshot {
        self.machine.snapshot()
    }

    /// Current manual time.
    pub fn now(&self) -> Micros {
        self.now
    }

    /// Every action the machine emitted so far, in order.
    pub fn actions(&self) -> &[DeviceAction] {
        &self.log
    }

    /// Clears the action log.
    pub fn clear_actions(&mut self) {
        self.log.clear();
    }

    /// When `true`, operations are queued instead of executed (see
    /// [`held`](Self::held), [`run_next`](Self::run_next), [`complete_next`](Self::complete_next)).
    pub fn set_hold(&mut self, hold: bool) {
        self.hold = hold;
    }

    /// Operations waiting to execute.
    pub fn held(&self) -> impl Iterator<Item = &DeviceAction> {
        self.queue.iter()
    }

    /// Armed timers and their due times.
    pub fn timers(&self) -> &BTreeMap<TimerId, Micros> {
        &self.timers
    }

    /// Delivers an event.
    pub fn send(&mut self, event: DeviceEvent) {
        let actions = self.machine.handle(self.now, event);
        self.process(actions);
        if !self.hold {
            self.run_ops();
        }
    }

    fn process(&mut self, actions: Vec<DeviceAction>) {
        for action in actions {
            self.log.push(action.clone());
            match action {
                DeviceAction::Schedule { timer, at } => {
                    self.timers.insert(timer, at);
                }
                DeviceAction::CancelTimer { timer } => {
                    self.timers.remove(&timer);
                }
                DeviceAction::CancelOperation { op } => {
                    self.cancelled.insert(op.0);
                }
                DeviceAction::ApplySettings { settings, reply } => {
                    let outcome = self
                        .executor
                        .link
                        .apply_settings(&settings)
                        .map_err(|_| ResultCode::Timeout);
                    self.replies.insert(reply, ReplyOutcome::Settings(outcome));
                }
                DeviceAction::Reply { reply, outcome } => {
                    self.replies.insert(reply, outcome);
                }
                DeviceAction::Publish => {
                    let ready = self.machine.snapshot().ready;
                    if ready != self.last_ready {
                        self.last_ready = ready;
                        self.executor.link.device_ready_changed(ready);
                    }
                }
                DeviceAction::Exit => {}
                operation => self.queue.push_back(operation),
            }
        }
    }

    /// Executes queued operations (and any they cause) until none is left.
    pub fn run_ops(&mut self) {
        while self.run_next() {}
    }

    /// Executes the next queued operation. Returns `false` when none was queued.
    pub fn run_next(&mut self) -> bool {
        let Some(action) = self.queue.pop_front() else {
            return false;
        };
        let control = OpControl::default();
        if action
            .operation()
            .is_some_and(|op| self.cancelled.contains(&op.0))
        {
            control.cancel();
        }
        if let Some(event) = self.executor.execute(action, &control) {
            let actions = self.machine.handle(self.now, event);
            self.process(actions);
        }
        true
    }

    /// Removes the next queued operation without executing it and delivers
    /// `complete(action)` instead. Returns `false` when none was queued.
    pub fn complete_next(&mut self, complete: impl FnOnce(&DeviceAction) -> DeviceEvent) -> bool {
        let Some(action) = self.queue.pop_front() else {
            return false;
        };
        let event = complete(&action);
        let actions = self.machine.handle(self.now, event);
        self.process(actions);
        true
    }

    /// Whether `op` was cancelled by the machine.
    pub fn was_cancelled(&self, action: &DeviceAction) -> bool {
        action
            .operation()
            .is_some_and(|op| self.cancelled.contains(&op.0))
    }

    fn fire_next_due(&mut self, limit: Micros) -> bool {
        let due = self
            .timers
            .iter()
            .filter(|(_, at)| **at <= limit)
            .min_by_key(|(id, at)| (**at, **id))
            .map(|(id, at)| (*id, *at));
        let Some((timer, at)) = due else {
            return false;
        };
        self.timers.remove(&timer);
        if at > self.now {
            self.now = at;
        }
        self.send(DeviceEvent::Timer(timer));
        true
    }

    /// Moves time forward by `span`, firing due timers in order.
    pub fn advance(&mut self, span: Micros) {
        let target = self.now.saturating_add(span);
        while self.fire_next_due(target) {}
        self.now = target;
    }

    /// Runs operations and moves time through timers until no transition is
    /// in progress (armed debounce or power-retry timers are left alone
    /// unless a transition is running).
    pub fn settle(&mut self) {
        for _ in 0..SETTLE_LIMIT {
            if !self.hold {
                self.run_ops();
            }
            if !self.machine.transition_active() && self.machine.is_idle() {
                return;
            }
            if self.hold && !self.queue.is_empty() {
                return;
            }
            if !self.fire_next_due(Micros::MAX) {
                return;
            }
        }
    }

    /// Like the legacy `ScanOnceAsync`: scan now and settle.
    pub fn scan_once(&mut self) {
        self.send(DeviceEvent::ScanNow);
        self.settle();
    }

    fn reply_id(&mut self) -> ReplyId {
        let reply = ReplyId(self.next_reply);
        self.next_reply += 1;
        reply
    }

    /// Takes the answer to `reply`, if it arrived.
    pub fn take_reply(&mut self, reply: ReplyId) -> Option<ReplyOutcome> {
        self.replies.remove(&reply)
    }

    /// Sends a selection and returns its reply id without settling.
    pub fn start_select(&mut self, device: Option<DeviceId>) -> ReplyId {
        let reply = self.reply_id();
        self.send(DeviceEvent::Select { device, reply });
        reply
    }

    /// Selects and settles. `None` if the transition is still held.
    pub fn select(&mut self, device: Option<DeviceId>) -> Option<SelectResult> {
        let reply = self.start_select(device);
        self.settle();
        match self.take_reply(reply) {
            Some(ReplyOutcome::Select(result)) => Some(result),
            _ => None,
        }
    }

    /// Sets the wheel's own runtime settings ([`SettingsOrigin::Wheel`]).
    pub fn set_settings(&mut self, settings: RuntimeSettings) -> Result<(), ResultCode> {
        self.set_settings_from(settings, SettingsOrigin::Wheel)
    }

    /// Applies a game profile's settings ([`SettingsOrigin::Profile`]).
    pub fn apply_profile_settings(&mut self, settings: RuntimeSettings) -> Result<(), ResultCode> {
        self.set_settings_from(settings, SettingsOrigin::Profile)
    }

    fn set_settings_from(
        &mut self,
        settings: RuntimeSettings,
        origin: SettingsOrigin,
    ) -> Result<(), ResultCode> {
        let reply = self.reply_id();
        self.send(DeviceEvent::SetSettings {
            settings,
            origin,
            reply,
        });
        match self.take_reply(reply) {
            Some(ReplyOutcome::Settings(result)) => result,
            _ => Err(ResultCode::InternalError),
        }
    }

    /// Removes a saved wheel configuration.
    pub fn remove_configuration(
        &mut self,
        configuration: ConfigurationId,
    ) -> Result<(), ResultCode> {
        let reply = self.reply_id();
        self.send(DeviceEvent::RemoveConfiguration {
            configuration,
            reply,
        });
        if !self.replies.contains_key(&reply) {
            // Queued behind a running transition.
            self.settle();
        }
        match self.take_reply(reply) {
            Some(ReplyOutcome::Removal(result)) => result,
            _ => Err(ResultCode::InternalError),
        }
    }

    /// Reports an output fault for `attach`.
    pub fn report_output_fault(&mut self, attach: AttachId) {
        self.send(DeviceEvent::OutputFault { attach });
    }

    /// Shuts down and settles. Returns `true` once the machine exited.
    pub fn shutdown(&mut self) -> bool {
        let reply = self.reply_id();
        self.send(DeviceEvent::Shutdown { reply });
        self.settle();
        self.machine.has_exited()
    }
}
