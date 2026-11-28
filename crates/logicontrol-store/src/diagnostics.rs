// SPDX-License-Identifier: GPL-3.0-or-later

//! The diagnostic ring buffer and its rotating JSONL log, ported from the
//! legacy `DiagnosticBuffer`.
//!
//! [`DiagnosticSink::record`] only locks the in-memory ring briefly and hands
//! the log line to a writer thread through a bounded queue; when the queue is
//! full the line is dropped and counted. The 500 Hz thread may call it.

use crate::json::{self, parse_timestamp, property, write_string};
use crate::text::{is_blank, truncate_utf16};
use crate::{StoreError, WallClock};
use logicontrol_common::{DiagnosticSink, Severity};
use logicontrol_protocol::control::{DiagnosticEntry, DiagnosticEventPage};
use logicontrol_protocol::ipc::{ErrorKind, ResultCode};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

/// Entries kept in memory.
pub const CAPACITY: usize = 256;
/// Size limit of each log file, in bytes.
pub const MAX_LOG_BYTES: u64 = 1_048_576;
/// `broker.log`, `broker.log.1`, `broker.log.2`.
pub const MAX_LOG_FILES: usize = 3;
/// Longest area, in UTF-16 units (longer text is truncated).
pub const MAX_AREA_UNITS: usize = 64;
/// Longest message, in UTF-16 units (longer text is truncated).
pub const MAX_MESSAGE_UNITS: usize = 512;
/// Name of the current log file.
pub const LOG_FILE_NAME: &str = "broker.log";
/// Default number of log lines waiting for the writer thread.
pub const DEFAULT_QUEUE_CAPACITY: usize = 1024;

/// Construction options for [`DiagnosticBuffer`].
#[derive(Clone)]
pub struct DiagnosticOptions {
    /// Directory for `broker.log*`; `None` keeps events in memory only.
    pub log_directory: Option<PathBuf>,
    /// Timestamp source.
    pub clock: Arc<dyn WallClock>,
    /// Lines that may wait for the writer before new ones are dropped (≥ 1).
    pub queue_capacity: usize,
}

impl DiagnosticOptions {
    pub fn new(log_directory: Option<PathBuf>, clock: Arc<dyn WallClock>) -> Self {
        Self {
            log_directory,
            clock,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
        }
    }
}

enum Message {
    Line(String),
    Flush(mpsc::Sender<()>),
}

struct Shared {
    ring: Mutex<VecDeque<DiagnosticEntry>>,
    dropped: AtomicU64,
    io_errors: AtomicU64,
    /// Held by the writer around each batch; tests hold it to stall the writer.
    io_gate: Mutex<()>,
}

/// In-memory diagnostic ring (256 entries) plus the rotating `broker.log`.
pub struct DiagnosticBuffer {
    shared: Arc<Shared>,
    clock: Arc<dyn WallClock>,
    sender: Mutex<Option<SyncSender<Message>>>,
    writer: Mutex<Option<(JoinHandle<()>, Receiver<()>)>>,
}

impl std::fmt::Debug for DiagnosticBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiagnosticBuffer")
            .field("dropped", &self.dropped_lines())
            .field("io_errors", &self.io_errors())
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Maps a severity string from either log format (legacy lower-case words or
/// the Rust names) to [`Severity`]; unknown text is `Info`.
fn parse_severity(text: &str) -> Severity {
    match text.trim().to_ascii_lowercase().as_str() {
        "trace" | "debug" | "verbose" => Severity::Trace,
        "warning" | "warn" => Severity::Warning,
        "error" | "critical" | "fatal" => Severity::Error,
        _ => Severity::Info,
    }
}

/// One log line in the legacy format: compact JSON with PascalCase names
/// (`System.Text.Json` defaults), terminated by `\n`.
fn log_line(entry: &DiagnosticEntry) -> String {
    let mut line = String::with_capacity(entry.message.len() + 96);
    line.push_str("{\"Timestamp\":");
    json::push_timestamp(&mut line, entry.timestamp);
    line.push_str(",\"Severity\":");
    write_string(&mut line, entry.severity.as_str());
    line.push_str(",\"Area\":");
    write_string(&mut line, &entry.area);
    line.push_str(",\"Message\":");
    write_string(&mut line, &entry.message);
    line.push_str("}\n");
    line
}

fn parse_line(line: &str) -> Option<DiagnosticEntry> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    let object = value.as_object()?;
    let text = |name: &str| property(object, name).and_then(|v| v.as_str());
    let (severity, area, message) = (text("Severity")?, text("Area")?, text("Message")?);
    if is_blank(severity) || is_blank(area) || is_blank(message) {
        return None;
    }
    Some(DiagnosticEntry {
        timestamp: parse_timestamp(text("Timestamp")?)?,
        severity: parse_severity(severity),
        area: truncate_utf16(area, MAX_AREA_UNITS).to_owned(),
        message: truncate_utf16(message, MAX_MESSAGE_UNITS).to_owned(),
    })
}

