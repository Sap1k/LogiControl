// SPDX-License-Identifier: GPL-3.0-or-later

//! Scenario 4: every path that must take force off the wheel, end to end.
//! For each, the ordered output log must show the firmware StopAll (and no
//! slot-0 force after it), and nothing may be written once the transport is
//! closed.

mod common;

use common::*;
use logicontrol_client::ControlApi;
use logicontrol_common::Micros;
use logicontrol_hid::HidError;
use logicontrol_hid::testing::{FakeEnumerator, FakeHid, devices};
use logicontrol_protocol::{FirmwareSlotOperation, ForceEffectKind, WheelModel};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use windows::Win32::Devices::HumanInterfaceDevice::{DIEFFECT, DIEP_ALLPARAMS};

const CHILD_ENV: &str = "LOGICONTROL_E2E_CRASH_CHILD";

fn dfgt() -> (FakeHid, String) {
    let device = devices::native(WheelModel::DrivingForceGT, "e2e-safety");
    let path = device.path.clone();
    (
        FakeHid {
            enumerator: FakeEnumerator::with_devices(vec![device]),
            ..FakeHid::new()
        },
        path,
    )
}

fn started() -> (Broker, String) {
    let (hid, path) = dfgt();
    let broker = Builder::new(hid).start();
    broker.wait_ready();
    (broker, path)
}

/// Binds, downloads and starts a constant force of `magnitude`, and waits
/// until the wheel applies it. Returns the handle.
fn play(broker: &Broker, game: &Game<'_>, path: &str, magnitude: i32) -> u32 {
    assert_eq!(game.bind(path), S_OK);
    let mut effect = Effect::constant(magnitude);
    let handle = game.create(&mut effect).expect("download");
    assert_eq!(game.start(handle), S_OK);
    let wheel = Wheel::new(WheelModel::DrivingForceGT);
    let byte = wheel.constant(FirmwareSlotOperation::Start, magnitude)[3];
    assert!(
        broker.wait_writes(|w| wire_force_is(w, byte)),
        "force {magnitude} never reached the wheel: {:02x?}",
        broker.writes()
    );
    handle
}

/// After `mark`, a StopAll is written and the wheel applies no force.
fn expect_stopped(broker: &Broker, mark: usize, what: &str) {
    broker.expect_writes(mark, what, |w| stop_all_after(w, 0).is_some());
    // The reports published together with the StopAll (slot stop, idle
    // autocenter) follow it within the same pump drain: let the log settle.
    settle(broker);
    let writes = broker.writes();
    let after = stop_all_after(&writes, mark).expect("StopAll");
    assert!(
        slot0_forces(&writes[after..]).is_empty(),
        "{what}: force after the StopAll: {:02x?}",
        &writes[after..]
    );
    assert_eq!(wire_force(&writes), None, "{what}");
}

/// Waits (bounded) until nothing has been written for 100 ms.
fn settle(broker: &Broker) {
    let log = broker.hid.transports.log();
    let settled = (0..200).any(|_| {
        let count = log.len();
        !log.wait_until(Duration::from_millis(100), |r| r.len() > count)
    });
    assert!(
        settled,
        "the output never settled: {:02x?}",
        broker.writes()
    );
}

/// Nothing more reaches the wheel for a short while.
fn expect_quiet(broker: &Broker, what: &str) {
    let count = broker.records().len();
    assert!(
        !broker
            .hid
            .transports
            .log()
            .wait_until(Duration::from_millis(100), |r| r.len() > count),
        "{what}: written afterwards: {:02x?}",
        &broker.records()[count..]
    );
}

#[test]
fn game_releases_the_driver_mid_effect() {
    let _serial = serial();
    let (broker, path) = started();
    let dll = Dll::load();
    let game = dll.game();
    play(&broker, &game, &path, 6_000);
    let mark = broker.writes().len();
    assert_eq!(game.release(), 0);
    expect_stopped(&broker, mark, "release mid-effect");
    wait_no_sessions(&broker);
    assert!(broker.host().cached_status().owner.is_none());
    expect_quiet(&broker, "after release");
    dll.unload();
    broker.finish();
}

