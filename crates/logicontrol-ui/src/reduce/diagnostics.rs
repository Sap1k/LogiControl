// SPDX-License-Identifier: GPL-3.0-or-later

//! The Diagnostics page.

use super::*;

pub(super) fn fetch_diagnostics(s: &mut AppState, fx: &mut Fx) {
    if !s.connection.is_connected() || s.page != Page::Diagnostics || !s.window.visible {
        return;
    }
    if s.diagnostics.snapshot_in_flight.is_none() {
        let id = send(s, fx, Purpose::Diagnostics, Request::Diagnostics);
        s.diagnostics.snapshot_in_flight = Some(id);
    }
    if s.diagnostics.events_in_flight.is_none() {
        let min_severity = match s.diagnostics.filter {
            SeverityFilter::All => None,
            SeverityFilter::WarningsAndErrors => Some(Severity::Warning),
            SeverityFilter::ErrorsOnly => Some(Severity::Error),
        };
        let id = send(
            s,
            fx,
            Purpose::DiagnosticEvents,
            Request::DiagnosticEvents(DiagnosticPageRequest {
                offset: 0,
                count: VISIBLE_EVENTS,
                min_severity,
            }),
        );
        s.diagnostics.events_in_flight = Some(id);
    }
}
