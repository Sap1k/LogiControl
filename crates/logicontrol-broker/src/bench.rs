// SPDX-License-Identifier: GPL-3.0-or-later

//! `bench-runtime`: the 500 Hz runtime timing benchmark (the legacy
//! `profile-runtime`).
//!
//! Each run starts the real runtime (`start_default`: QPC clock, high-resolution
//! waitable timer, raised priority and MMCSS as in production) with the real
//! [`Coordinator`], attaches a [`NullSink`] (no HID: every report is
//! discarded), opens one provider session with 16 periodic effects, toggles
//! the session gain every 10 ms (which also renews the owner lease), and
//! reads the runtime's telemetry histograms over the measured window after
//! one second of warm-up.
//!
//! Histogram percentiles are bucket upper bounds (10, 25, 50, 100, 250, 500,
//! 1000, 2000, 5000, 10000 us, then "above 10 ms"), as in the legacy tool.
//! The legacy goal "zero mixer allocations" is not measured here: the render
//! path's allocation freedom is proven by the engine crate's
//! counting-allocator test instead.

use crate::commands::Outcome;
use crate::exit::Exit;
use crate::format;
use logicontrol_common::{CancelToken, SessionId};
use logicontrol_engine::{Coordinator, FixedSettingsPolicy};
use logicontrol_protocol::catalog::definition;
use logicontrol_protocol::validate::MAXIMUM_EFFECTS_PER_SESSION;
use logicontrol_protocol::{
    ClassicWheelProtocol, EffectCommon, EffectDefinition, EffectParameters, EffectUpdateMask,
    Waveform, WheelModel,
};
use logicontrol_runtime::telemetry::{BUCKET_BOUNDS_MICROS, Buckets};
use logicontrol_runtime::{NullSink, RuntimeHandle, RuntimeOptions, RuntimeTelemetry};
use serde::Serialize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Runtime frequency the expected tick count is computed from.
pub const FREQUENCY_HZ: f64 = 500.0;
/// Warm-up before the measured window.
const WARM_UP: Duration = Duration::from_secs(1);
/// Interval of the gain mutations (legacy: 10 ms).
const MUTATION_INTERVAL: Duration = Duration::from_millis(10);
/// Bound on each setup command.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(1);

/// The legacy provisional idle goals, in microseconds.
pub mod goals {
    pub const COMPUTATION_P99: i64 = 250;
    pub const JITTER_P99: i64 = 500;
    pub const JITTER_P999: i64 = 2_000;
    pub const COMMAND_TO_MIX_P99: i64 = 2_000;
}

/// A percentile as a histogram bucket bound: `Some(bound)` means "at most
/// `bound` microseconds"; `None` means the overflow bucket (above 10 ms).
pub type Percentile = Option<i64>;

/// The upper bound of the bucket holding the `permille`-th sample.
/// Zero samples give `Some(0)` (nothing was late).
pub fn percentile_upper_bound(buckets: &Buckets, permille: u64) -> Percentile {
    let total: u64 = buckets.iter().sum();
    if total == 0 {
        return Some(0);
    }
    let target = (u128::from(total) * u128::from(permille)).div_ceil(1_000);
    let mut cumulative = 0u128;
    for (index, &count) in buckets.iter().enumerate() {
        cumulative += u128::from(count);
        if cumulative >= target {
            return BUCKET_BOUNDS_MICROS.get(index).copied();
        }
    }
    None
}

fn bucket_difference(after: &Buckets, before: &Buckets) -> Buckets {
    std::array::from_fn(|index| after[index].saturating_sub(before[index]))
}

fn meets(value: Percentile, goal: i64) -> bool {
    value.is_some_and(|bound| bound <= goal)
}

