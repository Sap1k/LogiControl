// SPDX-License-Identifier: GPL-3.0-or-later

//! The runtime thread on fake time (manual clock and timer), with fake HID.

mod common;

use common::*;
use logicontrol_common::Micros;
use logicontrol_engine::Coordinator;
use logicontrol_hid::HidError;
use logicontrol_hid::testing::GateMode;
use logicontrol_protocol::ipc::StartFlags;
use logicontrol_protocol::{EffectPlaybackState, FirmwareSlot, FirmwareSlotOperation, WheelModel};
use logicontrol_runtime::testing::RecordingSink;
use logicontrol_runtime::{
    DrainOutcome, HidOutputPump, OutputSink, RuntimeError, RuntimeEvent, ShutdownOutcome,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

fn as_sink(pump: &Arc<HidOutputPump>) -> Arc<dyn OutputSink> {
    pump.clone()
}

// Ported from RuntimeTests.RuntimeSustainsFiveHundredHertzAndAcknowledgesCommandsImmediately,
// on fake time: fifteen ticks are fired by the manual timer instead of waited for.
#[test]
fn runtime_sustains_five_hundred_hertz_and_acknowledges_commands_immediately() {
    let (runtime, timer) = start_manual(Coordinator::default());
    let sink = RecordingSink::new();
    let sink_dyn: Arc<dyn OutputSink> = sink.clone();
    runtime.attach_output(sink_dyn, dfgt(), LONG).unwrap();
    let (session, handle) = runtime
        .invoke(|c, now| download_constant(c, now, 2_000), LONG)
        .unwrap();
    runtime
        .invoke(
            move |c, now| c.start_effect(now, session, handle, 1, StartFlags::RESTART),
            LONG,
        )
        .unwrap()
        .unwrap();
    // The command's render was published before invoke returned.
    assert!(sink.forces().contains(&2_000));

    for tick in 0..15 {
        let lateness = Micros(tick * 37 % 300);
        assert!(timer.fire(lateness, LONG).is_some(), "tick {tick}");
    }
    let telemetry = runtime.telemetry();
    assert_eq!(runtime.shutdown(), ShutdownOutcome::StopAllWritten);
    assert_eq!(telemetry.ticks, 15);
    assert_eq!(telemetry.missed_deadlines, 0);
    assert!(telemetry.commands >= 3);
    assert_eq!(
        telemetry.absolute_jitter.iter().sum::<u64>(),
        telemetry.ticks
    );
    assert_eq!(
        telemetry.early_jitter.iter().sum::<u64>() + telemetry.late_jitter.iter().sum::<u64>(),
        telemetry.ticks
    );
    assert_eq!(telemetry.computation.iter().sum::<u64>(), telemetry.ticks);
    assert_eq!(
        telemetry.command_to_mix.iter().sum::<u64>(),
        telemetry.commands
    );
    assert!(sink.forces().iter().filter(|&&f| f == 2_000).count() >= 16);
}

#[test]
fn idle_runtime_blocks_without_a_deadline() {
    let (runtime, timer) = start_manual(Coordinator::default());
    assert_eq!(timer.wait_until_blocked(LONG), Some(None));
    runtime.invoke(|_, _| (), LONG).unwrap();
    assert_eq!(timer.wait_until_blocked(LONG), Some(None));
    assert_eq!(timer.fire(Micros::ZERO, Duration::from_millis(20)), None);
    assert_eq!(runtime.telemetry().ticks, 0);
}

// End to end with the real coordinator and the pump: the slot-0 report bytes.
#[test]
fn constant_force_reaches_the_wheel_as_a_slot_zero_report() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let pump = wheel.pump();
    let (runtime, timer) = start_manual(Coordinator::default());
    runtime
        .attach_output(as_sink(&pump), wheel.protocol, LONG)
        .unwrap();
    runtime
        .invoke(|c, now| play_constant(c, now, 2_000), LONG)
        .unwrap();
    assert!(timer.fire(Micros::ZERO, LONG).is_some());
    pump.flush(LONG).unwrap();
    let expected = wheel
        .protocol
        .constant(FirmwareSlot::CONSTANT, FirmwareSlotOperation::Start, 2_000)
        .0;
    // +2 000 turns right: 0x80 - 25 = 0x67 (the legacy encoder sent 0x99 = 0x80 + 25,
    // which turned the wheel the wrong way; hardware observation 2026-11-29).
    assert_eq!(expected, [0x11, 0x00, 0x67, 0, 0, 0, 0]);
    let writes = wheel.writes();
    // Attach: range, idle autocenter (parameters + disable); start: disable; then the force.
    assert_eq!(
        writes[..5],
        [
            [0xF8, 0x81, 0x84, 0x03, 0, 0, 0],
            [0xFE, 0x0D, 0, 0, 0, 0, 0],
            [0xF5, 0, 0, 0, 0, 0, 0],
            [0xF5, 0, 0, 0, 0, 0, 0],
            expected,
        ]
    );
    // The tick re-publishes the same force; if it was not coalesced it is an update.
    let update = wheel
        .protocol
        .constant(FirmwareSlot::CONSTANT, FirmwareSlotOperation::Update, 2_000)
        .0;
    assert!(writes[5..].iter().all(|w| *w == update), "{writes:x?}");
    let full_report = wheel
        .log
        .reports(logicontrol_hid::testing::OutputPath::Write)[4]
        .clone();
    assert_eq!(full_report, vec![0x00, 0x11, 0x00, 0x67, 0, 0, 0, 0]);
    assert_eq!(wheel.control.set_output_count(), 0);
    runtime.shutdown();
}