fn log_path(directory: &Path, index: usize) -> PathBuf {
    if index == 0 {
        directory.join(LOG_FILE_NAME)
    } else {
        directory.join(format!("{LOG_FILE_NAME}.{index}"))
    }
}

/// Trims an oversized log to its last [`MAX_LOG_BYTES`] bytes, starting after
/// the first newline in that tail so only complete lines remain.
fn bound_existing_log(path: &Path) -> std::io::Result<()> {
    let mut file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let length = file.metadata()?.len();
    if length <= MAX_LOG_BYTES {
        return Ok(());
    }
    let mut tail = vec![0u8; MAX_LOG_BYTES as usize];
    file.seek(SeekFrom::End(-(MAX_LOG_BYTES as i64)))?;
    file.read_exact(&mut tail)?;
    let start = tail
        .iter()
        .position(|b| *b == b'\n')
        .map_or(tail.len(), |index| index + 1);
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&tail[start..])?;
    file.set_len((tail.len() - start) as u64)?;
    Ok(())
}

fn load_recent(directory: &Path) -> Vec<DiagnosticEntry> {
    for index in 0..MAX_LOG_FILES {
        let _ = bound_existing_log(&log_path(directory, index));
    }
    let Ok(bytes) = std::fs::read(log_path(directory, 0)) else {
        return Vec::new();
    };
    if bytes.len() as u64 > MAX_LOG_BYTES {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut entries: VecDeque<DiagnosticEntry> = VecDeque::with_capacity(CAPACITY);
    for line in text.split('\n') {
        // A damaged line never hides the valid lines after it.
        if let Some(entry) = parse_line(line.trim_end_matches('\r')) {
            if entries.len() == CAPACITY {
                entries.pop_front();
            }
            entries.push_back(entry);
        }
    }
    entries.into()
}

/// The writer thread's file state.
struct LogWriter {
    directory: PathBuf,
    file: Option<(File, u64)>,
}

impl LogWriter {
    fn rotate(&mut self) -> std::io::Result<()> {
        self.file = None;
        let current = log_path(&self.directory, 0);
        let first = log_path(&self.directory, 1);
        let second = log_path(&self.directory, 2);
        if second.exists() {
            std::fs::remove_file(&second)?;
        }
        if first.exists() {
            std::fs::rename(&first, &second)?;
        }
        std::fs::rename(&current, &first)
    }

    fn open(&mut self) -> std::io::Result<()> {
        if self.file.is_none() {
            std::fs::create_dir_all(&self.directory)?;
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_path(&self.directory, 0))?;
            let length = file.metadata()?.len();
            self.file = Some((file, length));
        }
        Ok(())
    }

    /// Appends one record, rotating first when it would push the current file
    /// past [`MAX_LOG_BYTES`] (the legacy rule).
    fn append(&mut self, line: &str) -> std::io::Result<()> {
        self.open()?;
        let record = line.len() as u64;
        if let Some((_, length)) = &self.file
            && *length > 0
            && *length + record > MAX_LOG_BYTES
        {
            self.rotate()?;
            self.open()?;
        }
        if let Some((file, length)) = &mut self.file {
            file.write_all(line.as_bytes())?;
            *length += record;
        }
        Ok(())
    }
}

