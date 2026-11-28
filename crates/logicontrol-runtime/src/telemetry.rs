// SPDX-License-Identifier: GPL-3.0-or-later

//! Runtime and output-stage counters and latency histograms (port of
//! `RuntimeTelemetry.cs`). Recording is lock-free and allocation-free.
//!
//! The legacy GC and managed-allocation counters are not ported: they have no
//! meaning in Rust. Allocation freedom of the render path is proven by a
//! counting-allocator test instead.

use std::sync::atomic::{AtomicU64, Ordering};

/// Upper bounds (inclusive, microseconds) of every histogram's buckets. A value
/// lands in the first bucket whose bound it does not exceed; the last bucket
/// (index 10) holds everything above 10 ms.
pub const BUCKET_BOUNDS_MICROS: [i64; 10] =
    [10, 25, 50, 100, 250, 500, 1_000, 2_000, 5_000, 10_000];

/// Number of buckets per histogram (`BUCKET_BOUNDS_MICROS.len() + 1`).
pub const BUCKET_COUNT: usize = BUCKET_BOUNDS_MICROS.len() + 1;

/// Counts per bucket, indexed like [`BUCKET_BOUNDS_MICROS`] plus the overflow bucket.
pub type Buckets = [u64; BUCKET_COUNT];

/// Index of the bucket for `value` (legacy rule: advance while `value > bound`).
pub fn bucket_index(value: i64) -> usize {
    BUCKET_BOUNDS_MICROS
        .iter()
        .position(|&bound| value <= bound)
        .unwrap_or(BUCKET_BOUNDS_MICROS.len())
}

#[derive(Debug, Default)]
pub(crate) struct Histogram([AtomicU64; BUCKET_COUNT]);

impl Histogram {
    pub(crate) fn record(&self, value: i64) {
        self.0[bucket_index(value)].fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> Buckets {
        std::array::from_fn(|index| self.0[index].load(Ordering::Relaxed))
    }
}

fn add(counter: &AtomicU64, value: u64) {
    counter.fetch_add(value, Ordering::Relaxed);
}

fn get(counter: &AtomicU64) -> u64 {
    counter.load(Ordering::Relaxed)
}

/// Live runtime counters, shared between the runtime thread and readers.
#[derive(Debug, Default)]
pub(crate) struct RuntimeTelemetryRecorder {
    ticks: AtomicU64,
    missed_deadlines: AtomicU64,
    overruns: AtomicU64,
    commands: AtomicU64,
    output_faults: AtomicU64,
    runtime_faults: AtomicU64,
    unsupported_ranges: AtomicU64,
    steering_samples: AtomicU64,
    absolute_jitter: Histogram,
    early_jitter: Histogram,
    late_jitter: Histogram,
    computation: Histogram,
    command_to_mix: Histogram,
}

impl RuntimeTelemetryRecorder {
    /// One timer tick: `signed_jitter` is wake time minus deadline,
    /// `computation` the render-and-publish time, `missed` whole periods skipped.
    pub(crate) fn record_tick(
        &self,
        signed_jitter: i64,
        computation: i64,
        missed: u64,
        period: i64,
    ) {
        add(&self.ticks, 1);
        if missed > 0 {
            add(&self.missed_deadlines, missed);
        }
        if computation > period {
            add(&self.overruns, 1);
        }
        let magnitude = signed_jitter.saturating_abs();
        self.absolute_jitter.record(magnitude);
        if signed_jitter < 0 {
            self.early_jitter.record(magnitude);
        } else {
            self.late_jitter.record(magnitude);
        }
        self.computation.record(computation);
    }

    pub(crate) fn record_command(&self, command_to_mix: i64) {
        add(&self.commands, 1);
        self.command_to_mix.record(command_to_mix.max(0));
    }

    pub(crate) fn record_output_fault(&self) {
        add(&self.output_faults, 1);
    }

    pub(crate) fn record_runtime_fault(&self) {
        add(&self.runtime_faults, 1);
    }

    pub(crate) fn record_unsupported_range(&self) {
        add(&self.unsupported_ranges, 1);
    }

    pub(crate) fn record_steering_sample(&self) {
        add(&self.steering_samples, 1);
    }

    pub(crate) fn snapshot(&self) -> RuntimeTelemetry {
        RuntimeTelemetry {
            ticks: get(&self.ticks),
            missed_deadlines: get(&self.missed_deadlines),
            overruns: get(&self.overruns),
            commands: get(&self.commands),
            output_faults: get(&self.output_faults),
            runtime_faults: get(&self.runtime_faults),
            unsupported_ranges: get(&self.unsupported_ranges),
            steering_samples: get(&self.steering_samples),
            dropped_events: 0,
            mmcss_active: false,
            absolute_jitter: self.absolute_jitter.snapshot(),
            early_jitter: self.early_jitter.snapshot(),
            late_jitter: self.late_jitter.snapshot(),
            computation: self.computation.snapshot(),
            command_to_mix: self.command_to_mix.snapshot(),
            output: None,
        }
    }
}

/// A snapshot of the runtime's counters. Durations are microseconds.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub struct RuntimeTelemetry {
    /// Timer ticks rendered (command batches are not ticks).
    pub ticks: u64,
    /// Whole 2 ms periods skipped because a tick finished after the next deadline.
    pub missed_deadlines: u64,
    /// Ticks whose render-and-publish took longer than one period.
    pub overruns: u64,
    /// `invoke` closures (and internal commands) executed.
    pub commands: u64,
    /// Output sinks detached because they reported a fault.
    pub output_faults: u64,
    /// Internal failures (panics) of the runtime thread.
    pub runtime_faults: u64,
    /// Range changes the active protocol could not encode (nothing was sent).
    pub unsupported_ranges: u64,
    /// Steering positions delivered to the mixer (only the newest of the
    /// samples published between two steps is delivered; clears are not counted).
    pub steering_samples: u64,
    /// Events discarded because the host did not drain [`crate::EventReceiver`].
    pub dropped_events: u64,
    /// True when the runtime thread joined the MMCSS "Games" task.
    pub mmcss_active: bool,
    /// |wake − deadline| per tick.
    pub absolute_jitter: Buckets,
    /// |wake − deadline| for ticks that woke before their deadline.
    pub early_jitter: Buckets,
    /// wake − deadline for ticks that woke at or after their deadline.
    pub late_jitter: Buckets,
    /// Render-and-publish time per tick.
    pub computation: Buckets,
    /// Enqueue-to-mixed latency per command.
    pub command_to_mix: Buckets,
    /// Counters of the output stage that is (or was last) attached, if it keeps any.
    pub output: Option<OutputTelemetry>,
}

