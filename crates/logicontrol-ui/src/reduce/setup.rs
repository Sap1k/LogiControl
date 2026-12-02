// SPDX-License-Identifier: GPL-3.0-or-later

//! The force-feedback provider status and setup runs.

use super::*;

/// Single-flight provider status read.
pub(super) fn read_provider(s: &mut AppState, fx: &mut Fx) {
    if s.provider.reading {
        s.provider.reread = true;
        return;
    }
    s.provider.reading = true;
    fx.push(Effect::ReadProviderStatus);
}

/// Which actions the current status offers.
pub fn action_allowed(s: &AppState, action: SetupAction) -> bool {
    let Some(state) = s.provider.status.as_ref().map(|p| p.state) else {
        return false;
    };
    match action {
        SetupAction::Install => state == ProviderState::NotInstalled,
        SetupAction::Repair => {
            matches!(state, ProviderState::NeedsRepair | ProviderState::Installed)
        }
        SetupAction::Replace => state == ProviderState::ForeignProvider,
        SetupAction::Uninstall => {
            matches!(state, ProviderState::Installed | ProviderState::NeedsRepair)
        }
    }
}

pub(super) fn setup_finished(s: &mut AppState, outcome: SetupOutcome, fx: &mut Fx) {
    let Some(action) = s.provider.running.take() else {
        return;
    };
    let (kind, text) = strings::setup_headline(action, &outcome);
    // A declined prompt changed nothing and has nothing more to show.
    let details = (outcome != SetupOutcome::Declined).then_some(MessageAction::SetupDetails);
    post(s, "setup", kind, "", &text, details);
    s.provider.last = Some((action, outcome));
    s.provider.open_groups.clear();
    s.provider.log_expanded = false;
    read_provider(s, fx);
}
