// SPDX-License-Identifier: GPL-3.0-or-later

//! Ports of `DiagnosticBufferTests.cs` plus ring, paging and writer tests.

mod common;

use common::TestClock;
use logicontrol_common::{DiagnosticSink, Severity};
use logicontrol_store::{DiagnosticBuffer, DiagnosticOptions};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_LOG_BYTES: u64 = 1_048_576;

fn buffer(dir: Option<&Path>) -> DiagnosticBuffer {
    DiagnosticBuffer::new(DiagnosticOptions::new(
        dir.map(Path::to_path_buf),
        Arc::new(TestClock::new()),
    ))
}

fn logs(dir: &Path) -> Vec<(String, u64)> {
    let mut files: Vec<(String, u64)> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_name().to_string_lossy().starts_with("broker.log"))
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                e.metadata().unwrap().len(),
            )
        })
        .collect();
    files.sort();
    files
}

#[test]
fn flood_keeps_ring_and_all_three_utf8_log_files_within_their_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let buffer = buffer(Some(dir.path()));
    let unicode = "\u{754c}".repeat(600);
    // `record` drops lines by design when the writer falls behind (see
    // `record_never_blocks_on_a_stalled_writer`). This test is about rotation,
    // so it feeds the writer in batches far below the queue capacity (1024)
    // and drains it between them; then every line is guaranteed to reach disk.
    for i in 0..1_500 {
        buffer.add(Severity::Info, "test", &format!("{i}: {unicode}"));
        if i % 100 == 99 {
            assert!(buffer.flush());
        }
    }
    buffer.add(Severity::Info, "test", "latest event");
    assert!(buffer.flush());
    assert_eq!(buffer.dropped_lines(), 0, "precondition: nothing dropped");
    assert_eq!(buffer.io_errors(), 0);

    let snapshot = buffer.snapshot();
    assert_eq!(snapshot.len(), 256);
    assert_eq!(snapshot[0].message, "latest event");
    assert!(snapshot.iter().all(|e| e.message.chars().count() <= 512));
    let files = logs(dir.path());
    assert_eq!(files.len(), 3, "{files:?}");
    assert!(
        files
            .iter()
            .all(|(_, len)| (1..=MAX_LOG_BYTES).contains(len))
    );
    drop(buffer);
    let restarted = self::buffer(Some(dir.path()));
    let snapshot = restarted.snapshot();
    assert_eq!(snapshot[0].message, "latest event");
    assert!((1..=256).contains(&snapshot.len()));
}

#[test]
fn rotation_happens_before_next_record_would_exceed_limit() {
    let dir = tempfile::tempdir().unwrap();
    let buffer = buffer(Some(dir.path()));
    let path = dir.path().join("broker.log");
    std::fs::File::create(&path)
        .unwrap()
        .set_len(MAX_LOG_BYTES - 1)
        .unwrap();
    buffer.add(Severity::Info, "test", "one more record");
    assert!(buffer.flush());
    assert_eq!(
        std::fs::metadata(dir.path().join("broker.log.1"))
            .unwrap()
            .len(),
        MAX_LOG_BYTES - 1
    );
    assert!((1..=1024).contains(&std::fs::metadata(&path).unwrap().len()));
}

#[test]
fn oversized_existing_logs_retain_bounded_tail_and_damaged_lines_do_not_hide_later_events() {
    let dir = tempfile::tempdir().unwrap();
    let line = "\ncorrupt record\n{\"timestamp\":\"2026-03-02T08:30:15+02:00\",\"severity\":\"info\",\"area\":\"test\",\"message\":\"retained tail\"}\n";
    for i in 0..3 {
        let name = if i == 0 {
            "broker.log".to_owned()
        } else {
            format!("broker.log.{i}")
        };
        let path = dir.path().join(name);
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_LOG_BYTES * 10).unwrap();
        drop(file);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut file, line.as_bytes()).unwrap();
    }
    let buffer = buffer(Some(dir.path()));
    let snapshot = buffer.snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].message, "retained tail");
    assert_eq!(snapshot[0].severity, Severity::Info);
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        assert!(entry.unwrap().metadata().unwrap().len() <= MAX_LOG_BYTES);
    }
}

#[test]
fn unavailable_log_directory_does_not_discard_in_memory_events() {
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("not-a-directory");
    std::fs::write(&blocked, "occupied").unwrap();
    let buffer = buffer(Some(&blocked));
    buffer.add(Severity::Warning, "test", "in memory");
    assert!(buffer.flush());
    let snapshot = buffer.snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].message, "in memory");
    assert_eq!(buffer.io_errors(), 1);
}

