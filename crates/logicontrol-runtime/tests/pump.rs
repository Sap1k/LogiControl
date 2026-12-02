// SPDX-License-Identifier: GPL-3.0-or-later

//! The HID output pump over fake transports.

mod common;

use common::*;
use logicontrol_engine::{ConditionChange, ConditionSlotChange};
use logicontrol_hid::testing::{FakeTransport, GateMode, OutputPath};
use logicontrol_hid::{HidDeviceInfo, HidError, HidTransport};
use logicontrol_protocol::{FirmwareSlot, WheelModel};
use logicontrol_runtime::{FlushError, HidOutputPump, OutputFaultReason, OutputSink};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const START_SLOT0: u8 = 0x11;
const UPDATE_SLOT0: u8 = 0x1C;

// Ported from RuntimeTests.HidPumpCoalescesSlotZeroWhileAWriteIsPending (theory over the
// completion time). The first write is additionally held at a gate so coalescing is
// guaranteed rather than likely.
//
// Deviation: legacy asserted the last report was the force (`[3] == 0xFF`). The pump now
// writes a final StopAll when it is dropped, so the last *force* report is checked and the
// final report must be StopAll. The last force is +10 000, which is 0x01 since the
// constant-force sign fix (positive turns right; hardware observation 2026-11-29); the
// legacy byte was 0xFF.
#[test]
fn hid_pump_coalesces_slot_zero_while_a_write_is_pending() {
    for completion in [
        Duration::from_micros(250),
        Duration::from_millis(1),
        Duration::from_millis(3),
        Duration::from_millis(10),
    ] {
        let wheel = fake_wheel(WheelModel::DrivingForceGT);
        wheel.control.set_write_delay(completion);
        let gate = wheel.control.gate_write(1, GateMode::IgnoreCancel);
        let pump = wheel.pump();
        for i in 0..=100 {
            pump.publish_software_force(i * 100);
        }
        assert!(gate.wait_entered(LONG));
        gate.release();
        pump.flush(LONG).unwrap();

        let telemetry = pump.output_telemetry();
        assert!(telemetry.coalesced_reports > 0, "{completion:?}");
        assert_eq!(telemetry.desired_publications, 101);
        assert!(telemetry.hid_submissions >= telemetry.hid_completions);
        assert!(telemetry.hid_completions > 0);
        assert_eq!(
            telemetry.hid_completions,
            telemetry.hid_duration.iter().sum::<u64>()
        );
        assert_eq!(
            telemetry.hid_completions,
            telemetry.publication_to_completion.iter().sum::<u64>()
        );
        drop(pump);

        let writes = wheel.writes();
        let forces: Vec<_> = writes.iter().filter(|w| w[0] & 0x0F != 0x03).collect();
        assert!(
            (1..=2).contains(&forces.len()),
            "{completion:?}: {writes:x?}"
        );
        assert_eq!(forces.last().unwrap()[2], 0x01);
        assert_eq!(writes.last().unwrap()[0], 0xF3);
        assert_eq!(wheel.control.set_output_count(), 0);
    }
}

// Ported from RuntimeTests.HidPumpStartsThenUpdatesSlotZeroAndSkipsInitialZero.
#[test]
fn hid_pump_starts_then_updates_slot_zero_and_skips_initial_zero() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let pump = wheel.pump();
    pump.publish_software_force(0);
    pump.publish_software_force(1_000);
    assert!(wheel.wait_writes(1));
    pump.flush(LONG).unwrap();
    assert_eq!(wheel.writes()[0][0], START_SLOT0);

    pump.publish_software_force(2_000);
    assert!(wheel.wait_writes(2));
    assert_eq!(wheel.writes()[1][0], UPDATE_SLOT0);

    pump.publish_software_force(0);
    assert!(wheel.wait_writes(3));
    assert_eq!(wheel.writes()[2][0], UPDATE_SLOT0);
    assert_eq!(wheel.writes()[2][2], 0x80);
    assert_eq!(wheel.writes().len(), 3);
}

