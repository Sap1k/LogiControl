// SPDX-License-Identifier: GPL-3.0-or-later

//! The Diagnostics page.

use super::*;

pub(super) fn detail(label: &str, value: impl AsRef<str>) -> DetailRow {
    DetailRow {
        label: ss(label),
        value: ss(value),
    }
}

/// Stable key for an event row: timestamp plus a hash of its text, with an
/// occurrence suffix for identical events.
pub(super) fn event_keys(events: &[DiagnosticEntry]) -> Vec<String> {
    let mut seen: HashMap<String, u32> = HashMap::new();
    events
        .iter()
        .map(|e| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            e.area.hash(&mut h);
            e.message.hash(&mut h);
            let base = format!("{}-{:016x}", e.timestamp.unix_timestamp_nanos(), h.finish());
            let n = seen.entry(base.clone()).or_insert(0);
            *n += 1;
            if *n == 1 { base } else { format!("{base}#{n}") }
        })
        .collect()
}

pub(super) fn diagnostics(s: &AppState) -> DiagnosticsView {
    let (_, title, detail_text, health_kind) = status(s);
    let d = &s.diagnostics;
    let snap = d.snapshot.as_ref().filter(|_| s.connection.is_connected());
    let info = s
        .broker_info
        .as_ref()
        .filter(|_| s.connection.is_connected());
    let version = snap
        .map(|x| x.broker_version.clone())
        .or_else(|| info.map(|i| i.version.clone()))
        .unwrap_or_else(|| strings::NOT_AVAILABLE.into());
    let protocol = info.map_or_else(
        || strings::NOT_AVAILABLE.to_owned(),
        |i| format!("{}.{}", i.protocol_major, i.protocol_minor),
    );
    let os = snap.map_or(strings::NOT_AVAILABLE.to_owned(), |x| {
        x.operating_system.clone()
    });
    let mi = match snap.map(|x| x.memory_integrity_enabled) {
        Some(Some(true)) => strings::MEMORY_INTEGRITY_ON,
        Some(Some(false)) => strings::MEMORY_INTEGRITY_OFF,
        _ => strings::MEMORY_INTEGRITY_UNKNOWN,
    };
    let t = snap.map(|x| x.telemetry).unwrap_or_default();
    let counter = |label: &str, v: u64| detail(label, strings::count(v));
    let page = d.events.as_ref().filter(|_| s.connection.is_connected());
    let entries = page.map_or(&[][..], |p| p.entries.as_slice());
    let keys = event_keys(entries);
    let time_format = format_description!("[hour]:[minute]:[second]");
    DiagnosticsView {
        health_title: ss(title),
        health_detail: ss(detail_text),
        health_kind,
        health_details: vec![
            detail(strings::LABEL_BROKER_VERSION, version),
            detail(strings::LABEL_PROTOCOL, protocol),
            detail(strings::LABEL_OS, os),
            detail(strings::LABEL_MEMORY_INTEGRITY, mi),
        ],
        counters: vec![
            counter(strings::LABEL_TICKS, t.ticks),
            counter(strings::LABEL_MISSED, t.missed_deadlines),
            counter(strings::LABEL_OVERRUNS, t.overruns),
            counter(strings::LABEL_COMMANDS, t.commands),
            counter(strings::LABEL_HID_SUBMISSIONS, t.hid_submissions),
            counter(strings::LABEL_HID_COMPLETIONS, t.hid_completions),
            counter(strings::LABEL_WRITE_FAILURES, t.write_failures),
            counter(strings::LABEL_QUEUE_DEPTH, t.maximum_queue_depth),
        ],
        counters_expanded: d.counters_expanded,
        bundle_include_private: s.preferences.bundle_include_private,
        events: entries
            .iter()
            .zip(keys)
            .map(|(e, key)| EventRow {
                key: ss(key),
                time: ss(local_time(e.timestamp, s)
                    .format(time_format)
                    .unwrap_or_default()),
                severity: severity_kind(e.severity),
                severity_text: ss(strings::severity(e.severity)),
                area: ss(&e.area),
                message: ss(&e.message),
            })
            .collect(),
        events_summary: ss(strings::events_summary(
            entries.len(),
            page.map_or(0, |p| p.total_count as usize),
        )),
        severity_filter: d.filter.into(),
        events_loading: d.events_stale && page.is_some(),
    }
}