fn writer_loop(
    shared: Arc<Shared>,
    directory: PathBuf,
    receiver: Receiver<Message>,
    done: mpsc::Sender<()>,
) {
    let mut writer = LogWriter {
        directory,
        file: None,
    };
    while let Ok(first) = receiver.recv() {
        let _gate = lock(&shared.io_gate);
        // The file is reopened per batch so external rotation or truncation
        // (and a directory that appears later) is noticed.
        writer.file = None;
        let mut next = Some(first);
        while let Some(message) = next.take() {
            match message {
                Message::Line(line) => {
                    if writer.append(&line).is_err() {
                        writer.file = None;
                        shared.io_errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Message::Flush(ack) => {
                    if let Some((file, _)) = &mut writer.file
                        && file.flush().is_err()
                    {
                        shared.io_errors.fetch_add(1, Ordering::Relaxed);
                    }
                    let _ = ack.send(());
                }
            }
            next = receiver.try_recv().ok();
        }
        writer.file = None;
    }
    let _ = done.send(());
}

impl DiagnosticBuffer {
    /// Creates the buffer. With a log directory, oversized `broker.log*` files
    /// are first trimmed to their tail and the newest 256 valid entries of
    /// `broker.log` are loaded; then a writer thread is started.
    pub fn new(options: DiagnosticOptions) -> Self {
        let initial = options
            .log_directory
            .as_deref()
            .map(load_recent)
            .unwrap_or_default();
        let shared = Arc::new(Shared {
            ring: Mutex::new(initial.into()),
            dropped: AtomicU64::new(0),
            io_errors: AtomicU64::new(0),
            io_gate: Mutex::new(()),
        });
        let (sender, writer) = match options.log_directory {
            Some(directory) => {
                let (sender, receiver) = mpsc::sync_channel(options.queue_capacity.max(1));
                let (done_tx, done_rx) = mpsc::channel();
                let thread_shared = Arc::clone(&shared);
                match std::thread::Builder::new()
                    .name("logicontrol-diagnostic-log".into())
                    .spawn(move || writer_loop(thread_shared, directory, receiver, done_tx))
                {
                    Ok(handle) => (Some(sender), Some((handle, done_rx))),
                    Err(_) => {
                        shared.io_errors.fetch_add(1, Ordering::Relaxed);
                        (None, None)
                    }
                }
            }
            None => (None, None),
        };
        Self {
            shared,
            clock: options.clock,
            sender: Mutex::new(sender),
            writer: Mutex::new(writer),
        }
    }

    /// Adds an entry with an owned area (for callers without a `'static` str).
    pub fn add(&self, severity: Severity, area: &str, message: &str) {
        let entry = DiagnosticEntry {
            timestamp: json::to_ticks_precision(self.clock.now()),
            severity,
            area: truncate_utf16(area, MAX_AREA_UNITS).to_owned(),
            message: truncate_utf16(message, MAX_MESSAGE_UNITS).to_owned(),
        };
        let line = self.has_log().then(|| log_line(&entry));
        {
            let mut ring = lock(&self.shared.ring);
            if ring.len() == CAPACITY {
                ring.pop_front();
            }
            ring.push_back(entry);
        }
        if let Some(line) = line {
            self.enqueue(Message::Line(line));
        }
    }

    fn has_log(&self) -> bool {
        lock(&self.sender).is_some()
    }

    fn enqueue(&self, message: Message) {
        let sender = lock(&self.sender).clone();
        if let Some(sender) = sender {
            match sender.try_send(message) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                    self.shared.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    /// Every entry, newest first.
    pub fn snapshot(&self) -> Vec<DiagnosticEntry> {
        lock(&self.shared.ring).iter().rev().cloned().collect()
    }

    /// A page of entries at or above `min_severity`, newest first. `offset` 0
    /// is the newest matching entry; `total_count` counts matching entries.
    /// `count` must be `1..=256` (`InvalidArgument` otherwise); an offset past
    /// the end yields an empty page.
    pub fn page(
        &self,
        offset: u32,
        count: u32,
        min_severity: Option<Severity>,
    ) -> Result<DiagnosticEventPage, StoreError> {
        if !(1..=CAPACITY as u32).contains(&count) {
            return Err(StoreError::new(
                ResultCode::InvalidArgument,
                ErrorKind::MalformedRequest,
                Some("count"),
                "The page size must be between 1 and 256.",
            ));
        }
        let ring = lock(&self.shared.ring);
        let matching = ring
            .iter()
            .rev()
            .filter(|entry| min_severity.is_none_or(|min| entry.severity >= min));
        let total = matching.clone().count();
        let entries = matching
            .skip(offset as usize)
            .take(count as usize)
            .cloned()
            .collect();
        Ok(DiagnosticEventPage {
            offset,
            total_count: total as u32,
            entries,
        })
    }

    /// Waits (up to 5 s) until every line queued before this call is written.
    /// Returns false on timeout or when there is no log. For tests and shutdown.
    pub fn flush(&self) -> bool {
        let sender = lock(&self.sender).clone();
        let Some(sender) = sender else {
            return false;
        };
        let (ack_tx, ack_rx) = mpsc::channel();
        // Blocking send: flush may wait for queue space, `record` never does.
        if sender.send(Message::Flush(ack_tx)).is_err() {
            return false;
        }
        ack_rx.recv_timeout(Duration::from_secs(5)).is_ok()
    }

    /// Log lines dropped because the writer queue was full.
    pub fn dropped_lines(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    /// Log write failures (swallowed).
    pub fn io_errors(&self) -> u64 {
        self.shared.io_errors.load(Ordering::Relaxed)
    }

    /// Stalls the writer thread while the guard lives. Test support only.
    #[doc(hidden)]
    pub fn stall_writer_for_tests(&self) -> MutexGuard<'_, ()> {
        lock(&self.shared.io_gate)
    }
}

impl DiagnosticSink for DiagnosticBuffer {
    fn record(&self, severity: Severity, area: &'static str, message: String) {
        self.add(severity, area, &message);
    }
}

impl Drop for DiagnosticBuffer {
    /// Closes the queue and waits up to 2 s for queued lines to be written; a
    /// stalled disk does not hang shutdown (the thread is then detached).
    fn drop(&mut self) {
        lock(&self.sender).take();
        if let Some((handle, done)) = lock(&self.writer).take() {
            match done.recv_timeout(Duration::from_secs(2)) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                    let _ = handle.join();
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}