// Ported from RuntimeTests.HidPumpResetBarrierMakesNextForceStart (both cases).
#[test]
fn hid_pump_reset_barrier_makes_next_force_start() {
    for stop_all in [false, true] {
        let wheel = fake_wheel(WheelModel::DrivingForceGT);
        let pump = wheel.pump();
        pump.publish_software_force(1_000);
        pump.flush(LONG).unwrap();
        let reset = if stop_all {
            wheel.protocol.stop_all()
        } else {
            wheel.protocol.slot_stop(FirmwareSlot::CONSTANT)
        };
        pump.publish_barrier_and_wait(reset, LONG).unwrap();
        pump.publish_software_force(2_000);
        pump.flush(LONG).unwrap();
        let writes = wheel.writes();
        assert_eq!(writes[0][0], START_SLOT0);
        assert_eq!(writes[1][0], if stop_all { 0xF3 } else { 0x13 });
        assert_eq!(writes[2][0], START_SLOT0);
        assert_eq!(
            writes[2],
            wheel
                .protocol
                .constant(
                    FirmwareSlot::CONSTANT,
                    logicontrol_protocol::FirmwareSlotOperation::Start,
                    2_000
                )
                .0
        );
    }
}

// Ported from RuntimeTests.StopAllFenceSuppressesOlderCoalescedForceButAllowsNewStart.
// Nothing published before a StopAll barrier is written after it.
#[test]
fn stop_all_fence_suppresses_older_coalesced_force_but_allows_new_start() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let gate = wheel.control.gate_write(1, GateMode::IgnoreCancel);
    let pump = wheel.pump();
    pump.publish_software_force(1_000);
    assert!(gate.wait_entered(LONG));

    pump.publish_software_force(2_000);
    let barrier = pump.publish_barrier(wheel.protocol.stop_all());
    pump.publish_software_force(0);
    gate.release();

    pump.wait_for_barrier(barrier, LONG).unwrap();
    pump.flush(LONG).unwrap();
    let writes = wheel.writes();
    assert_eq!(writes.len(), 2, "{writes:x?}");
    assert_eq!(writes[0][0], START_SLOT0);
    assert_eq!(
        writes[0][2],
        wheel
            .protocol
            .constant(
                FirmwareSlot::CONSTANT,
                logicontrol_protocol::FirmwareSlotOperation::Start,
                1_000
            )
            .0[2]
    );
    assert_eq!(writes[1][0], 0xF3);

    pump.publish_software_force(3_000);
    pump.flush(LONG).unwrap();
    assert_eq!(wheel.writes()[2][0], START_SLOT0);
}

// Ported from RuntimeTests.HidPumpPreservesBarrierOrder.
#[test]
fn hid_pump_preserves_barrier_order() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    {
        let pump = wheel.pump();
        let range = wheel.protocol.range(540).unwrap();
        assert_eq!(range.as_slice().len(), 1);
        pump.publish_barrier(range.as_slice()[0]);
        pump.publish_barrier(wheel.protocol.stop_all());
        pump.flush(LONG).unwrap();
    }
    let writes = wheel.writes();
    assert_eq!(writes[0][0], 0xF8);
    assert_eq!(writes[1][0], 0xF3);
}

#[test]
fn barriers_and_condition_changes_share_one_fifo() {
    let wheel = fake_wheel(WheelModel::G27);
    let gate = wheel.control.gate_write(1, GateMode::IgnoreCancel);
    let pump = wheel.pump();
    pump.publish_barrier(wheel.protocol.disable_autocenter());
    assert!(gate.wait_entered(LONG));
    let stop_slot = |slot| ConditionSlotChange {
        change: ConditionChange::Stop,
        slot,
        handle: 1,
    };
    pump.publish_condition_change(&stop_slot(0));
    pump.publish_barrier(wheel.protocol.enable_autocenter());
    pump.publish_condition_change(&stop_slot(2));
    // Invalid input fails safe: a slot outside 0..3 becomes StopAll.
    pump.publish_condition_change(&stop_slot(7));
    gate.release();
    pump.flush(LONG).unwrap();
    let order: Vec<u8> = wheel.writes().iter().map(|w| w[0]).collect();
    assert_eq!(order, vec![0xF5, 0x23, 0x14, 0x83, 0xF3]);
}

