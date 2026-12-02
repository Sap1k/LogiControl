// SPDX-License-Identifier: GPL-3.0-or-later

//! Scenario 3: every effect type and every playback control through the whole
//! chain (game -> provider DLL -> pipe -> broker -> engine -> output pump ->
//! fake wheel), on a Driving Force GT.
//!
//! Broker time is a manual clock, so sampled values are exact: after moving
//! broker time to `t`, the test waits until the last slot-0 report on the
//! wire carries the force a mirror coordinator computes for `t` from the
//! same effect definitions (marshalled from the same `DIEFFECT`s by the
//! provider's own marshaller). The game keeps its session alive the way a
//! real game does, with a call at least every 50 ms of broker time (the DLL's
//! own heartbeat thread runs on real time, which does not move broker time).

mod common;

use common::*;
use logicontrol_common::Micros;
use logicontrol_hid::testing::{FakeEnumerator, FakeHid, devices};
use logicontrol_protocol::{
    FirmwareSlotOperation, ForceEffectKind, ProviderDeviceCommand, WheelModel,
};
use windows::Win32::Devices::HumanInterfaceDevice::{
    DIEP_GAIN, DIEP_START, DIEP_TYPESPECIFICPARAMS, DIES_SOLO, DIGFFS_ACTUATORSOFF,
    DIGFFS_ACTUATORSON, DIGFFS_PAUSED, DISFFC_CONTINUE, DISFFC_PAUSE, DISFFC_RESET,
    DISFFC_SETACTUATORSOFF, DISFFC_SETACTUATORSON, DISFFC_STOPALL,
};

/// The largest broker-time step between two game calls.
const KEEPALIVE: Micros = Micros::from_millis(50);

struct Rig<'d> {
    broker: TestBroker,
    wheel: Wheel,
    game: Game<'d>,
    mirror: Mirror,
}

fn rig(dll: &Dll) -> Rig<'_> {
    let device = devices::native(WheelModel::DrivingForceGT, "e2e-effects");
    let hid = FakeHid {
        enumerator: FakeEnumerator::with_devices(vec![device.clone()]),
        ..FakeHid::new()
    };
    let broker = Builder::new(hid).start_for_dll();
    broker.wait_ready();
    let game = dll.game();
    assert_eq!(game.bind(&device.path), S_OK);
    let mirror = Mirror::new(broker.now());
    Rig {
        broker,
        wheel: Wheel::new(WheelModel::DrivingForceGT),
        game,
        mirror,
    }
}

impl Rig<'_> {
    fn now(&self) -> Micros {
        self.broker.now()
    }

    fn create(&mut self, effect: &mut Effect) -> u32 {
        let handle = self.game.create(effect).expect("download");
        let now = self.now();
        self.mirror.upsert(now, handle, &effect.definition());
        handle
    }

    /// Re-downloads `effect` into `handle` with `flags` (partial update).
    fn update(&mut self, effect: &mut Effect, handle: u32, flags: u32, full: &mut Effect) {
        let mut same = handle;
        assert_eq!(self.game.download(effect, &mut same, flags), S_OK);
        assert_eq!(same, handle);
        let now = self.now();
        self.mirror.upsert(now, handle, &full.definition());
    }

    fn start(&mut self, handle: u32) {
        self.start_with(handle, 0, 1);
    }

    fn start_with(&mut self, handle: u32, mode: u32, iterations: u32) {
        assert_eq!(self.game.start_mode(handle, mode, iterations), S_OK);
        let now = self.now();
        self.mirror
            .start(now, handle, iterations, mode & DIES_SOLO != 0);
    }

    fn command(&mut self, disffc: u32, command: ProviderDeviceCommand) {
        assert_eq!(self.game.command(disffc), S_OK);
        let now = self.now();
        self.mirror.command(now, command);
    }

    /// Moves broker time forward by `span`, with a game call (which renews
    /// the session's lease) at least every [`KEEPALIVE`].
    fn step(&mut self, span: Micros) {
        let target = self.now().saturating_add(span);
        while self.now() < target {
            let next = Micros(self.now().0.saturating_add(KEEPALIVE.0).min(target.0));
            self.broker.advance(Micros(next.0 - self.now().0));
            assert!(self.game.state().is_ok(), "keep-alive call failed");
            let _ = self.mirror.force(next);
        }
    }

    /// Waits until the force on the wire is the mirror's force at the current
    /// broker time; returns it.
    fn expect_force(&mut self, what: &str) -> i32 {
        let now = self.now();
        // A game call at `now` makes the broker render and publish at `now`.
        assert!(self.game.state().is_ok());
        let force = self.mirror.force(now);
        let expected = self.wheel.constant(FirmwareSlotOperation::Update, force)[3];
        let ok = self.broker.wait_writes(|w| wire_force_is(w, expected));
        assert!(
            ok,
            "{what}: expected slot-0 force {force} (byte {expected:#04x}) at {now:?}; slot-0 reports: {:02x?}",
            slot0_forces(&self.broker.writes())
        );
        force
    }

    /// Waits until the mirror's queued condition changes appear, in order,
    /// in the writes since `mark`; returns those reports.
    fn expect_conditions(&mut self, mark: usize, what: &str) -> Vec<Vec<u8>> {
        let reports: Vec<Vec<u8>> = self
            .mirror
            .conditions()
            .iter()
            .map(|change| self.wheel.condition(change))
            .collect();
        assert!(
            !reports.is_empty(),
            "{what}: the mirror queued no condition change"
        );
        self.broker.expect_writes(mark, what, |w| {
            contains_run(w, &reports) || is_subsequence(w, &reports)
        });
        reports
    }

    fn finish(self) {
        assert_eq!(self.game.release(), 0);
        self.broker.finish();
    }
}