// Ported from RuntimeTests.SwitchableOutputDetachesFailedPumpAndSignalsRuntimeAndLifecycle.
// The runtime itself detaches the faulted output (no switchable wrapper) and reports it.
#[test]
fn switchable_output_detaches_failed_pump_and_signals_runtime_and_lifecycle() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    wheel.control.fail_always(
        logicontrol_hid::testing::OutputPath::Write,
        Some(HidError::Io(31)),
    );
    let pump = wheel.pump();
    let script = Script::default();
    script.play(1_000);
    let (runtime, _timer) = start_manual(script.mixer());
    let events = runtime.events();
    runtime
        .attach_output(as_sink(&pump), wheel.protocol, LONG)
        .unwrap();

    let event = events
        .recv_matching(LONG, |e| matches!(e, RuntimeEvent::OutputFaulted { .. }))
        .unwrap();
    assert_eq!(event, RuntimeEvent::OutputFaulted { output: pump.id() });
    assert!(runtime.detach_output(LONG).unwrap().is_none());
    assert_eq!(script.stop_all_calls(), 1);
    let telemetry = runtime.telemetry();
    assert_eq!(telemetry.output_faults, 1);
    assert_eq!(telemetry.output.unwrap().write_failures, 1);
    assert_eq!(wheel.control.drop_count(), 1);
}

#[test]
fn shutdown_writes_stop_all_last() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let pump = wheel.pump();
    let (runtime, timer) = start_manual(Coordinator::default());
    runtime
        .attach_output(as_sink(&pump), wheel.protocol, LONG)
        .unwrap();
    runtime
        .invoke(|c, now| play_constant(c, now, 3_000), LONG)
        .unwrap();
    for _ in 0..3 {
        assert!(timer.fire(Micros::ZERO, LONG).is_some());
    }
    assert_eq!(runtime.shutdown(), ShutdownOutcome::StopAllWritten);
    let records = wheel.log.records();
    let last = records.last().unwrap();
    assert!(last.outcome.is_ok());
    assert_eq!(last.report[1], 0xF3);
    // The pump stays quiet afterwards: nothing was published after the StopAll.
    pump.flush(LONG).unwrap();
    assert_eq!(wheel.log.records().last().unwrap().report[1], 0xF3);
    assert_eq!(runtime.invoke(|_, _| (), LONG), Err(RuntimeError::Stopped));
}

