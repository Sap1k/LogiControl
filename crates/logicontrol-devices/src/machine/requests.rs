// SPDX-License-Identifier: GPL-3.0-or-later

//! Requests from the service: selection, settings, removal of a saved
//! wheel, and shutdown.

use super::state::{Pending, Run};
use super::{DeviceAction, DeviceMachine, ReplyId, ReplyOutcome, SelectResult, SettingsOrigin};
use logicontrol_common::{ConfigurationId, DeviceId};
use logicontrol_protocol::RuntimeSettings;
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::validate::validate_runtime_settings;

impl DeviceMachine {
    pub(super) fn on_select(&mut self, device: Option<DeviceId>, reply: ReplyId) {
        if self.shutting_down() {
            self.reply(reply, ReplyOutcome::Select(SelectResult::ShutDown));
            return;
        }
        if let Some(id) = device
            && !self.candidates.iter().any(|c| c.id == id)
        {
            self.reply(reply, ReplyOutcome::Select(SelectResult::UnknownDevice));
            return;
        }
        let changes = self.pinned != device || device.is_some() && self.selected != device;
        self.pinned = device;
        if changes {
            self.mark_not_ready();
            self.supersede();
            self.pending.selection_detach = true;
        }
        self.pending.replies.push(reply);
        self.try_start();
    }

    pub(super) fn on_set_settings(
        &mut self,
        settings: RuntimeSettings,
        origin: SettingsOrigin,
        reply: ReplyId,
    ) {
        if self.shutting_down() {
            self.reply(
                reply,
                ReplyOutcome::Settings(Err(ResultCode::DeviceNotReady)),
            );
            return;
        }
        if validate_runtime_settings(&settings).is_err() {
            self.reply(
                reply,
                ReplyOutcome::Settings(Err(ResultCode::InvalidArgument)),
            );
            return;
        }
        let selected = self.candidates.iter().find(|c| Some(c.id) == self.selected);
        if let Some(candidate) = selected {
            let definition = candidate.identity.definition;
            if !definition.steering_range.supports(settings.range_degrees) {
                self.reply(
                    reply,
                    ReplyOutcome::Settings(Err(ResultCode::InvalidArgument)),
                );
                return;
            }
            if origin == SettingsOrigin::Wheel {
                self.settings_by_wheel.insert(candidate.id, settings);
            }
        }
        self.out
            .push(DeviceAction::ApplySettings { settings, reply });
    }

    pub(super) fn on_remove_configuration(
        &mut self,
        configuration: ConfigurationId,
        reply: ReplyId,
    ) {
        if self.shutting_down() {
            self.reply(
                reply,
                ReplyOutcome::Removal(Err(ResultCode::InvalidArgument)),
            );
            return;
        }
        // Queued behind a running transition (for example the detach of the
        // wheel that just left) and decided once it has ended, so the answer
        // does not depend on when the caller asked.
        self.pending.removals.push((configuration, reply));
        if self.op.is_none() && self.transition.is_none() {
            self.process_removals();
        }
    }

    pub(super) fn process_removals(&mut self) {
        for (configuration, reply) in std::mem::take(&mut self.pending.removals) {
            self.remove_configuration(configuration, reply);
        }
    }

    /// Forgets the wheels of `configuration` unless one of them is present
    /// or attached, or the store refuses.
    fn remove_configuration(&mut self, configuration: ConfigurationId, reply: ReplyId) {
        let refuse = ReplyOutcome::Removal(Err(ResultCode::InvalidArgument));
        let ids: Vec<DeviceId> = self
            .registry
            .iter()
            .filter(|(_, record)| record.configuration == configuration)
            .map(|(id, _)| *id)
            .collect();
        let in_use = self.candidates.iter().any(|c| ids.contains(&c.id))
            || self
                .attachment
                .as_ref()
                .is_some_and(|a| ids.contains(&a.device));
        if in_use || !self.resolver.remove_configuration(configuration) {
            self.reply(reply, refuse);
            return;
        }
        for id in ids {
            self.registry.remove(&id);
            self.settings_by_wheel.remove(&id);
            self.attempts.remove(&id);
            if self.pinned == Some(id) {
                self.pinned = None;
            }
            if self.selected == Some(id) {
                self.selected = None;
            }
        }
        self.reply(reply, ReplyOutcome::Removal(Ok(())));
    }

    /// Supersedes the running transition, refuses queued requests, detaches
    /// the wheel (StopAll last) and exits; answered once nothing is attached.
    pub(super) fn on_shutdown(&mut self, reply: ReplyId) {
        match &mut self.run {
            Run::Exited => {
                self.reply(reply, ReplyOutcome::ShutdownComplete);
                return;
            }
            Run::ShuttingDown { replies } => {
                replies.push(reply);
                return;
            }
            Run::Running => {
                self.run = Run::ShuttingDown {
                    replies: vec![reply],
                };
            }
        }
        self.mark_not_ready();
        self.supersede();
        let timers = [
            self.timers.debounce.take(),
            self.timers.power_retry.take(),
            self.timers.transition.take(),
        ];
        for timer in timers {
            self.cancel_timer(timer);
        }
        for pending in std::mem::take(&mut self.pending.replies) {
            self.reply(pending, ReplyOutcome::Select(SelectResult::ShutDown));
        }
        for (_, reply) in std::mem::take(&mut self.pending.removals) {
            self.reply(
                reply,
                ReplyOutcome::Removal(Err(ResultCode::InvalidArgument)),
            );
        }
        self.pending = Pending::default();
        self.try_start();
    }
}