/// Whether `needle` appears in `haystack` in order (not necessarily adjacent).
fn is_subsequence(haystack: &[Vec<u8>], needle: &[Vec<u8>]) -> bool {
    let mut rest = needle.iter();
    let mut next = rest.next();
    for item in haystack {
        if next == Some(item) {
            next = rest.next();
        }
    }
    next.is_none()
}

#[test]
fn constant_force_effect_gain_and_direction() {
    let _serial = serial();
    let dll = Dll::load();
    let mut rig = rig(&dll);
    let mut effect = Effect::constant(8_000).gain(5_000).direction(-1);
    let handle = rig.create(&mut effect);
    rig.start(handle);
    assert_eq!(rig.expect_force("constant"), -4_000);
    // Effect gain change (DIEP_GAIN only).
    let mut full = Effect::constant(8_000).gain(2_500).direction(-1);
    let mut gain_only = full.clone();
    rig.update(&mut gain_only, handle, DIEP_GAIN, &mut full);
    assert_eq!(rig.expect_force("effect gain"), -2_000);
    // Device gain (SetGain) multiplies in.
    assert_eq!(rig.game.set_gain(5_000), S_OK);
    let now = rig.now();
    rig.mirror.set_gain(now, 5_000);
    assert_eq!(rig.expect_force("device gain"), -1_000);
    assert_eq!(rig.game.set_gain(10_001), E_INVALIDARG);
    rig.finish();
    dll.unload();
}

#[test]
fn ramp_force_samples_and_completion() {
    let _serial = serial();
    let dll = Dll::load();
    let mut rig = rig(&dll);
    let mut effect = Effect::ramp(-6_000, 6_000).duration(1_000_000);
    let handle = rig.create(&mut effect);
    rig.start(handle);
    let mut seen = vec![rig.expect_force("ramp t=0")];
    for _ in 0..3 {
        rig.step(Micros::from_millis(250));
        seen.push(rig.expect_force("ramp"));
    }
    assert!(
        seen.windows(2).all(|w| w[0] < w[1]),
        "ramp is not rising: {seen:?}"
    );
    assert!(seen[0] <= -5_900 && seen[3] >= 2_900, "{seen:?}");
    // The effect ends by itself after its duration: slot 0 stops.
    let mark = rig.broker.writes().len();
    rig.step(Micros::from_millis(260));
    rig.broker.expect_writes(mark, "ramp completion", |w| {
        w.contains(&rig.wheel.slot0_stop())
    });
    assert_eq!(rig.game.status(handle), Ok(0));
    rig.finish();
    dll.unload();
}