#[test]
fn directinput_unbinding_mid_effect_stops_the_wheel() {
    let _serial = serial();
    let (broker, path) = started();
    let dll = Dll::load();
    let game = dll.game();
    let handle = play(&broker, &game, &path, 6_000);
    let mark = broker.writes().len();
    // DeviceID(begin = 0): DirectInput releasing the device ends the session.
    assert_eq!(game.unbind(), S_OK);
    expect_stopped(&broker, mark, "unbind mid-effect");
    wait_no_sessions(&broker);
    // The driver forgot the device: calls need DeviceID again.
    assert_eq!(game.start(handle), E_INVALIDARG);
    assert_eq!(game.release(), 0);
    dll.unload();
    broker.finish();
}

/// The child half of the crash scenario: a separate game process that plays
/// a force and then waits to be killed. Does nothing in a normal test run.
#[test]
fn crash_child_entry() {
    let Ok(path) = std::env::var(CHILD_ENV) else {
        return;
    };
    assert_eq!(
        std::env::var("LOGICONTROL_FORBID_HID").as_deref(),
        Ok("1"),
        "the game process runs only with LOGICONTROL_FORBID_HID=1"
    );
    let dll = Dll::load();
    let game = dll.game();
    assert_eq!(game.bind(&path), S_OK);
    let mut effect = Effect::constant(7_000);
    let handle = game.create(&mut effect).expect("download");
    assert_eq!(game.start(handle), S_OK);
    println!("PLAYING");
    // Killed by the parent long before this ends.
    std::thread::sleep(Duration::from_secs(60));
    std::process::exit(3);
}