#[test]
fn stop_all_and_drain_returns_only_after_stop_all_is_written() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let pump = wheel.pump();
    let (runtime, timer) = start_manual(Coordinator::default());
    runtime
        .attach_output(as_sink(&pump), wheel.protocol, LONG)
        .unwrap();
    runtime
        .invoke(|c, now| play_constant(c, now, 3_000), LONG)
        .unwrap();
    assert!(timer.fire(Micros::ZERO, LONG).is_some());
    pump.flush(LONG).unwrap();

    let gate = wheel
        .control
        .gate_write(wheel.control.write_count() + 1, GateMode::IgnoreCancel);
    let drainer = {
        let runtime = runtime.clone();
        std::thread::spawn(move || runtime.stop_all_and_drain(LONG))
    };
    assert!(gate.wait_entered(LONG));
    std::thread::sleep(Duration::from_millis(30));
    assert!(
        !drainer.is_finished(),
        "returned while the StopAll was still blocked"
    );
    gate.release();
    assert_eq!(drainer.join().unwrap(), Ok(DrainOutcome::Written));
    assert!(wheel.writes().iter().any(|w| w[0] == 0xF3));
    // The mixer was stopped: the next tick is not armed.
    assert_eq!(timer.wait_until_blocked(LONG), Some(None));
    runtime.shutdown();
}

#[test]
fn stop_all_and_drain_without_output_stops_the_mixer() {
    let script = Script::default();
    script.play(500);
    let (runtime, _timer) = start_manual(script.mixer());
    assert_eq!(runtime.stop_all_and_drain(LONG), Ok(DrainOutcome::NoOutput));
    assert_eq!(script.stop_all_calls(), 1);
}

#[test]
fn write_failure_stops_force_and_faults_the_output() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let pump = wheel.pump();
    let (runtime, timer) = start_manual(Coordinator::default());
    let events = runtime.events();
    runtime
        .attach_output(as_sink(&pump), wheel.protocol, LONG)
        .unwrap();
    let (session, handle) = runtime
        .invoke(|c, now| play_constant(c, now, 3_000), LONG)
        .unwrap();
    pump.flush(LONG).unwrap();

    wheel.control.fail_next_write(HidError::NotConnected);
    let _ = timer.fire(Micros::ZERO, LONG);
    let event = events
        .recv_matching(LONG, |e| matches!(e, RuntimeEvent::OutputFaulted { .. }))
        .unwrap();
    assert_eq!(event, RuntimeEvent::OutputFaulted { output: pump.id() });
    // The runtime called Mixer::stop_all: the owner's effect is stopped.
    let state = runtime
        .invoke(move |c, _| c.effect_status(session, handle), LONG)
        .unwrap()
        .unwrap();
    assert_ne!(state, EffectPlaybackState::Playing);
    let attempts = wheel.attempts();
    assert_eq!(attempts[attempts.len() - 2], (0x1C, false));
    assert_eq!(attempts[attempts.len() - 1], (0xF3, true));
    assert_eq!(wheel.control.drop_count(), 1);
    assert_eq!(timer.wait_until_blocked(LONG), Some(None));
    runtime.shutdown();
}

#[test]
fn write_timeout_faults_the_output_and_stops_the_mixer() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let mut options = pump_options();
    options.write_timeout = Duration::from_millis(20);
    let pump = wheel.pump_with(options);
    let script = Script::default();
    let (runtime, _timer) = start_manual(script.mixer());
    let events = runtime.events();
    runtime
        .attach_output(as_sink(&pump), wheel.protocol, LONG)
        .unwrap();
    pump.flush(LONG).unwrap();
    wheel.control.set_write_delay(Duration::from_secs(30));
    runtime.invoke(|m, _| m.0.play(4_000), LONG).unwrap();
    assert!(
        events
            .recv_matching(LONG, |e| matches!(e, RuntimeEvent::OutputFaulted { .. }))
            .is_some()
    );
    assert_eq!(
        pump.fault().unwrap().reason,
        logicontrol_runtime::OutputFaultReason::Write(HidError::Timeout)
    );
    assert_eq!(script.stop_all_calls(), 1);
    assert_eq!(wheel.control.drop_count(), 1);
}