#[test]
fn log_lines_are_compact_serde_json() {
    let dir = tempfile::tempdir().unwrap();
    let buffer = buffer(Some(dir.path()));
    buffer.record(
        Severity::Warning,
        "Hid",
        "Write \"failed\" <retry> & continue \u{2014} caf\u{e9}".into(),
    );
    assert!(buffer.flush());
    let text = std::fs::read_to_string(dir.path().join("broker.log")).unwrap();
    assert_eq!(
        text,
        "{\"timestamp\":\"2026-11-28T10:15:00Z\",\"severity\":\"warning\",\"area\":\"Hid\",\"message\":\"Write \\\"failed\\\" <retry> & continue \u{2014} caf\u{e9}\"}\n"
    );
    // A line in the old .NET format is skipped on load, not misread.
    drop(buffer);
    std::fs::write(
        dir.path().join("broker.log"),
        "{\"Timestamp\":\"2026-03-02T08:30:15+02:00\",\"Severity\":\"information\",\"Area\":\"t\",\"Message\":\"m\"}\n",
    )
    .unwrap();
    assert!(self::buffer(Some(dir.path())).snapshot().is_empty());
}

#[test]
fn ring_wraps_and_pages_newest_first_with_severity_filter() {
    let buffer = buffer(None);
    for i in 0..300 {
        let severity = match i % 3 {
            0 => Severity::Info,
            1 => Severity::Warning,
            _ => Severity::Error,
        };
        buffer.add(severity, "test", &format!("{i}"));
    }
    let all = buffer.page(0, 256, None).unwrap();
    assert_eq!(all.total_count, 256);
    assert_eq!(all.entries[0].message, "299");
    assert_eq!(all.entries[255].message, "44");
    let page = buffer.page(10, 5, None).unwrap();
    let messages: Vec<&str> = page.entries.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(messages, ["289", "288", "287", "286", "285"]);
    let errors = buffer.page(0, 3, Some(Severity::Error)).unwrap();
    assert!(errors.entries.iter().all(|e| e.severity == Severity::Error));
    assert_eq!(errors.entries[0].message, "299");
    assert_eq!(errors.total_count, 86);
    let warnings_up = buffer.page(0, 256, Some(Severity::Warning)).unwrap();
    assert_eq!(warnings_up.total_count, 171);
    assert!(buffer.page(1000, 10, None).unwrap().entries.is_empty());
    assert!(buffer.page(0, 0, None).is_err());
    assert!(buffer.page(0, 257, None).is_err());
}

#[test]
fn long_text_is_truncated_without_panicking() {
    let buffer = buffer(None);
    buffer.add(Severity::Info, &"a".repeat(100), &"🚗".repeat(600));
    let entry = &buffer.snapshot()[0];
    assert_eq!(entry.area.len(), 64);
    assert_eq!(entry.message.chars().count(), 512);
    buffer.add(Severity::Info, "", "");
    assert_eq!(buffer.snapshot().len(), 2);
}

#[test]
fn record_never_blocks_on_a_stalled_writer() {
    let dir = tempfile::tempdir().unwrap();
    let mut options =
        DiagnosticOptions::new(Some(dir.path().to_path_buf()), Arc::new(TestClock::new()));
    options.queue_capacity = 4;
    let buffer = DiagnosticBuffer::new(options);
    {
        let _stall = buffer.stall_writer_for_tests();
        let started = Instant::now();
        for i in 0..1000 {
            buffer.record(Severity::Info, "test", format!("event {i}"));
        }
        // Loose bound: 1000 records with a stalled writer finish quickly.
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            buffer.dropped_lines() >= 990,
            "dropped {}",
            buffer.dropped_lines()
        );
        assert_eq!(buffer.snapshot()[0].message, "event 999");
    }
    assert!(buffer.flush());
    let text = std::fs::read_to_string(dir.path().join("broker.log")).unwrap();
    let written = text.lines().count() as u64;
    assert_eq!(written + buffer.dropped_lines(), 1000);
}

#[test]
fn flush_returns_only_after_every_earlier_line_and_rotation_is_done() {
    let dir = tempfile::tempdir().unwrap();
    let mut options =
        DiagnosticOptions::new(Some(dir.path().to_path_buf()), Arc::new(TestClock::new()));
    options.queue_capacity = 64;
    let buffer = DiagnosticBuffer::new(options);
    // A nearly full current log, so the queued lines force a rotation.
    std::fs::File::create(dir.path().join("broker.log"))
        .unwrap()
        .set_len(MAX_LOG_BYTES - 10)
        .unwrap();
    {
        // Queue lines while the writer cannot run; nothing reaches disk yet.
        let _stall = buffer.stall_writer_for_tests();
        for i in 0..32 {
            buffer.record(Severity::Info, "test", format!("queued {i}"));
        }
        assert!(!dir.path().join("broker.log.1").exists());
    }
    assert!(buffer.flush());
    assert_eq!(buffer.dropped_lines(), 0);
    assert_eq!(
        std::fs::metadata(dir.path().join("broker.log.1"))
            .unwrap()
            .len(),
        MAX_LOG_BYTES - 10,
        "the rotation happened before flush returned"
    );
    let text = std::fs::read_to_string(dir.path().join("broker.log")).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 32);
    assert!(lines[0].contains("queued 0") && lines[31].contains("queued 31"));
}
