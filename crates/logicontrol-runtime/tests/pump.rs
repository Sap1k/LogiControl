// SPDX-License-Identifier: GPL-3.0-or-later

//! The HID output pump over fake transports.

mod common;

use common::*;
use logicontrol_engine::{ConditionChangeKind, ConditionSlotChange};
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
// final report must be StopAll.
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
        assert_eq!(forces.last().unwrap()[2], 0xFF);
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
        assert_eq!(range.len(), 1);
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
        change: ConditionChangeKind::Stop,
        slot,
        handle: 1,
        parameters: None,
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
    assert_eq!(writes[0][2], 0xFF);
    assert_eq!(writes[1][2], 0x01);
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