#[test]
fn detach_while_a_write_is_gated() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let pump = wheel.pump();
    let script = Script::default();
    script.play(1_000);
    let (runtime, timer) = start_manual(script.mixer());
    runtime
        .attach_output(as_sink(&pump), wheel.protocol, LONG)
        .unwrap();
    pump.flush(LONG).unwrap();

    let gate = wheel
        .control
        .gate_write(wheel.control.write_count() + 1, GateMode::IgnoreCancel);
    runtime.invoke(|m, _| m.0.play(2_000), LONG).unwrap();
    assert!(gate.wait_entered(LONG));

    let started = Instant::now();
    let detached = runtime.detach_output(LONG).unwrap().expect("attached");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(detached.sink.id(), pump.id());
    // The runtime keeps ticking without the output.
    runtime.invoke(|m, _| m.0.play(3_000), LONG).unwrap();
    assert!(timer.fire(Micros::ZERO, LONG).is_some());

    gate.release();
    detached
        .sink
        .wait_for_barrier(detached.stop_all, LONG)
        .unwrap();
    pump.flush(LONG).unwrap();
    let writes = wheel.writes();
    assert_eq!(writes.last().unwrap()[0], 0xF3);
    assert!(!writes.iter().any(|w| {
        w[0] == 0x1C
            && w[2]
                == wheel
                    .protocol
                    .constant(FirmwareSlot::CONSTANT, FirmwareSlotOperation::Update, 3_000)
                    .0[2]
    }));
    runtime.shutdown();
}

#[test]
fn mixer_panic_takes_the_fault_path() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let pump = wheel.pump();
    let script = Script::default();
    script.play(2_500);
    let (runtime, timer) = start_manual(script.mixer());
    let events = runtime.events();
    runtime
        .attach_output(as_sink(&pump), wheel.protocol, LONG)
        .unwrap();
    pump.flush(LONG).unwrap();
    {
        let mut state = script.lock();
        state.panic_on_render = Some(state.renders + 2);
    }
    assert!(timer.fire(Micros::ZERO, LONG).is_some());
    let _ = timer.fire(Micros::ZERO, Duration::from_millis(200));

    let event = events
        .recv_matching(LONG, |e| matches!(e, RuntimeEvent::RuntimeFaulted { .. }))
        .unwrap();
    assert_eq!(
        event,
        RuntimeEvent::RuntimeFaulted {
            reason: "scripted mixer panic".to_owned()
        }
    );
    // Fail-safe output: zero force then StopAll, written before the event was raised.
    pump.flush(LONG).unwrap();
    assert_eq!(wheel.writes().last().unwrap()[0], 0xF3);
    assert!(!runtime.is_running());
    assert_eq!(
        runtime.fault_reason().as_deref(),
        Some("scripted mixer panic")
    );
    let started = Instant::now();
    assert!(matches!(
        runtime.invoke(|_, _| (), LONG),
        Err(RuntimeError::Faulted { .. })
    ));
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(runtime.telemetry().runtime_faults, 1);
    assert!(matches!(
        runtime.shutdown(),
        ShutdownOutcome::Faulted { .. }
    ));
    // The mixer was asked to stop as well (best effort).
    assert_eq!(script.stop_all_calls(), 1);
}

#[test]
fn panic_inside_invoke_fails_the_caller_and_faults_the_runtime() {
    let script = Script::default();
    let (runtime, _timer) = start_manual(script.mixer());
    let result = runtime.invoke(|_, _| -> u32 { panic!("closure panic") }, LONG);
    assert_eq!(
        result,
        Err(RuntimeError::Faulted {
            reason: "closure panic".to_owned()
        })
    );
}