#[test]
fn software_force_is_clamped_at_the_output_stage() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let pump = wheel.pump();
    pump.publish_software_force(50_000);
    pump.flush(LONG).unwrap();
    pump.publish_software_force(i32::MIN);
    pump.flush(LONG).unwrap();
    let writes = wheel.writes();
    // Positive full scale turns right (0x01), negative full scale left (0xFF);
    // mirrored from the legacy bytes by the sign fix of 2026-11-29.
    assert_eq!(writes[0][2], 0x01);
    assert_eq!(writes[1][2], 0xFF);
}

// Ported from RuntimeTests.HidWriteFailureAttemptsStopAllClosesTransportAndSignalsFault.
#[test]
fn hid_write_failure_attempts_stop_all_closes_transport_and_signals_fault() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    wheel
        .control
        .fail_always(OutputPath::Write, Some(HidError::Io(31)));
    let pump = wheel.pump();
    let woken = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&woken);
    pump.set_fault_waker(Some(Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    })));
    pump.publish_software_force(1_000);

    assert!(pump.wait_faulted(LONG));
    assert!(pump.is_faulted());
    let fault = pump.fault().unwrap();
    assert_eq!(fault.reason, OutputFaultReason::Write(HidError::Io(31)));
    assert!(!fault.stop_all_written);
    assert!(wheel.control.write_count() >= 2);
    assert_eq!(wheel.attempts().last(), Some(&(0xF3, false)));
    assert_eq!(wheel.control.drop_count(), 1);
    assert_eq!(pump.output_telemetry().write_failures, 1);
    assert_eq!(woken.load(Ordering::SeqCst), 1);
    // Output is refused afterwards; barrier waits fail instead of hanging.
    let ticket = pump.publish_barrier(wheel.protocol.stop_all());
    assert_eq!(
        pump.wait_for_barrier(ticket, LONG),
        Err(FlushError::Faulted)
    );
    pump.publish_software_force(5_000);
    drop(pump);
    assert_eq!(wheel.control.write_count(), 2);
}

/// What one observer saw at the moment it learned of the fault.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Observation {
    is_faulted: bool,
    reason: Option<OutputFaultReason>,
    transport_drops: u64,
}

fn observe(
    pump: &HidOutputPump,
    wheel: &logicontrol_hid::testing::FakeTransportControl,
) -> Observation {
    Observation {
        is_faulted: pump.is_faulted(),
        reason: pump.fault().map(|fault| fault.reason),
        transport_drops: wheel.drop_count(),
    }
}

