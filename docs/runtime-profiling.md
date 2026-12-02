# Runtime profiling

The broker renders force feedback on a dedicated thread at 500 Hz (one tick
every 2 ms). `bench-runtime` measures how well that thread keeps time on a
given machine. It never touches HID.

## What `bench-runtime` does

Each run starts the production runtime: the monotonic clock
(`logicontrol_common::MonotonicClock`, std `Instant`, which reads
QueryPerformanceCounter underneath), the high-resolution waitable timer, `THREAD_PRIORITY_HIGHEST` and the MMCSS "Games" task. It
uses the real session coordinator with one provider session and 16 periodic
effects, and changes the session gain every 10 ms so the runtime also
handles commands. Output goes to a sink that discards every report. After
one second of warm-up the run measures for the requested time and reads
the runtime's telemetry histograms.

```powershell
$env:LOGICONTROL_FORBID_HID = '1'
cargo run --release -p logicontrol-broker -- bench-runtime --seconds 3 --runs 2
cargo run --release -p logicontrol-broker -- bench-runtime --seconds 1 --runs 1 --json
```

Without options it makes 10 runs of 60 s (`--seconds` accepts 1 to 3600,
`--runs` 1 to 100). `--stress` adds CPU load on half of the logical
processors plus allocation churn while measuring. In a release package the
command is `LogiControl.Broker.exe bench-runtime`.

Measure with a release build on an otherwise idle machine on mains power.
A debug build, a laptop on battery or a busy machine produces numbers that
say little about the broker.

## Goals

A run meets the goals when all four percentiles are within them. These are
the provisional goals carried over from the .NET implementation (constants
in `crates/logicontrol-broker/src/bench.rs`, module `goals`):

| Metric | Meaning | Goal |
|---|---|---|
| computation p99 | Time to render and publish one tick | ≤ 250 µs |
| wake jitter p99 | Absolute difference between the timer wake-up and the tick's deadline | ≤ 500 µs |
| wake jitter p99.9 | The same, 99.9th percentile | ≤ 2000 µs |
| command-to-mix p99 | Time from a command being queued to the mixer applying it | ≤ 2000 µs |

The exit code is 0 when every run met the goals and 9 when at least one did
not. The .NET tool's goal of zero mixer allocations is not measured here:
the engine's test `steady_state_render_does_not_allocate` proves it with a
counting allocator instead.

## Reading the output

```text
Run 1/2 (3.0 s, idle): 499.99 Hz (1500 ticks, 1500 expected), 0 missed deadlines, 0 overruns, 193 commands, MMCSS active.
  METRIC              VALUE       GOAL             RESULT
  computation p99     <= 10 us    goal <= 250 us   pass
  wake jitter p99     <= 500 us   goal <= 500 us   pass
  wake jitter p99.9   <= 1000 us  goal <= 2000 us  pass
  command-to-mix p99  <= 250 us   goal <= 2000 us  pass
Summary: 2 of 2 runs met the goals. Worst: computation p99 <= 10 us, ...
```

- The first line: the effective tick rate (it should be close to 500 Hz),
  ticks counted against ticks expected, missed deadlines (whole 2 ms periods
  skipped because a tick finished after the next deadline), overruns (ticks
  whose work took longer than a period), commands handled, and whether the
  thread joined MMCSS.
- The values are histogram bucket bounds, not exact percentiles: `<= 1000 us`
  means the percentile falls in the bucket from 500 to 1000 µs. The buckets
  end at 10, 25, 50, 100, 250, 500, 1000, 2000, 5000 and 10000 µs; a value
  above 10 ms is shown as such.
- The summary reports how many runs passed and the worst value of each
  metric across runs.
- `--json` prints the goals, every run and the summary as one JSON
  document (camelCase field names, percentiles in microseconds, `null` for
  the overflow bucket).

The example above is real output (second run and part of the summary
omitted) from two 3-second runs of a release build on a development machine
that was not idle. It is shown for the format only. A debug build on the
same machine missed the wake-jitter p99 goal (`<= 1000 us`); measure with a
release build. There is no measurement of record for
the Rust runtime yet; recording one on an idle machine is in the deferred
list in [the hardware matrix](hardware-matrix.md).

What `bench-runtime` cannot tell you: anything about HID. Real output
cadence, coalescing on the interrupt pipe and write latency show up only
with a wheel, in the broker's `telemetry` command (HID submissions,
completions, coalesced reports, write failures, maximum queue depth).

## History: the .NET implementation

The earlier .NET broker had an equivalent `profile-runtime` command. Its
2026-09-01 baseline (ten idle runs of 60 s with 16 effects) sustained about
500 Hz with seven skipped periods in total, zero overruns, wake jitter p99
within 0.5 ms and p99.9 within 1 ms, mixer computation p99 in the 10 µs
bucket and command-to-mix p99 in the 250 µs bucket. These numbers describe
that implementation only. They are kept as a point of comparison for the
first Rust measurement of record; they say nothing about the Rust runtime.