#[test]
fn pump_thread_panic_reaches_the_runtime_as_an_output_fault() {
    use logicontrol_hid::{HidDeviceInfo, HidTransport};
    struct Panicky(logicontrol_hid::testing::FakeTransport, u32);
    impl HidTransport for Panicky {
        fn device(&self) -> &HidDeviceInfo {
            self.0.device()
        }
        fn set_output_report(&mut self, report: &[u8]) -> Result<(), HidError> {
            self.0.set_output_report(report)
        }
        fn write_output_report(
            &mut self,
            report: &[u8],
            timeout: Duration,
        ) -> Result<(), HidError> {
            self.1 += 1;
            if self.1 == 4 {
                panic!("pump panic");
            }
            self.0.write_output_report(report, timeout)
        }
        fn canceller(&self) -> Box<dyn Fn() + Send + Sync> {
            self.0.canceller()
        }
    }
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let transport = Panicky(wheel.factory.open_fake(&wheel.device).unwrap(), 0);
    let pump = HidOutputPump::new(Box::new(transport), wheel.protocol, pump_options()).unwrap();
    let script = Script::default();
    script.play(1_000);
    let (runtime, _timer) = start_manual(script.mixer());
    let events = runtime.events();
    runtime
        .attach_output(as_sink(&pump), wheel.protocol, LONG)
        .unwrap();
    // Attach wrote range, autocenter-disable and the force; the next write panics.
    pump.flush(LONG).unwrap();
    runtime.invoke(|m, _| m.0.play(2_000), LONG).unwrap();
    assert_eq!(
        events.recv_matching(LONG, |e| matches!(e, RuntimeEvent::OutputFaulted { .. })),
        Some(RuntimeEvent::OutputFaulted { output: pump.id() })
    );
    assert!(matches!(
        pump.fault().unwrap().reason,
        logicontrol_runtime::OutputFaultReason::Panic(_)
    ));
    assert_eq!(wheel.writes().last().unwrap()[0], 0xF3);
    assert_eq!(script.stop_all_calls(), 1);
    assert!(runtime.is_running());
}

#[test]
fn invoke_timeout_cancels_a_command_that_has_not_started() {
    let (runtime, _timer) = start_manual(Script::default().mixer());
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let blocker = {
        let runtime = runtime.clone();
        std::thread::spawn(move || {
            runtime.invoke(
                move |_, _| {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                },
                LONG,
            )
        })
    };
    started_rx.recv_timeout(LONG).unwrap();

    let ran = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&ran);
    let result = runtime.invoke(
        move |_, _| flag.store(true, Ordering::SeqCst),
        Duration::from_millis(20),
    );
    assert_eq!(result, Err(RuntimeError::Timeout));

    release_tx.send(()).unwrap();
    blocker.join().unwrap().unwrap();
    // A later command runs after the cancelled one would have; it never ran.
    runtime.invoke(|_, _| (), LONG).unwrap();
    assert!(!ran.load(Ordering::SeqCst));
}

// Which of the two timeout outcomes an `invoke` gets depends only on whether
// the runtime thread started the command before the caller's (real-time)
// timeout, a race the reply's lock decides atomically. So instead of hoping a
// fixed timeout lands on one side, every attempt asserts the outcome matches
// the side it landed on: `Timeout` means the command never runs,
// `TimeoutWhileRunning` means it runs to completion and its result is
// discarded. The command blocks on a channel only the test releases, so a
// started command can never finish before the timeout. The timeout doubles
// until the running case has been exercised (it always is once the timeout
// exceeds the thread's wake-up latency); no attempt is retried or ignored.
#[test]
fn invoke_timeout_while_running_discards_the_result() {
    let (runtime, _timer) = start_manual(Script::default().mixer());
    let mut timeout = Duration::from_millis(1);
    loop {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let started = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let (started_flag, finished_flag) = (Arc::clone(&started), Arc::clone(&finished));
        let result = runtime.invoke(
            move |_, _| {
                started_flag.store(true, Ordering::SeqCst);
                // Blocks until released (or the test drops the sender).
                let _ = release_rx.recv();
                finished_flag.store(true, Ordering::SeqCst);
                42
            },
            timeout,
        );
        release_tx.send(()).ok();
        // Commands run in order: once this returns, the one above has either
        // run to completion or been skipped for good.
        runtime.invoke(|_, _| (), LONG).unwrap();
        match result {
            Err(RuntimeError::TimeoutWhileRunning) => {
                assert!(started.load(Ordering::SeqCst));
                assert!(finished.load(Ordering::SeqCst), "it ran to completion");
                break;
            }
            Err(RuntimeError::Timeout) => {
                assert!(
                    !started.load(Ordering::SeqCst),
                    "a cancelled command never runs"
                );
                timeout *= 2;
                assert!(
                    timeout < LONG,
                    "the runtime never started a command in time"
                );
            }
            other => panic!("unexpected outcome {other:?}"),
        }
    }
}