/// One run's result (JSON field names are camelCase; percentiles in us).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunResult {
    pub run: u32,
    pub stress: bool,
    pub duration_seconds: f64,
    pub expected_ticks: u64,
    pub ticks: u64,
    pub effective_tick_rate_hz: f64,
    pub missed_deadlines: u64,
    pub overruns: u64,
    pub commands: u64,
    pub mmcss_active: bool,
    pub computation_p99_us: Percentile,
    pub jitter_p99_us: Percentile,
    pub jitter_p999_us: Percentile,
    pub command_to_mix_p99_us: Percentile,
    pub meets_goals: bool,
}

impl RunResult {
    /// Builds a result from two telemetry snapshots `elapsed` apart.
    pub fn from_telemetry(
        run: u32,
        stress: bool,
        before: &RuntimeTelemetry,
        after: &RuntimeTelemetry,
        elapsed: Duration,
    ) -> Self {
        let seconds = elapsed.as_secs_f64();
        let ticks = after.ticks.saturating_sub(before.ticks);
        let jitter = bucket_difference(&after.absolute_jitter, &before.absolute_jitter);
        let computation = bucket_difference(&after.computation, &before.computation);
        let command = bucket_difference(&after.command_to_mix, &before.command_to_mix);
        let computation_p99 = percentile_upper_bound(&computation, 990);
        let jitter_p99 = percentile_upper_bound(&jitter, 990);
        let jitter_p999 = percentile_upper_bound(&jitter, 999);
        let command_p99 = percentile_upper_bound(&command, 990);
        let meets_goals = meets(computation_p99, goals::COMPUTATION_P99)
            && meets(jitter_p99, goals::JITTER_P99)
            && meets(jitter_p999, goals::JITTER_P999)
            && meets(command_p99, goals::COMMAND_TO_MIX_P99);
        Self {
            run,
            stress,
            duration_seconds: seconds,
            expected_ticks: (seconds * FREQUENCY_HZ).round() as u64,
            ticks,
            effective_tick_rate_hz: if seconds > 0.0 {
                ticks as f64 / seconds
            } else {
                0.0
            },
            missed_deadlines: after
                .missed_deadlines
                .saturating_sub(before.missed_deadlines),
            overruns: after.overruns.saturating_sub(before.overruns),
            commands: after.commands.saturating_sub(before.commands),
            mmcss_active: after.mmcss_active,
            computation_p99_us: computation_p99,
            jitter_p99_us: jitter_p99,
            jitter_p999_us: jitter_p999,
            command_to_mix_p99_us: command_p99,
            meets_goals,
        }
    }
}

/// Across all runs.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub runs: u32,
    pub passing_runs: u32,
    pub worst_computation_p99_us: Percentile,
    pub worst_jitter_p99_us: Percentile,
    pub worst_jitter_p999_us: Percentile,
    pub worst_command_to_mix_p99_us: Percentile,
}

/// The larger of two percentiles (`None`, the overflow bucket, is the largest).
fn worst(a: Percentile, b: Percentile) -> Percentile {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        _ => None,
    }
}

impl Summary {
    pub fn of(results: &[RunResult]) -> Self {
        let fold =
            |pick: fn(&RunResult) -> Percentile| results.iter().map(pick).fold(Some(0), worst);
        Self {
            runs: results.len() as u32,
            passing_runs: results.iter().filter(|r| r.meets_goals).count() as u32,
            worst_computation_p99_us: fold(|r| r.computation_p99_us),
            worst_jitter_p99_us: fold(|r| r.jitter_p99_us),
            worst_jitter_p999_us: fold(|r| r.jitter_p999_us),
            worst_command_to_mix_p99_us: fold(|r| r.command_to_mix_p99_us),
        }
    }
}

#[derive(Serialize)]
struct Report<'a> {
    goals: GoalsRecord,
    runs: &'a [RunResult],
    summary: &'a Summary,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GoalsRecord {
    computation_p99_us: i64,
    jitter_p99_us: i64,
    jitter_p999_us: i64,
    command_to_mix_p99_us: i64,
}

