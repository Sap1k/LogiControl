// SPDX-License-Identifier: GPL-3.0-or-later

//! REAL-TIME TEST (one of at most two): the production clock, high-resolution
//! waitable timer and thread priority. Bounds are deliberately loose; this only
//! shows the thread ticks at roughly 500 Hz and stops ticking when idle. It
//! says nothing about jitter on a loaded machine.

mod common;

use common::*;
use logicontrol_runtime::testing::RecordingSink;
use logicontrol_runtime::{OutputSink, RuntimeOptions, ShutdownOutcome};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[test]
fn real_timer_ticks_near_500_hz_and_idles_without_ticking() {
    let script = Script::default();
    let runtime =
        logicontrol_runtime::start_default(script.mixer(), RuntimeOptions::default()).unwrap();
    let sink = RecordingSink::new();
    let sink_dyn: Arc<dyn OutputSink> = sink.clone();
    runtime.attach_output(sink_dyn, dfgt(), LONG).unwrap();

    let started = Instant::now();
    runtime.invoke(|m, _| m.0.play(1_000), LONG).unwrap();
    while runtime.telemetry().ticks < 15 && started.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(5));
    }
    runtime
        .invoke(|m, _| m.0.lock().has_active = false, LONG)
        .unwrap();
    let elapsed = started.elapsed();
    let ticks = runtime.telemetry().ticks;
    assert!(ticks >= 15, "{ticks} ticks in {elapsed:?}");
    // At most one tick per 2 ms period, plus slack.
    let ceiling = (elapsed.as_micros() / 2_000) as u64 + 10;
    assert!(ticks <= ceiling, "{ticks} ticks in {elapsed:?}");

    // Idle: no further ticks.
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(runtime.telemetry().ticks, ticks);
    let telemetry = runtime.telemetry();
    assert_eq!(telemetry.absolute_jitter.iter().sum::<u64>(), ticks);
    assert_eq!(runtime.shutdown(), ShutdownOutcome::StopAllWritten);
    assert_eq!(sink.barriers().last().unwrap().0[0], 0xF3);
}