fn periodic(kind: ForceEffectKind) {
    let _serial = serial();
    let dll = Dll::load();
    let mut rig = rig(&dll);
    let mut effect = Effect::periodic(kind, 6_000, 0, 0, 100_000);
    let handle = rig.create(&mut effect);
    rig.start(handle);
    let mut samples = vec![rig.expect_force("t=0")];
    for step_ms in [10, 15, 15, 10, 25, 15, 10, 100] {
        rig.step(Micros::from_millis(step_ms));
        samples.push(rig.expect_force(&format!("{kind:?}")));
    }
    // Bounded by the magnitude, and not constant.
    assert!(samples.iter().all(|f| f.abs() <= 6_000), "{samples:?}");
    assert!(samples.iter().any(|f| *f != samples[0]), "{samples:?}");
    match kind {
        // Quarter period of a sine is its peak.
        ForceEffectKind::Sine => assert!((samples[2] - 6_000).abs() <= 60, "{samples:?}"),
        // A square is +magnitude for the first half, -magnitude after.
        ForceEffectKind::Square => {
            assert_eq!(samples[1], 6_000, "{samples:?}");
            assert_eq!(samples[5], -6_000, "{samples:?}");
        }
        _ => {}
    }
    assert_eq!(rig.game.stop(handle), S_OK);
    rig.finish();
    dll.unload();
}

#[test]
fn periodic_square() {
    periodic(ForceEffectKind::Square);
}

#[test]
fn periodic_sine() {
    periodic(ForceEffectKind::Sine);
}

#[test]
fn periodic_triangle() {
    periodic(ForceEffectKind::Triangle);
}

#[test]
fn periodic_sawtooth_up() {
    periodic(ForceEffectKind::SawtoothUp);
}

#[test]
fn periodic_sawtooth_down() {
    periodic(ForceEffectKind::SawtoothDown);
}

#[test]
fn custom_force_steps_through_its_samples() {
    let _serial = serial();
    let dll = Dll::load();
    let mut rig = rig(&dll);
    let mut effect = Effect::custom(10_000, vec![2_000, -2_000, 4_000, 0, -7_000]);
    let handle = rig.create(&mut effect);
    rig.start(handle);
    let mut samples = vec![rig.expect_force("custom 0")];
    for _ in 0..4 {
        rig.step(Micros::from_millis(10));
        samples.push(rig.expect_force("custom"));
    }
    assert_eq!(samples, [2_000, -2_000, 4_000, 0, -7_000]);
    rig.finish();
    dll.unload();
}

/// Each condition alone in firmware slot 1 (golden bytes), then three at
/// once in slots 1 to 3, a fourth refused, and all stopped.
#[test]
fn conditions_use_firmware_slots_with_the_encoder_bytes() {
    let _serial = serial();
    let dll = Dll::load();
    let mut rig = rig(&dll);
    let kinds = [
        (ForceEffectKind::Spring, "spring"),
        (ForceEffectKind::Damper, "damper"),
        (ForceEffectKind::Friction, "friction"),
        (ForceEffectKind::Inertia, "inertia"),
    ];
    for (kind, name) in kinds {
        let mut effect = Effect::condition(kind, 0, 1_500, 1_500, 10_000, 10_000, 0);
        let handle = rig.create(&mut effect);
        let mark = rig.broker.writes().len();
        rig.start(handle);
        let reports = rig.expect_conditions(mark, name);
        let start = reports.last().expect("a start report");
        assert_eq!(
            hex(start),
            golden_report(&format!("{name}_o0_d0_n1500_p1500_sn10000_sp10000")),
            "{name} start in slot 1"
        );
        let mark = rig.broker.writes().len();
        assert_eq!(rig.game.destroy(handle), S_OK);
        let now = rig.now();
        rig.mirror.stop(now, handle);
        let stop = rig.expect_conditions(mark, "condition stop");
        assert!(
            stop.contains(
                &rig.wheel.report(
                    rig.wheel
                        .protocol
                        .slot_stop(logicontrol_protocol::FirmwareSlot::new(1).expect("slot"))
                )
            )
        );
    }

    // Three at once: slots 1, 2, 3; a fourth does not fit.
    let mut handles = Vec::new();
    for (index, (kind, _)) in kinds.iter().take(3).enumerate() {
        let coefficient = 2_000 + 1_000 * index as i32;
        let mut effect = Effect::condition(*kind, 0, coefficient, coefficient, 8_000, 8_000, 0);
        let handle = rig.create(&mut effect);
        let mark = rig.broker.writes().len();
        rig.start(handle);
        let reports = rig.expect_conditions(mark, "simultaneous condition");
        let slot_byte = 0x10u8 << (index + 1) | 0x01;
        assert_eq!(reports.last().expect("start")[1], slot_byte);
        handles.push(handle);
    }
    let mut fourth = Effect::condition(ForceEffectKind::Inertia, 0, 1_000, 1_000, 5_000, 5_000, 0);
    let extra = rig.game.create(&mut fourth).expect("download");
    let mark = rig.broker.records().len();
    assert_eq!(rig.game.start(extra), DIERR_DEVICEFULL);
    assert_eq!(
        rig.broker.records().len(),
        mark,
        "a refused start writes nothing"
    );
    let mark = rig.broker.writes().len();
    rig.command(DISFFC_STOPALL, ProviderDeviceCommand::StopAll);
    rig.broker
        .expect_writes(mark, "StopAll", |w| stop_all_after(w, 0).is_some());
    for handle in handles {
        assert_eq!(rig.game.status(handle), Ok(0));
    }
    rig.finish();
    dll.unload();
}