const GOALS: GoalsRecord = GoalsRecord {
    computation_p99_us: goals::COMPUTATION_P99,
    jitter_p99_us: goals::JITTER_P99,
    jitter_p999_us: goals::JITTER_P999,
    command_to_mix_p99_us: goals::COMMAND_TO_MIX_P99,
};

fn bound_text(value: Percentile) -> String {
    match value {
        Some(bound) => format!("<= {bound} us"),
        None => format!(
            "> {} us",
            BUCKET_BOUNDS_MICROS[BUCKET_BOUNDS_MICROS.len() - 1]
        ),
    }
}

fn verdict(value: Percentile, goal: i64) -> &'static str {
    if meets(value, goal) { "pass" } else { "FAIL" }
}

/// Text for one run.
pub fn run_text(result: &RunResult, total_runs: u32) -> String {
    let rows = [
        (
            "computation p99",
            result.computation_p99_us,
            goals::COMPUTATION_P99,
        ),
        ("wake jitter p99", result.jitter_p99_us, goals::JITTER_P99),
        (
            "wake jitter p99.9",
            result.jitter_p999_us,
            goals::JITTER_P999,
        ),
        (
            "command-to-mix p99",
            result.command_to_mix_p99_us,
            goals::COMMAND_TO_MIX_P99,
        ),
    ]
    .map(|(name, value, goal)| {
        vec![
            name.to_owned(),
            bound_text(value),
            format!("goal <= {goal} us"),
            verdict(value, goal).to_owned(),
        ]
    });
    let mut out = format!(
        "Run {}/{} ({:.1} s, {}): {:.2} Hz ({} ticks, {} expected), {} missed deadlines, \
         {} overruns, {} commands, MMCSS {}.\n",
        result.run,
        total_runs,
        result.duration_seconds,
        if result.stress { "stress" } else { "idle" },
        result.effective_tick_rate_hz,
        result.ticks,
        result.expected_ticks,
        result.missed_deadlines,
        result.overruns,
        result.commands,
        if result.mmcss_active {
            "active"
        } else {
            "inactive"
        },
    );
    for line in format::table(&["METRIC", "VALUE", "GOAL", "RESULT"], &rows).lines() {
        out.push_str("  ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Text for the summary.
pub fn summary_text(summary: &Summary) -> String {
    format!(
        "Summary: {} of {} runs met the goals. Worst: computation p99 {}, wake jitter p99 {}, \
         wake jitter p99.9 {}, command-to-mix p99 {}.\n",
        summary.passing_runs,
        summary.runs,
        bound_text(summary.worst_computation_p99_us),
        bound_text(summary.worst_jitter_p99_us),
        bound_text(summary.worst_jitter_p999_us),
        bound_text(summary.worst_command_to_mix_p99_us),
    )
}

/// Effect `index` of the 16 (legacy shapes: square..sawtooth-down, magnitude
/// 500, alternating direction, staggered phase and period).
pub fn bench_effect(index: u32) -> EffectDefinition {
    let waveform = match index % 5 {
        0 => Waveform::Square,
        1 => Waveform::Sine,
        2 => Waveform::Triangle,
        3 => Waveform::SawtoothUp,
        _ => Waveform::SawtoothDown,
    };
    EffectDefinition {
        common: EffectCommon {
            duration_us: EffectCommon::INFINITE_DURATION,
            start_delay_us: 0,
            sample_period_us: 0,
            gain: 10_000,
            direction: if index.is_multiple_of(2) {
                10_000
            } else {
                -10_000
            },
            envelope: None,
            axis: 0,
        },
        parameters: EffectParameters::Periodic {
            waveform,
            magnitude: 500,
            offset: 0,
            phase: index * 2_250,
            period_us: 20_000 + index * 1_000,
        },
    }
}

type Runtime = RuntimeHandle<Coordinator>;

fn setup(runtime: &Runtime) -> Result<SessionId, String> {
    let protocol = ClassicWheelProtocol::new(definition(WheelModel::DrivingForceGT))
        .map_err(|e| format!("no protocol for the Driving Force GT: {e:?}"))?;
    runtime
        .attach_output(Arc::new(NullSink::new()), protocol, COMMAND_TIMEOUT)
        .map_err(|e| format!("attaching the null output failed: {e:?}"))?;
    let session = runtime
        .invoke(
            |c: &mut Coordinator, now| {
                c.set_device_ready(now, true);
                c.open_session(now, Some("bench-runtime"))
            },
            COMMAND_TIMEOUT,
        )
        .map_err(|e| format!("{e:?}"))?
        .map_err(|e| format!("opening the session failed: {e}"))?;
    for index in 0..MAXIMUM_EFFECTS_PER_SESSION as u32 {
        let effect = bench_effect(index);
        runtime
            .invoke(
                move |c: &mut Coordinator, now| {
                    let handle =
                        c.upsert_effect(now, session, 0, EffectUpdateMask::ALL, &effect, false)?;
                    c.start_effect(now, session, handle, 1, false, false)
                },
                COMMAND_TIMEOUT,
            )
            .map_err(|e| format!("{e:?}"))?
            .map_err(|e| format!("starting effect {index} failed: {e}"))?;
    }
    let status = runtime
        .invoke(|c: &mut Coordinator, _| c.global_status(), COMMAND_TIMEOUT)
        .map_err(|e| format!("{e:?}"))?;
    if status.downloaded_effect_count as usize != MAXIMUM_EFFECTS_PER_SESSION
        || !status.has_active_effects
    {
        return Err(format!("the effects are not playing: {status:?}"));
    }
    Ok(session)
}

fn spawn_mutator(
    runtime: Runtime,
    session: SessionId,
    stop: CancelToken,
) -> std::io::Result<std::thread::JoinHandle<Result<(), String>>> {
    std::thread::Builder::new()
        .name("bench-mutator".into())
        .spawn(move || {
            let mut gain = 10_000;
            while !stop.wait_timeout(MUTATION_INTERVAL) {
                gain = if gain == 10_000 { 9_999 } else { 10_000 };
                runtime
                    .invoke(
                        move |c: &mut Coordinator, now| c.set_gain(now, session, gain),
                        COMMAND_TIMEOUT,
                    )
                    .map_err(|e| format!("{e:?}"))?
                    .map_err(|e| format!("changing the gain failed: {e}"))?;
            }
            Ok(())
        })
}

/// CPU load on half the logical processors (at least one) until dropped.
struct Stress {
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Stress {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let workers = std::thread::available_parallelism()
            .map_or(1, |n| n.get() / 2)
            .max(1);
        let mut threads = Vec::with_capacity(workers + 1);
        for index in 0..workers {
            let stop = Arc::clone(&stop);
            if let Ok(thread) = std::thread::Builder::new()
                .name(format!("bench-stress-{index}"))
                .spawn(move || {
                    let mut value = 0.0f64;
                    while !stop.load(Ordering::Relaxed) {
                        for iteration in 1..=10_000u32 {
                            value += (f64::from(iteration) + value % 17.0).sqrt();
                        }
                        std::hint::black_box(value);
                    }
                })
            {
                threads.push(thread);
            }
        }
        // Allocation churn (the legacy tool's GC pressure).
        let churn_stop = Arc::clone(&stop);
        if let Ok(thread) = std::thread::Builder::new()
            .name("bench-stress-alloc".into())
            .spawn(move || {
                while !churn_stop.load(Ordering::Relaxed) {
                    let pressure: Vec<Vec<u8>> = (0..128).map(|_| vec![1u8; 16_384]).collect();
                    std::hint::black_box(&pressure);
                    drop(pressure);
                    std::thread::sleep(Duration::from_millis(20));
                }
            })
        {
            threads.push(thread);
        }
        Self { stop, threads }
    }
}

impl Drop for Stress {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn run_once(run: u32, seconds: u64, stress: bool) -> Result<RunResult, String> {
    let runtime = logicontrol_runtime::start_default(
        Coordinator::new(Box::new(FixedSettingsPolicy)),
        RuntimeOptions::default(),
    )
    .map_err(|e| format!("the runtime could not start: {e:?}"))?;
    let result = measure(&runtime, run, seconds, stress);
    runtime.shutdown();
    result
}

fn measure(runtime: &Runtime, run: u32, seconds: u64, stress: bool) -> Result<RunResult, String> {
    let session = setup(runtime)?;
    let stop = CancelToken::new();
    let mutator = spawn_mutator(runtime.clone(), session, stop.clone())
        .map_err(|e| format!("the mutation thread could not start: {e}"))?;
    let measured = {
        std::thread::sleep(WARM_UP);
        let before = runtime.telemetry();
        let load = stress.then(Stress::start);
        let started = Instant::now();
        // Stop early when the mutator fails.
        let window = Duration::from_secs(seconds);
        while started.elapsed() < window && !mutator.is_finished() {
            std::thread::sleep(
                window
                    .saturating_sub(started.elapsed())
                    .min(Duration::from_millis(100)),
            );
        }
        let after = runtime.telemetry();
        let elapsed = started.elapsed();
        drop(load);
        RunResult::from_telemetry(run, stress, &before, &after, elapsed)
    };
    stop.cancel();
    match mutator.join() {
        Ok(Ok(())) => Ok(measured),
        Ok(Err(error)) => Err(error),
        Err(_) => Err("the mutation thread panicked".to_owned()),
    }
}

/// Runs the benchmark and renders the report.
pub fn run(seconds: u64, runs: u32, stress: bool, json: bool) -> Outcome {
    let mut results = Vec::with_capacity(runs as usize);
    if !json {
        print_progress(&format!(
            "Runtime benchmark: {runs} run(s) of {seconds} s, 16 periodic effects, discarding output \
             (no HID){}.\n",
            if stress { ", with CPU stress" } else { "" }
        ));
    }
    for run in 1..=runs {
        match run_once(run, seconds, stress) {
            Ok(result) => {
                if !json {
                    print_progress(&run_text(&result, runs));
                }
                results.push(result);
            }
            Err(error) => {
                return Outcome {
                    stdout: String::new(),
                    stderr: format!("error: benchmark run {run} failed: {error}.\n"),
                    exit: Exit::InternalFailure,
                };
            }
        }
    }
    let summary = Summary::of(&results);
    let stdout = if json {
        format::json(&Report {
            goals: GOALS,
            runs: &results,
            summary: &summary,
        })
    } else {
        summary_text(&summary)
    };
    Outcome {
        stdout,
        stderr: String::new(),
        exit: if summary.passing_runs == summary.runs {
            Exit::Ok
        } else {
            Exit::GoalsMissed
        },
    }
}

/// Progress lines are printed as they happen (a run lasts up to an hour).
fn print_progress(text: &str) {
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use logicontrol_protocol::validate::validate_effect;

    fn buckets(values: &[(usize, u64)]) -> Buckets {
        let mut b = [0u64; logicontrol_runtime::telemetry::BUCKET_COUNT];
        for &(index, count) in values {
            b[index] = count;
        }
        b
    }

    #[test]
    fn percentiles_are_bucket_upper_bounds() {
        // 990 samples <= 10 us, 9 <= 500 us, 1 <= 2 ms.
        let b = buckets(&[(0, 990), (5, 9), (7, 1)]);
        assert_eq!(percentile_upper_bound(&b, 990), Some(10));
        assert_eq!(percentile_upper_bound(&b, 999), Some(500));
        assert_eq!(percentile_upper_bound(&b, 1_000), Some(2_000));
        assert_eq!(percentile_upper_bound(&buckets(&[]), 990), Some(0));
        assert_eq!(percentile_upper_bound(&buckets(&[(10, 5)]), 990), None);
        // Legacy rounding: target = ceil(total * p).
        let b = buckets(&[(0, 98), (4, 2)]);
        assert_eq!(percentile_upper_bound(&b, 990), Some(250));
    }

    #[test]
    fn results_compare_against_the_goals() {
        let before = RuntimeTelemetry::default();
        let mut after = RuntimeTelemetry {
            ticks: 1_000,
            missed_deadlines: 1,
            commands: 200,
            computation: buckets(&[(0, 1_000)]),
            absolute_jitter: buckets(&[(5, 1_000)]),
            command_to_mix: buckets(&[(4, 200)]),
            ..RuntimeTelemetry::default()
        };
        let result = RunResult::from_telemetry(1, false, &before, &after, Duration::from_secs(2));
        assert_eq!(result.expected_ticks, 1_000);
        assert_eq!(result.ticks, 1_000);
        assert!((result.effective_tick_rate_hz - 500.0).abs() < 1e-9);
        assert_eq!(result.jitter_p99_us, Some(500));
        assert!(result.meets_goals);

        after.absolute_jitter = buckets(&[(5, 980), (6, 20)]);
        let result = RunResult::from_telemetry(1, false, &before, &after, Duration::from_secs(2));
        assert_eq!(result.jitter_p99_us, Some(1_000));
        assert!(!result.meets_goals);
    }

    #[test]
    fn baseline_is_subtracted() {
        let before = RuntimeTelemetry {
            ticks: 10,
            absolute_jitter: buckets(&[(9, 10)]),
            ..RuntimeTelemetry::default()
        };
        let after = RuntimeTelemetry {
            ticks: 110,
            absolute_jitter: buckets(&[(0, 100), (9, 10)]),
            ..RuntimeTelemetry::default()
        };
        let result = RunResult::from_telemetry(1, false, &before, &after, Duration::from_secs(1));
        assert_eq!(result.ticks, 100);
        assert_eq!(result.jitter_p999_us, Some(10), "warm-up outliers excluded");
    }

    #[test]
    fn summary_takes_the_worst_run() {
        let before = RuntimeTelemetry::default();
        let good = RuntimeTelemetry {
            computation: buckets(&[(0, 10)]),
            absolute_jitter: buckets(&[(0, 10)]),
            command_to_mix: buckets(&[(0, 10)]),
            ..RuntimeTelemetry::default()
        };
        let bad = RuntimeTelemetry {
            absolute_jitter: buckets(&[(10, 10)]),
            ..good.clone()
        };
        let results = [
            RunResult::from_telemetry(1, false, &before, &good, Duration::from_secs(1)),
            RunResult::from_telemetry(2, false, &before, &bad, Duration::from_secs(1)),
        ];
        let summary = Summary::of(&results);
        assert_eq!((summary.runs, summary.passing_runs), (2, 1));
        assert_eq!(summary.worst_jitter_p99_us, None);
        assert_eq!(summary.worst_computation_p99_us, Some(10));
        let text = summary_text(&summary);
        assert!(text.starts_with("Summary: 1 of 2 runs met the goals."));
        assert!(text.contains("wake jitter p99 > 10000 us"));
        let text = run_text(&results[1], 2);
        assert!(text.starts_with("Run 2/2 (1.0 s, idle)"));
        assert!(text.contains("wake jitter p99     > 10000 us"));
        assert!(text.contains("FAIL"));
    }

    #[test]
    fn bench_effects_are_valid_periodic_effects() {
        for index in 0..16 {
            let effect = bench_effect(index);
            assert!(effect.kind().is_periodic());
            validate_effect(&effect).unwrap_or_else(|e| panic!("effect {index}: {e:?}"));
        }
    }
}