// Regression for a fault-publication race: `faulted` was set (and waiters
// woken) before the StopAll attempt, and `is_faulted()` only after `fault()`
// was published and the waiters notified, so `wait_faulted` could return true
// with `is_faulted()` still false. The best-effort StopAll is held at a gate,
// which freezes the pump in the middle of fault handling; nothing may report
// the fault until handling is complete, and then every signal must agree.
#[test]
fn every_fault_signal_is_observable_only_after_fault_handling_completes() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    wheel.control.fail_next_write(HidError::Io(31));
    let stop_all_gate = wheel.control.gate_write(2, GateMode::IgnoreCancel);
    let pump = wheel.pump();

    let seen_by_waker = Arc::new(std::sync::Mutex::new(Vec::new()));
    {
        let weak = Arc::downgrade(&pump);
        let control = wheel.control.clone();
        let seen = Arc::clone(&seen_by_waker);
        pump.set_fault_waker(Some(Arc::new(move || {
            if let Some(pump) = weak.upgrade() {
                seen.lock().unwrap().push(observe(&pump, &control));
            }
        })));
    }
    // The only published report, so it is the first (failing) write.
    let ticket = pump.publish_barrier(wheel.protocol.disable_autocenter());

    let spawn = |wait: fn(&HidOutputPump, BarrierTicketArg) -> bool| {
        let pump = Arc::clone(&pump);
        let control = wheel.control.clone();
        std::thread::spawn(move || {
            let signalled = wait(&pump, BarrierTicketArg(ticket));
            (signalled, observe(&pump, &control))
        })
    };
    let waiters = [
        spawn(|pump, _| pump.wait_faulted(LONG)),
        spawn(|pump, t| pump.wait_for_barrier(t.0, LONG) == Err(FlushError::Faulted)),
        spawn(|pump, _| pump.flush(LONG) == Err(FlushError::Faulted)),
    ];

    // Frozen inside fault handling: the failed write is done, the StopAll is
    // blocked, the transport is still open. No signal may be visible yet.
    assert!(stop_all_gate.wait_entered(LONG));
    assert!(!pump.is_faulted());
    assert_eq!(pump.fault(), None);
    assert!(!pump.wait_faulted(Duration::ZERO));
    assert_eq!(
        pump.wait_for_barrier(ticket, Duration::ZERO),
        Err(FlushError::Timeout)
    );
    assert_eq!(pump.flush(Duration::ZERO), Err(FlushError::Timeout));
    assert_eq!(wheel.control.drop_count(), 0);
    assert!(seen_by_waker.lock().unwrap().is_empty());
    assert!(waiters.iter().all(|w| !w.is_finished()));
    pump.publish_software_force(5_000); // refused: the pump stopped accepting

    stop_all_gate.release();
    let complete = Observation {
        is_faulted: true,
        reason: Some(OutputFaultReason::Write(HidError::Io(31))),
        transport_drops: 1,
    };
    for waiter in waiters {
        assert_eq!(waiter.join().unwrap(), (true, complete.clone()));
    }
    assert_eq!(
        *seen_by_waker.lock().unwrap(),
        std::slice::from_ref(&complete)
    );
    assert!(pump.fault().unwrap().stop_all_written);
    assert_eq!(wheel.attempts(), vec![(0xF5, false), (0xF3, true)]);

    // A waker installed after the fault runs at once, with the same view.
    let late = Arc::new(std::sync::Mutex::new(Vec::new()));
    {
        let weak = Arc::downgrade(&pump);
        let control = wheel.control.clone();
        let late = Arc::clone(&late);
        pump.set_fault_waker(Some(Arc::new(move || {
            if let Some(pump) = weak.upgrade() {
                late.lock().unwrap().push(observe(&pump, &control));
            }
        })));
    }
    assert_eq!(*late.lock().unwrap(), [complete]);
}

// `wait_faulted` is the last fault signal: it returns only after the fault
// waker has returned (the ported test below relies on that). Held inside the
// waker, the fault is already fully visible to everything else.
#[test]
fn wait_faulted_returns_only_after_the_fault_waker_has_run() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    wheel.control.fail_next_write(HidError::Io(31));
    let pump = wheel.pump();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = std::sync::Mutex::new(release_rx);
    pump.set_fault_waker(Some(Arc::new(move || {
        let _ = entered_tx.send(());
        let _ = release_rx.lock().unwrap().recv();
    })));
    let ticket = pump.publish_barrier(wheel.protocol.disable_autocenter());
    let waiter = {
        let pump = Arc::clone(&pump);
        std::thread::spawn(move || pump.wait_faulted(LONG))
    };

    entered_rx.recv_timeout(LONG).unwrap();
    assert!(pump.is_faulted());
    assert!(pump.fault().is_some());
    assert_eq!(wheel.control.drop_count(), 1);
    assert_eq!(
        pump.wait_for_barrier(ticket, Duration::ZERO),
        Err(FlushError::Faulted)
    );
    assert!(!pump.wait_faulted(Duration::ZERO));
    assert!(!waiter.is_finished());

    release_tx.send(()).unwrap();
    assert!(waiter.join().unwrap());
    assert!(pump.wait_faulted(Duration::ZERO));
}