/// Live output-stage counters.
#[derive(Debug, Default)]
pub(crate) struct OutputTelemetryRecorder {
    desired_publications: AtomicU64,
    barrier_publications: AtomicU64,
    coalesced_reports: AtomicU64,
    hid_submissions: AtomicU64,
    hid_completions: AtomicU64,
    write_failures: AtomicU64,
    maximum_queue_depth: AtomicU64,
    publication_to_submission: Histogram,
    publication_to_completion: Histogram,
    hid_duration: Histogram,
}

impl OutputTelemetryRecorder {
    pub(crate) fn record_desired_publication(&self) {
        add(&self.desired_publications, 1);
    }

    pub(crate) fn record_barrier_publication(&self, queue_depth: u64) {
        add(&self.barrier_publications, 1);
        self.maximum_queue_depth
            .fetch_max(queue_depth, Ordering::Relaxed);
    }

    pub(crate) fn record_coalesced(&self) {
        add(&self.coalesced_reports, 1);
    }

    pub(crate) fn record_submission(&self, publication_to_submission: i64) {
        add(&self.hid_submissions, 1);
        self.publication_to_submission
            .record(publication_to_submission);
    }

    pub(crate) fn record_completion(&self, publication_to_completion: i64, duration: i64) {
        add(&self.hid_completions, 1);
        self.publication_to_completion
            .record(publication_to_completion);
        self.hid_duration.record(duration);
    }

    pub(crate) fn record_failure(&self) {
        add(&self.write_failures, 1);
    }

    pub(crate) fn snapshot(&self) -> OutputTelemetry {
        OutputTelemetry {
            desired_publications: get(&self.desired_publications),
            barrier_publications: get(&self.barrier_publications),
            coalesced_reports: get(&self.coalesced_reports),
            hid_submissions: get(&self.hid_submissions),
            hid_completions: get(&self.hid_completions),
            write_failures: get(&self.write_failures),
            maximum_queue_depth: get(&self.maximum_queue_depth),
            publication_to_submission: self.publication_to_submission.snapshot(),
            publication_to_completion: self.publication_to_completion.snapshot(),
            hid_duration: self.hid_duration.snapshot(),
        }
    }
}

/// A snapshot of an output stage's counters. Durations are microseconds.
#[derive(Clone, Eq, PartialEq, Debug, Default)]
pub struct OutputTelemetry {
    /// Software-force publications (each tick publishes one).
    pub desired_publications: u64,
    /// Ordered reports (barriers and condition changes) accepted.
    pub barrier_publications: u64,
    /// Force publications that replaced a value that was never written.
    pub coalesced_reports: u64,
    /// HID writes started.
    pub hid_submissions: u64,
    /// HID writes that completed successfully.
    pub hid_completions: u64,
    /// Faults (write error, timeout, queue overflow or panic). At most one per pump.
    pub write_failures: u64,
    /// Largest ordered-queue depth observed at publication.
    pub maximum_queue_depth: u64,
    /// Publication to write start.
    pub publication_to_submission: Buckets,
    /// Publication to write completion.
    pub publication_to_completion: Buckets,
    /// Duration of each completed write.
    pub hid_duration: Buckets,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_bounds_are_inclusive() {
        assert_eq!(bucket_index(-5), 0);
        assert_eq!(bucket_index(10), 0);
        assert_eq!(bucket_index(11), 1);
        assert_eq!(bucket_index(2_000), 7);
        assert_eq!(bucket_index(10_000), 9);
        assert_eq!(bucket_index(10_001), 10);
        assert_eq!(bucket_index(i64::MAX), 10);
    }

    #[test]
    fn ticks_land_in_every_histogram_once() {
        let recorder = RuntimeTelemetryRecorder::default();
        recorder.record_tick(-30, 5, 0, 2_000);
        recorder.record_tick(700, 2_500, 2, 2_000);
        let snapshot = recorder.snapshot();
        assert_eq!(snapshot.ticks, 2);
        assert_eq!(snapshot.missed_deadlines, 2);
        assert_eq!(snapshot.overruns, 1);
        assert_eq!(snapshot.absolute_jitter.iter().sum::<u64>(), 2);
        assert_eq!(snapshot.early_jitter[2], 1);
        assert_eq!(snapshot.late_jitter[6], 1);
        assert_eq!(snapshot.computation.iter().sum::<u64>(), 2);
    }
}