/// A game process crashes: the parent runs a second copy of this test binary
/// as the game (the real provider DLL inside another process, 32-bit on
/// i686), lets it play, and kills it with `TerminateProcess`. The kernel
/// closes its pipe without a Goodbye: the most abrupt end a game can have.
#[test]
fn game_process_crash_without_goodbye_stops_the_wheel() {
    let _serial = serial();
    let (broker, path) = started();
    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(exe)
        .args([
            "--exact",
            "crash_child_entry",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_ENV, &path)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn the game process");
    let stdout = child.stdout.take().expect("child stdout");
    let mut lines = BufReader::new(stdout).lines();
    let playing = lines.any(|line| line.is_ok_and(|l| l.contains("PLAYING")));
    assert!(
        playing,
        "the game process did not start playing: {:?}",
        child.wait()
    );
    let wheel = Wheel::new(WheelModel::DrivingForceGT);
    let byte = wheel.constant(FirmwareSlotOperation::Start, 7_000)[3];
    assert!(broker.wait_writes(|w| wire_force_is(w, byte)));
    assert_eq!(broker.host().cached_status().session_count, 1);
    let mark = broker.writes().len();

    child.kill().expect("TerminateProcess");
    let _ = child.wait();
    expect_stopped(&broker, mark, "game crash");
    wait_no_sessions(&broker);
    assert!(broker.host().cached_status().owner.is_none());
    assert!(
        !has_diagnostic(broker.host(), "sessions", "Goodbye"),
        "the crash must not look like a Goodbye"
    );
    expect_quiet(&broker, "after the crash");
    broker.finish();
}

/// A hung game: the DLL's heartbeat thread is suspended, so nothing arrives
/// on the pipe while it stays open. The owner lease (350 ms of broker time)
/// expires: effects reset, StopAll, ownership released. The game recovers
/// afterwards with a fresh session.
#[test]
fn hung_game_loses_its_lease() {
    let _serial = serial();
    let (broker, path) = started();
    let dll = Dll::load();
    let game = dll.game();
    let handle = play(&broker, &game, &path, 6_000);
    assert!(eventually(|| heartbeat_threads() == 1));
    let ids = heartbeat_thread_ids();
    let suspended = Suspended::thread(ids[0]);

    let mark = broker.writes().len();
    let owner = || {
        broker
            .host()
            .query_coordinator(|c| c.owner_session())
            .expect("coordinator query")
    };
    // 300 ms of silence: still within the lease (queries run on the runtime
    // thread after every tick up to now).
    for _ in 0..6 {
        broker.advance(Micros::from_millis(50));
    }
    assert!(owner().is_some(), "the lease expired early");
    assert_eq!(stop_all_after(&broker.writes(), mark), None);
    // 800 ms: expired (a heartbeat already in the pipe when the thread was
    // suspended can push the expiry by at most one heartbeat).
    for _ in 0..10 {
        broker.advance(Micros::from_millis(50));
    }
    assert!(owner().is_none(), "the lease never expired");
    expect_stopped(&broker, mark, "lease expiry");
    assert!(eventually(|| broker.host().cached_status().owner.is_none()));
    assert!(eventually(|| has_diagnostic(
        broker.host(),
        "sessions",
        "stopped responding"
    )));
    suspended.resume();

    // The expired session is gone: the next request on it is refused
    // (`DIERR_INPUTLOST`) and the pipe closed. Whichever comes first, the
    // resumed heartbeat or this call, meets that refusal; a call after the
    // reconnect finds the old handle unknown on the new session.
    let first = game.start(handle);
    assert!(
        first == DIERR_INPUTLOST || first == DIERR_NOTDOWNLOADED,
        "{first:?}"
    );
    assert_eq!(
        retry(|| game.set_gain(10_000), |hr| *hr == S_OK),
        S_OK,
        "reconnect"
    );
    assert_eq!(game.start(handle), DIERR_NOTDOWNLOADED);
    let mut effect = Effect::constant(4_000);
    let fresh = game.create(&mut effect).expect("re-download");
    let mark = broker.writes().len();
    assert_eq!(game.start(fresh), S_OK);
    let wheel = Wheel::new(WheelModel::DrivingForceGT);
    broker.expect_writes(mark, "fresh effect", |w| {
        w.contains(&wheel.constant(FirmwareSlotOperation::Start, 4_000))
    });
    assert_eq!(game.release(), 0);
    dll.unload();
    broker.finish();
}

/// The positive control for the lease, on real time: with the production
/// clock and timer, the DLL's own heartbeat keeps an idle game's effect
/// playing far past the 350 ms lease; suspending that heartbeat lets the
/// lease expire within a bounded time.
#[test]
fn dll_heartbeat_holds_the_lease_in_real_time() {
    let _serial = serial();
    let (hid, path) = dfgt();
    let broker = Builder::new(hid).real_time().start();
    broker.wait_ready();
    let dll = Dll::load();
    let game = dll.game();
    let handle = play(&broker, &game, &path, 5_000);
    let mark = broker.writes().len();
    // An observation window, not synchronisation: the game makes no call for
    // over three lease periods.
    std::thread::sleep(Duration::from_millis(1_200));
    assert_eq!(
        stop_all_after(&broker.writes(), mark),
        None,
        "the lease expired although the DLL's heartbeat was running"
    );
    assert!(broker.host().cached_status().owner.is_some());

    assert!(eventually(|| heartbeat_threads() == 1));
    let suspended = Suspended::thread(heartbeat_thread_ids()[0]);
    let since = Instant::now();
    expect_stopped(&broker, mark, "real-time lease expiry");
    let elapsed = since.elapsed();
    suspended.resume();
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    let after = game.status(handle).err();
    assert!(
        after == Some(DIERR_INPUTLOST) || after == Some(DIERR_NOTDOWNLOADED),
        "{after:?}"
    );
    assert_eq!(game.release(), 0);
    dll.unload();
    broker.finish();
}

/// The broker shuts down under a playing game: StopAll is the last report and
/// the transport closes. The game's calls fail fast with `DIERR_INPUTLOST`.
/// A broker restarted on the same instance is found again: the old handle is
/// `DIERR_NOTDOWNLOADED`, a fresh download plays.
#[test]
fn broker_shutdown_and_restart_under_a_playing_game() {
    let _serial = serial();
    let (mut broker, path) = started();
    let dll = Dll::load();
    let game = dll.game();
    let handle = play(&broker, &game, &path, 6_000);
    let hid = broker.hid.clone();
    let instance = broker.instance.clone();
    let dir = broker.dir.clone();

    let host = broker.shutdown();
    let writes = broker.writes();
    assert!(
        writes.last().is_some_and(|r| is_stop_all(r)),
        "{:02x?}",
        writes.last()
    );
    assert!(broker.hid.transports.opened().iter().all(|t| t.dropped));
    assert_eq!(host.thread_stats().live(), 0);
    drop(host);

    for _ in 0..5 {
        let called = Instant::now();
        assert_eq!(game.start(handle), DIERR_INPUTLOST);
        assert_eq!(game.set_gain(5_000), DIERR_INPUTLOST);
        let elapsed = called.elapsed();
        assert!(
            elapsed < Duration::from_millis(250),
            "slow failure: {elapsed:?}"
        );
    }
    let count = broker.records().len();

    let broker = Builder::new(hid).instance(instance).dir(dir).start();
    broker.wait_ready();
    let wheel = Wheel::new(WheelModel::DrivingForceGT);
    assert_eq!(
        &broker.writes_to(&path)[count..],
        wheel.attach_sequence(900).as_slice()
    );
    // Reconnect (after the DLL's 1 s negative cache) and re-bind.
    assert_eq!(
        retry(|| game.set_gain(10_000), |hr| *hr == S_OK),
        S_OK,
        "reconnect"
    );
    assert_eq!(broker.host().cached_status().session_count, 1);
    assert_eq!(game.start(handle), DIERR_NOTDOWNLOADED);
    assert_eq!(game.status(handle), Err(DIERR_NOTDOWNLOADED));
    let mut effect = Effect::constant(3_000);
    let fresh = game.create(&mut effect).expect("fresh download");
    let mark = broker.writes().len();
    assert_eq!(game.start(fresh), S_OK);
    broker.expect_writes(mark, "after restart", |w| {
        w.contains(&wheel.constant(FirmwareSlotOperation::Start, 3_000))
    });
    assert_eq!(game.release(), 0);
    dll.unload();
    broker.finish();
}

/// The wheel is unplugged while playing: StopAll, transport closed, game
/// calls fail (`DIERR_INPUTLOST`; old handles `DIERR_NOTDOWNLOADED`).
/// Re-plugged: attached again, the game plays after re-downloading.
#[test]
fn wheel_unplugged_and_replugged_while_playing() {
    let _serial = serial();
    let (broker, path) = started();
    let device = broker.hid.enumerator.devices()[0].clone();
    let dll = Dll::load();
    let game = dll.game();
    let handle = play(&broker, &game, &path, 6_000);
    let mark = broker.writes().len();
    assert!(broker.hid.enumerator.remove_device(&path));
    let _ = broker.hid.notifications.trigger();
    broker.wait_not_ready();
    expect_stopped(&broker, mark, "unplug");
    assert!(eventually(|| broker
        .hid
        .transports
        .opened()
        .iter()
        .all(|t| t.dropped)));
    let count = broker.records().len();
    assert_eq!(game.start(handle), DIERR_INPUTLOST);
    assert_eq!(game.status(handle), Err(DIERR_NOTDOWNLOADED));
    let mut effect = Effect::constant(2_000);
    assert_eq!(game.create(&mut effect), Err(DIERR_INPUTLOST));
    assert_eq!(
        broker.records().len(),
        count,
        "nothing is written while unplugged"
    );

    broker.hid.enumerator.add_device(device);
    let _ = broker.hid.notifications.trigger();
    broker.wait_ready();
    let wheel = Wheel::new(WheelModel::DrivingForceGT);
    let writes = broker.writes_to(&path);
    assert!(
        writes.ends_with(&wheel.attach_sequence(900)),
        "re-attach: {writes:02x?}"
    );
    assert_eq!(broker.hid.transports.opened().len(), 2);
    assert_eq!(game.start(handle), DIERR_NOTDOWNLOADED);
    let fresh = game.create(&mut effect).expect("re-download");
    let mark = broker.writes().len();
    assert_eq!(game.start(fresh), S_OK);
    broker.expect_writes(mark, "after re-plug", |w| {
        w.contains(&wheel.constant(FirmwareSlotOperation::Start, 2_000))
    });
    assert_eq!(game.release(), 0);
    dll.unload();
    broker.finish();
}

/// A transport error while playing (the device vanished under the write)
/// faults the output: best-effort StopAll, transport dropped; a rescan
/// re-attaches and the game recovers after re-downloading.
#[test]
fn output_write_fault_mid_effect_recovers_on_rescan() {
    let _serial = serial();
    let (broker, path) = started();
    let dll = Dll::load();
    let game = dll.game();
    let handle = play(&broker, &game, &path, 6_000);
    let control = broker.hid.transports.control(&path);
    control.fail_next_write(HidError::NotConnected);
    // The next report (this update) fails on the wire.
    let mut update = Effect::constant(-6_000);
    let mut same = handle;
    let _ = game.download(&mut update, &mut same, DIEP_ALLPARAMS);
    assert!(
        broker
            .hid
            .transports
            .log()
            .wait_until(WAIT, |r| r.iter().any(|r| r.outcome.is_err())),
        "the injected fault never happened"
    );
    let records = broker.records();
    let failed = records
        .iter()
        .position(|r| r.outcome.is_err())
        .expect("failure");
    // The pump's best-effort StopAll follows the failed write on the same transport.
    assert!(
        broker
            .hid
            .transports
            .log()
            .wait_until(WAIT, |r| r
                .iter()
                .skip(failed + 1)
                .any(|r| r.transport_id == records[failed].transport_id
                    && r.outcome.is_ok()
                    && is_stop_all(&r.report))),
        "no StopAll after the fault: {:02x?}",
        broker.records()
    );
    assert!(eventually(|| has_diagnostic(
        broker.host(),
        "output",
        "faulted"
    )));
    // Rescan re-attaches on a new transport.
    assert!(eventually(|| broker.hid.transports.opened().len() == 2));
    broker.wait_ready();
    assert!(broker.hid.transports.opened()[0].dropped);
    let first = broker.hid.transports.opened()[0].id;
    assert!(
        broker
            .records()
            .iter()
            .skip(failed + 1)
            .filter(|r| r.transport_id == first)
            .all(|r| is_stop_all(&r.report)),
        "only the StopAll goes to the faulted transport"
    );
    let mut effect = Effect::constant(3_000);
    let fresh = retry(|| game.create(&mut effect), Result::is_ok).expect("re-download");
    let mark = broker.writes().len();
    assert_eq!(game.start(fresh), S_OK);
    let wheel = Wheel::new(WheelModel::DrivingForceGT);
    broker.expect_writes(mark, "after the fault", |w| {
        w.contains(&wheel.constant(FirmwareSlotOperation::Start, 3_000))
    });
    assert_eq!(game.release(), 0);
    dll.unload();
    broker.finish();
}

/// Emergency Stop from the control client while a game plays: StopAll,
/// force held at zero, the game's StartEffect refused (and a new game cannot
/// connect); after a confirmed reset the game plays again.
#[test]
fn emergency_stop_from_the_control_client() {
    let _serial = serial();
    let (broker, path) = started();
    let dll = Dll::load();
    let game = dll.game();
    let handle = play(&broker, &game, &path, 6_000);
    let mut control = broker.control();
    let mark = broker.writes().len();
    control.emergency_stop().expect("emergency stop");
    expect_stopped(&broker, mark, "Emergency Stop");
    assert!(broker.overview(&mut control).emergency_stop_latched);
    let count = broker.records().len();
    assert_eq!(game.start(handle), DIERR_INPUTLOST);
    assert_eq!(game.status(handle), Ok(0));
    {
        let other = dll.game();
        assert_eq!(other.bind(&path), S_OK);
        let mut effect = Effect::constant(1_000);
        assert_eq!(other.create(&mut effect), Err(DIERR_INPUTLOST));
        assert_eq!(other.release(), 0);
    }
    assert_eq!(
        broker.records()[count..]
            .iter()
            .filter(|r| is_slot0_force(&r.report))
            .count(),
        0,
        "force while latched"
    );

    control.reset_emergency_stop().expect("confirmed reset");
    assert!(!broker.overview(&mut control).emergency_stop_latched);
    let mark = broker.writes().len();
    assert_eq!(game.start(handle), S_OK);
    let wheel = Wheel::new(WheelModel::DrivingForceGT);
    broker.expect_writes(mark, "after reset", |w| {
        w.contains(&wheel.constant(FirmwareSlotOperation::Start, 6_000))
    });
    assert_eq!(game.release(), 0);
    drop(control);
    dll.unload();
    broker.finish();
}

/// Malformed input from the game is refused (by the DLL or by the broker)
/// and never changes what the wheel does.
#[test]
fn invalid_input_is_refused_and_never_changes_output() {
    let _serial = serial();
    let (broker, path) = started();
    let dll = Dll::load();
    let game = dll.game();
    let handle = play(&broker, &game, &path, 6_000);
    let records = broker.records().len();

    // Refused by the DLL's marshaller before anything is sent.
    let mut cases: Vec<(&str, Effect, windows::core::HRESULT)> = Vec::new();
    let mut small = Effect::constant(1_000);
    small.size = 20;
    cases.push(("DIEFFECT.dwSize too small", small, DIERR_INVALIDPARAM));
    let mut wrong_cb = Effect::constant(1_000);
    wrong_cb.type_size = Some(8);
    cases.push(("cbTypeSpecificParams", wrong_cb, DIERR_INVALIDPARAM));
    let mut null_params = Effect::constant(1_000);
    null_params.null_params = true;
    cases.push(("null type-specific block", null_params, DIERR_INVALIDPARAM));
    let mut two_axes = Effect::constant(1_000);
    two_axes.axes = 2;
    cases.push(("two axes", two_axes, DIERR_INVALIDPARAM));
    cases.push((
        "magnitude 10001",
        Effect::constant(10_001),
        DIERR_INVALIDPARAM,
    ));
    cases.push((
        "gain 10001",
        Effect::constant(1_000).gain(10_001),
        DIERR_INVALIDPARAM,
    ));
    cases.push((
        "direction out of range",
        Effect::constant(1_000).direction(10_001),
        DIERR_INVALIDPARAM,
    ));
    cases.push((
        "period 0",
        Effect::periodic(ForceEffectKind::Sine, 1_000, 0, 0, 0),
        DIERR_INVALIDPARAM,
    ));
    cases.push((
        "phase 36000",
        Effect::periodic(ForceEffectKind::Sine, 1_000, 0, 36_000, 100_000),
        DIERR_INVALIDPARAM,
    ));
    cases.push((
        "4097 custom samples",
        Effect::custom(1_000, vec![0; 4_097]),
        DIERR_INVALIDPARAM,
    ));
    cases.push((
        "0 custom samples",
        Effect::custom(1_000, Vec::new()),
        DIERR_INVALIDPARAM,
    ));
    cases.push((
        "custom sample out of range",
        Effect::custom(1_000, vec![0, 10_001]),
        DIERR_INVALIDPARAM,
    ));
    let mut bad_envelope = Effect::constant(1_000).envelope(0, 1_000, 0, 1_000);
    if let Some(envelope) = bad_envelope.envelope.as_mut() {
        envelope.dwSize = 4;
    }
    cases.push(("envelope dwSize", bad_envelope, DIERR_INVALIDPARAM));
    cases.push((
        "envelope level 10001",
        Effect::constant(1_000).envelope(10_001, 1_000, 0, 1_000),
        DIERR_INVALIDPARAM,
    ));
    cases.push((
        "condition dead band -1",
        Effect::condition(ForceEffectKind::Spring, 0, 1_000, 1_000, 1_000, 1_000, -1),
        DIERR_INVALIDPARAM,
    ));
    for (name, mut effect, expected) in cases {
        let mut fresh = 0;
        assert_eq!(
            game.download(&mut effect, &mut fresh, DIEP_ALLPARAMS),
            expected,
            "{name}"
        );
        assert_eq!(fresh, 0, "{name}: a handle was written");
        let mut existing = handle;
        assert_eq!(
            game.download(&mut effect, &mut existing, DIEP_ALLPARAMS),
            expected,
            "{name} (update)"
        );
    }
    let mut constant = Effect::constant(1_000);
    let mut fresh = 0;
    assert_eq!(
        game.download(&mut constant, &mut fresh, 0x8000_0000),
        DIERR_INVALIDPARAM
    );
    let mut raw: DIEFFECT = constant.raw();
    assert_eq!(
        game.download_raw(0xDEAD, &mut fresh, &mut raw, DIEP_ALLPARAMS),
        DIERR_UNSUPPORTED
    );
    assert_eq!(
        game.download_raw(
            constant.effect_id(),
            &mut fresh,
            core::ptr::null_mut(),
            DIEP_ALLPARAMS
        ),
        E_INVALIDARG
    );
    assert_eq!(
        game.start_mode(handle, 0, 0),
        E_INVALIDARG,
        "zero iterations"
    );
    assert_eq!(
        game.start_mode(handle, 0x100, 1),
        E_INVALIDARG,
        "unknown mode bits"
    );
    assert_eq!(game.start(0), E_INVALIDARG, "handle 0");
    assert_eq!(game.command(0x40), E_INVALIDARG, "unknown command");
    assert_eq!(game.command(0x03), E_INVALIDARG, "two commands at once");
    assert_eq!(game.set_gain(10_001), E_INVALIDARG);
    assert_eq!(game.escape(), DIERR_UNSUPPORTED);

    // Refused by the broker: changing an effect's type in place, and a
    // seventeenth effect.
    let mut ramp = Effect::ramp(0, 1_000);
    let mut existing = handle;
    assert_eq!(
        game.download(&mut ramp, &mut existing, DIEP_ALLPARAMS),
        DIERR_INVALIDPARAM
    );
    let mut extra = Vec::new();
    for _ in 0..15 {
        let mut effect = Effect::constant(500);
        extra.push(game.create(&mut effect).expect("within 16 effects"));
    }
    let mut seventeenth = Effect::constant(500);
    assert_eq!(game.create(&mut seventeenth), Err(DIERR_DEVICEFULL));

    // Every broker request re-renders and re-publishes the current force, so
    // the pump may repeat the identical slot-0 report (the output stage does
    // not suppress duplicates, like the legacy pump); anything else would be
    // a change.
    let wheel = Wheel::new(WheelModel::DrivingForceGT);
    let same = wheel.constant(FirmwareSlotOperation::Update, 6_000);
    let after: Vec<_> = broker.records()[records..].to_vec();
    assert!(
        after.iter().all(|r| r.outcome.is_ok() && r.report == same),
        "invalid input changed output: {after:02x?}"
    );
    assert_eq!(game.status(handle), Ok(DIEGES_PLAYING));
    assert!(wire_force_is(
        &broker.writes(),
        wheel.constant(FirmwareSlotOperation::Start, 6_000)[3]
    ));
    assert_eq!(game.release(), 0);
    dll.unload();
    broker.finish();
}

/// After a reconnect, an effect handle from the previous broker session must
/// never address an effect created on the new one. DirectInput keeps the
/// driver's handle in each `IDirectInputEffect` and passes it back on the next
/// `Download`, so a game with two effects that re-downloads them in a
/// different order after a broker restart hands the DLL a stale handle that
/// the new session has already given to the other effect.
///
/// Expected: the stale handle is refused (`DIERR_NOTDOWNLOADED`) and the
/// other effect is untouched. Actual: the new session numbers its effects
/// from 1 again, the DLL tracks handles as plain per-session numbers
/// (`crates/logicontrol-ffb/src/pipe.rs`, `Session::owns` / `PipeBackend::owned`),
/// so the stale handle is accepted and overwrites the other effect.
#[test]
#[ignore = "defect: a stale effect handle aliases a new effect after a reconnect (logicontrol-ffb pipe.rs)"]
fn stale_handle_after_reconnect_never_addresses_a_new_effect() {
    let _serial = serial();
    let (mut broker, path) = started();
    let dll = Dll::load();
    let game = dll.game();
    assert_eq!(game.bind(&path), S_OK);
    let mut a = Effect::constant(2_000);
    let mut b = Effect::constant(-3_000);
    let handle_a = game.create(&mut a).expect("A");
    let handle_b = game.create(&mut b).expect("B");
    assert_ne!(handle_a, handle_b);

    let hid = broker.hid.clone();
    let instance = broker.instance.clone();
    let dir = broker.dir.clone();
    drop(broker.shutdown());
    let broker = Builder::new(hid).instance(instance).dir(dir).start();
    broker.wait_ready();
    assert_eq!(
        retry(|| game.set_gain(10_000), |hr| *hr == S_OK),
        S_OK,
        "reconnect"
    );

    // B is re-downloaded first and gets a fresh handle on the new session ...
    let new_b = game.create(&mut b).expect("B again");
    // ... then DirectInput re-downloads A with A's old handle.
    let mut stale = handle_a;
    let result = game.download(&mut a, &mut stale, DIEP_ALLPARAMS);
    assert_eq!(
        result, DIERR_NOTDOWNLOADED,
        "the stale handle {handle_a} of A was accepted (B now has handle {new_b})"
    );
    // B must still be B.
    let mark = broker.writes().len();
    assert_eq!(game.start(new_b), S_OK);
    let wheel = Wheel::new(WheelModel::DrivingForceGT);
    broker.expect_writes(mark, "B plays its own force", |w| {
        w.contains(&wheel.constant(FirmwareSlotOperation::Start, -3_000))
    });
    assert_eq!(game.release(), 0);
    dll.unload();
    broker.finish();
}