/// Lets the waiter closures above stay plain `fn` pointers.
#[derive(Copy, Clone)]
struct BarrierTicketArg(logicontrol_runtime::BarrierTicket);

#[test]
fn write_error_then_best_effort_stop_all_succeeds() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    wheel.control.fail_next_write(HidError::NotConnected);
    let pump = wheel.pump();
    pump.publish_software_force(1_000);
    assert!(pump.wait_faulted(LONG));
    assert!(pump.fault().unwrap().stop_all_written);
    assert_eq!(wheel.attempts(), vec![(START_SLOT0, false), (0xF3, true)]);
    assert_eq!(wheel.control.drop_count(), 1);
}

#[test]
fn write_timeout_faults_the_pump() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    wheel.control.set_write_delay(Duration::from_secs(30));
    let mut options = pump_options();
    options.write_timeout = Duration::from_millis(20);
    let pump = wheel.pump_with(options);
    pump.publish_software_force(1_000);
    assert!(pump.wait_faulted(LONG));
    assert_eq!(
        pump.fault().unwrap().reason,
        OutputFaultReason::Write(HidError::Timeout)
    );
    assert_eq!(
        wheel.control.write_count(),
        2,
        "force write plus best-effort StopAll"
    );
    assert_eq!(wheel.control.drop_count(), 1);
}

#[test]
fn full_queue_faults_safe_instead_of_dropping_a_barrier() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let gate = wheel.control.gate_write(1, GateMode::IgnoreCancel);
    let mut options = pump_options();
    options.queue_capacity = 4;
    let pump = wheel.pump_with(options);
    pump.publish_barrier(wheel.protocol.disable_autocenter());
    assert!(gate.wait_entered(LONG));
    let tickets: Vec<_> = (0..6)
        .map(|_| pump.publish_barrier(wheel.protocol.enable_autocenter()))
        .collect();
    gate.release();
    assert!(pump.wait_faulted(LONG));
    assert_eq!(
        pump.fault().unwrap().reason,
        OutputFaultReason::QueueOverflow
    );
    for ticket in tickets {
        assert_eq!(
            pump.wait_for_barrier(ticket, LONG),
            Err(FlushError::Faulted)
        );
    }
    // The in-flight report completed, nothing queued was written, StopAll followed.
    let order: Vec<u8> = wheel.writes().iter().map(|w| w[0]).collect();
    assert_eq!(order, vec![0xF5, 0xF3]);
    assert_eq!(wheel.control.drop_count(), 1);
}

#[test]
fn shutdown_wins_over_a_pending_queue_overflow() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let gate = wheel.control.gate_write(1, GateMode::HonorCancel);
    let mut options = pump_options();
    options.queue_capacity = 4;
    options.write_timeout = Duration::from_millis(5);
    let pump = wheel.pump_with(options);
    pump.publish_barrier(wheel.protocol.disable_autocenter());
    assert!(gate.wait_entered(LONG));
    let tickets: Vec<_> = (0..6)
        .map(|_| pump.publish_barrier(wheel.protocol.enable_autocenter()))
        .collect();
    // The writer is stuck in the first write, so the overflow is still
    // pending when shutdown arrives; shutdown cancels the write and wins.
    pump.shutdown();
    assert_eq!(pump.fault(), None, "a shutdown is not a fault");
    assert!(!pump.is_faulted());
    for ticket in tickets {
        assert_eq!(pump.wait_for_barrier(ticket, LONG), Err(FlushError::Closed));
    }
    assert_eq!(wheel.control.cancel_count(), 1);
    assert_eq!(wheel.attempts(), vec![(0xF5, false), (0xF3, true)]);
    assert_eq!(wheel.control.drop_count(), 1);
}