#[test]
fn envelope_shapes_attack_and_fade() {
    let _serial = serial();
    let dll = Dll::load();
    let mut rig = rig(&dll);
    let mut effect = Effect::constant(8_000)
        .duration(1_000_000)
        .envelope(0, 200_000, 2_000, 200_000);
    let handle = rig.create(&mut effect);
    rig.start(handle);
    let mut samples = Vec::new();
    for step_ms in [50, 50, 100, 300, 200, 150, 100] {
        rig.step(Micros::from_millis(step_ms));
        samples.push(rig.expect_force("envelope"));
    }
    // Attack rises to the sustain level, fade falls towards the fade level.
    assert!(
        samples[0] < samples[1] && samples[1] < samples[2],
        "{samples:?}"
    );
    assert_eq!(samples[3], 8_000, "{samples:?}");
    assert!(
        samples[5] < samples[4] && samples[6] < samples[5],
        "{samples:?}"
    );
    let _ = handle;
    rig.finish();
    dll.unload();
}

#[test]
fn start_delay_then_play() {
    let _serial = serial();
    let dll = Dll::load();
    let mut rig = rig(&dll);
    let mut effect = Effect::constant(5_000).start_delay(200_000);
    let handle = rig.create(&mut effect);
    let mark = rig.broker.writes().len();
    rig.start(handle);
    // Delayed counts as playing for DirectInput.
    assert_eq!(rig.game.status(handle), Ok(DIEGES_PLAYING));
    rig.step(Micros::from_millis(150));
    assert_eq!(rig.expect_force("delayed"), 0);
    assert!(
        slot0_forces(&rig.broker.writes()[mark..]).is_empty(),
        "force before the start delay elapsed"
    );
    rig.step(Micros::from_millis(60));
    assert_eq!(rig.expect_force("after delay"), 5_000);
    let first = slot0_forces(&rig.broker.writes()[mark..]);
    assert_eq!(
        first[0],
        rig.wheel.constant(FirmwareSlotOperation::Start, 5_000)
    );
    rig.finish();
    dll.unload();
}

#[test]
fn finite_duration_and_iterations_end_by_themselves() {
    let _serial = serial();
    let dll = Dll::load();
    let mut rig = rig(&dll);
    // One iteration of 300 ms.
    let mut once = Effect::constant(5_000).duration(300_000);
    let handle = rig.create(&mut once);
    rig.start(handle);
    assert_eq!(rig.expect_force("playing"), 5_000);
    rig.step(Micros::from_millis(250));
    assert_eq!(rig.game.status(handle), Ok(DIEGES_PLAYING));
    let mark = rig.broker.writes().len();
    rig.step(Micros::from_millis(60));
    rig.broker
        .expect_writes(mark, "completion", |w| w.contains(&rig.wheel.slot0_stop()));
    assert_eq!(rig.game.status(handle), Ok(0));

    // Three iterations of a 200 ms ramp: the shape repeats, then it ends.
    let mut ramp = Effect::ramp(-5_000, 5_000).duration(200_000);
    let handle = rig.create(&mut ramp);
    rig.start_with(handle, 0, 3);
    rig.step(Micros::from_millis(50));
    let first = rig.expect_force("iteration 1");
    rig.step(Micros::from_millis(200));
    let second = rig.expect_force("iteration 2");
    rig.step(Micros::from_millis(200));
    let third = rig.expect_force("iteration 3");
    assert_eq!(
        (first, second),
        (second, third),
        "iterations repeat the shape"
    );
    assert_eq!(rig.game.status(handle), Ok(DIEGES_PLAYING));
    let mark = rig.broker.writes().len();
    rig.step(Micros::from_millis(160));
    rig.broker.expect_writes(mark, "iterations done", |w| {
        w.contains(&rig.wheel.slot0_stop())
    });
    assert_eq!(rig.game.status(handle), Ok(0));
    // DIEP_START downloads and starts in one call.
    let mut again = Effect::constant(3_000);
    let mut fresh = 0;
    assert_eq!(
        rig.game.download(
            &mut again,
            &mut fresh,
            windows::Win32::Devices::HumanInterfaceDevice::DIEP_ALLPARAMS | DIEP_START
        ),
        S_OK
    );
    let now = rig.now();
    rig.mirror.upsert(now, fresh, &again.definition());
    rig.mirror.start(now, fresh, 1, false);
    assert_eq!(rig.expect_force("download and start"), 3_000);
    rig.finish();
    dll.unload();
}

