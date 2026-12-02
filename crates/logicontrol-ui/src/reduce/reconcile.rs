// SPDX-License-Identifier: GPL-3.0-or-later

//! What must run after every event.

use super::*;

/// Re-derives running activities from the state after every event.
pub fn reconcile(s: &mut AppState, fx: &mut Fx) {
    if let Some(hold) = s.force.held
        && !force_allowed(s, &hold)
    {
        force_stop(s, None, fx);
    }
    reconcile_input(s, fx);
}