#[test]
fn invoke_after_shutdown_fails_fast() {
    let (runtime, _timer) = start_manual(Script::default().mixer());
    assert_eq!(runtime.shutdown(), ShutdownOutcome::NoOutput);
    assert_eq!(runtime.shutdown(), ShutdownOutcome::NoOutput);
    let started = Instant::now();
    assert_eq!(runtime.invoke(|_, _| (), LONG), Err(RuntimeError::Stopped));
    assert_eq!(
        runtime.detach_output(LONG).unwrap_err(),
        RuntimeError::Stopped
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(
        runtime
            .events()
            .recv_matching(LONG, |e| *e == RuntimeEvent::Stopped)
            .is_some()
    );
}

#[test]
fn dropping_the_last_handle_shuts_down_with_stop_all() {
    let wheel = fake_wheel(WheelModel::G27);
    let pump = wheel.pump();
    let script = Script::default();
    script.play(1_500);
    let (runtime, _timer) = start_manual(script.mixer());
    runtime
        .attach_output(as_sink(&pump), wheel.protocol, LONG)
        .unwrap();
    let clone = runtime.clone();
    drop(runtime);
    assert!(clone.is_running());
    drop(clone);
    assert_eq!(script.stop_all_calls(), 1);
    pump.flush(LONG).unwrap();
    assert_eq!(wheel.writes().last().unwrap()[0], 0xF3);
}

#[test]
fn attaching_twice_is_refused() {
    let (runtime, _timer) = start_manual(Script::default().mixer());
    let first: Arc<dyn OutputSink> = RecordingSink::new();
    let second: Arc<dyn OutputSink> = RecordingSink::new();
    runtime.attach_output(first, dfgt(), LONG).unwrap();
    assert_eq!(
        runtime.attach_output(second, dfgt(), LONG),
        Err(RuntimeError::AlreadyAttached)
    );
}

// StopAll on IPC loss / client crash (the service calls close_session) and on
// device removal: both requests reach the wheel as a StopAll barrier.
#[test]
fn session_loss_and_device_removal_publish_stop_all() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let pump = wheel.pump();
    let (runtime, _timer) = start_manual(Coordinator::default());
    runtime
        .attach_output(as_sink(&pump), wheel.protocol, LONG)
        .unwrap();
    let (session, _) = runtime
        .invoke(|c, now| play_constant(c, now, 3_000), LONG)
        .unwrap();
    pump.flush(LONG).unwrap();
    let before = wheel.writes().len();
    runtime
        .invoke(move |c, now| c.close_session(now, session), LONG)
        .unwrap()
        .unwrap();
    pump.flush(LONG).unwrap();
    assert_eq!(wheel.writes()[before][0], 0xF3);

    runtime
        .invoke(|c, now| play_constant(c, now, 3_000), LONG)
        .unwrap();
    pump.flush(LONG).unwrap();
    let before = wheel.writes().len();
    runtime.invoke(|c, _| c.device_removed(), LONG).unwrap();
    pump.flush(LONG).unwrap();
    assert_eq!(wheel.writes()[before][0], 0xF3);
    runtime.shutdown();
}