#[test]
fn pause_continue_actuators_stop_all_and_reset() {
    let _serial = serial();
    let dll = Dll::load();
    let mut rig = rig(&dll);
    let mut sine = Effect::periodic(ForceEffectKind::Sine, 6_000, 0, 0, 200_000);
    let handle = rig.create(&mut sine);
    rig.start(handle);
    rig.step(Micros::from_millis(30));
    let before = rig.expect_force("before pause");
    assert_ne!(before, 0);

    // Pause: force 0, state paused, effect time frozen.
    rig.command(DISFFC_PAUSE, ProviderDeviceCommand::Pause);
    assert_eq!(rig.expect_force("paused"), 0);
    assert_ne!(rig.game.state().expect("state").dwState & DIGFFS_PAUSED, 0);
    rig.step(Micros::from_millis(70));
    assert_eq!(rig.expect_force("still paused"), 0);
    // Continue: resumes where it stopped.
    rig.command(DISFFC_CONTINUE, ProviderDeviceCommand::Continue);
    assert_eq!(rig.expect_force("continued"), before);
    assert_eq!(rig.game.state().expect("state").dwState & DIGFFS_PAUSED, 0);

    // Actuators off: no force at all; on: force back.
    rig.command(DISFFC_SETACTUATORSOFF, ProviderDeviceCommand::ActuatorsOff);
    assert_eq!(rig.expect_force("actuators off"), 0);
    assert_ne!(
        rig.game.state().expect("state").dwState & DIGFFS_ACTUATORSOFF,
        0
    );
    rig.command(DISFFC_SETACTUATORSON, ProviderDeviceCommand::ActuatorsOn);
    assert_eq!(rig.expect_force("actuators on"), before);
    assert_ne!(
        rig.game.state().expect("state").dwState & DIGFFS_ACTUATORSON,
        0
    );

    // StopAll: firmware StopAll, effects stopped but still downloaded.
    let mark = rig.broker.writes().len();
    rig.command(DISFFC_STOPALL, ProviderDeviceCommand::StopAll);
    rig.broker
        .expect_writes(mark, "StopAll", |w| stop_all_after(w, 0).is_some());
    assert_eq!(rig.game.status(handle), Ok(0));
    rig.start(handle);
    rig.step(Micros::from_millis(30));
    assert_eq!(rig.expect_force("restart after StopAll"), before);
    let writes = rig.broker.writes();
    let stop_all = stop_all_after(&writes, mark).expect("StopAll");
    let first = slot0_forces(&writes[stop_all..]);
    assert_eq!(
        first[0][1], 0x11,
        "slot 0 restarts with Start after StopAll"
    );

    // Reset: firmware StopAll and every effect destroyed.
    let mark = rig.broker.writes().len();
    rig.command(DISFFC_RESET, ProviderDeviceCommand::Reset);
    rig.broker
        .expect_writes(mark, "Reset", |w| stop_all_after(w, 0).is_some());
    assert_eq!(rig.game.status(handle), Err(DIERR_NOTDOWNLOADED));
    assert_eq!(rig.game.start(handle), DIERR_NOTDOWNLOADED);
    rig.finish();
    dll.unload();
}

/// A solo start stops the game's other effects first.
#[test]
fn solo_start_replaces_other_effects() {
    let _serial = serial();
    let dll = Dll::load();
    let mut rig = rig(&dll);
    let mut a = Effect::constant(3_000);
    let mut b = Effect::constant(2_000);
    let first = rig.create(&mut a);
    let second = rig.create(&mut b);
    rig.start(first);
    rig.start(second);
    assert_eq!(rig.expect_force("mixed"), 5_000);
    rig.start_with(first, DIES_SOLO, 1);
    assert_eq!(rig.expect_force("solo"), 3_000);
    assert_eq!(rig.game.status(second), Ok(0));
    let mut update = Effect::constant(-3_000);
    let mut full = update.clone();
    rig.update(&mut update, first, DIEP_TYPESPECIFICPARAMS, &mut full);
    assert_eq!(rig.expect_force("updated"), -3_000);
    rig.finish();
    dll.unload();
}