/// Delegates to a fake transport but panics on the `panic_on`-th write.
struct PanickingTransport {
    inner: FakeTransport,
    writes: u64,
    panic_on: u64,
}

impl HidTransport for PanickingTransport {
    fn device(&self) -> &HidDeviceInfo {
        self.inner.device()
    }

    fn set_output_report(&mut self, report: &[u8]) -> Result<(), HidError> {
        self.inner.set_output_report(report)
    }

    fn write_output_report(&mut self, report: &[u8], timeout: Duration) -> Result<(), HidError> {
        self.writes += 1;
        if self.writes == self.panic_on {
            panic!("injected transport panic");
        }
        self.inner.write_output_report(report, timeout)
    }

    fn canceller(&self) -> Box<dyn Fn() + Send + Sync> {
        self.inner.canceller()
    }
}

pub fn panicking_pump(wheel: &FakeWheel, panic_on: u64) -> Arc<HidOutputPump> {
    let transport = PanickingTransport {
        inner: wheel.factory.open_fake(&wheel.device).unwrap(),
        writes: 0,
        panic_on,
    };
    HidOutputPump::new(Box::new(transport), wheel.protocol, pump_options()).unwrap()
}

#[test]
fn writer_thread_panic_faults_safe() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let pump = panicking_pump(&wheel, 2);
    pump.publish_software_force(1_000);
    pump.flush(LONG).unwrap();
    pump.publish_software_force(2_000);
    assert!(pump.wait_faulted(LONG));
    let fault = pump.fault().unwrap();
    assert_eq!(
        fault.reason,
        OutputFaultReason::Panic("injected transport panic".to_owned())
    );
    assert!(fault.stop_all_written);
    assert_eq!(wheel.writes().last().unwrap()[0], 0xF3);
    assert_eq!(wheel.control.drop_count(), 1);
    assert!(pump.is_faulted());
}

#[test]
fn drop_writes_a_final_stop_all_and_closes_the_transport() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let pump = wheel.pump();
    pump.publish_software_force(4_000);
    pump.flush(LONG).unwrap();
    pump.shutdown();
    // After shutdown nothing is accepted and waits report the closed pump.
    let ticket = pump.publish_barrier(wheel.protocol.disable_autocenter());
    assert_eq!(pump.wait_for_barrier(ticket, LONG), Err(FlushError::Closed));
    drop(pump);
    let writes = wheel.writes();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[1][0], 0xF3);
    assert_eq!(wheel.control.drop_count(), 1);
    assert_eq!(wheel.control.set_output_count(), 0);
}

#[test]
fn drop_cancels_a_stuck_write_after_the_grace_period() {
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let gate = wheel.control.gate_write(1, GateMode::HonorCancel);
    let mut options = pump_options();
    options.write_timeout = Duration::from_millis(5);
    let pump = wheel.pump_with(options);
    pump.publish_software_force(1_000);
    assert!(gate.wait_entered(LONG));
    drop(pump);
    assert_eq!(wheel.control.cancel_count(), 1);
    assert_eq!(wheel.attempts(), vec![(START_SLOT0, false), (0xF3, true)]);
    assert_eq!(wheel.control.drop_count(), 1);
}

#[test]
fn mismatched_report_length_is_refused_and_the_transport_returned() {
    use logicontrol_hid::HidTransportFactory;
    let wheel = fake_wheel(WheelModel::DrivingForceGT);
    let mut device = wheel.device.clone();
    device.output_report_len = 9;
    let transport = wheel.factory.open_for_output(&device).unwrap();
    let error = HidOutputPump::new(transport, wheel.protocol, pump_options()).unwrap_err();
    assert_eq!(
        error.error,
        HidError::InvalidReportLength {
            expected: 8,
            actual: 9
        }
    );
    assert_eq!(error.transport.device().output_report_len, 9);
    assert_eq!(wheel.control.write_count(), 0);
}
