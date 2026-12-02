// SPDX-License-Identifier: GPL-3.0-or-later

//! Deterministic pseudo-random drivers: the software force never leaves
//! `-10_000..=10_000`, and no sequence of valid or invalid calls panics.

mod common;

use common::*;
use logicontrol_common::{Micros, SessionId};
use logicontrol_engine::{Coordinator, EffectEngine, Mixer, RangeLockState};
use logicontrol_protocol::ipc::StartFlags;
use logicontrol_protocol::{
    ConditionKind, ConditionParameters, EffectCommon, EffectDefinition, EffectEnvelope,
    EffectParameters, EffectUpdateMask, ForceTestDirection, ProviderDeviceCommand, RuntimeSettings,
    Waveform,
};

/// xorshift64*: small, deterministic, dependency-free.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }

    fn range(&mut self, low: i64, high: i64) -> i64 {
        low + self.below((high - low + 1) as u64) as i64
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    /// Mostly valid values with occasional out-of-range and extreme ones.
    fn wild_i32(&mut self, low: i32, high: i32) -> i32 {
        match self.below(20) {
            0 => i32::MIN,
            1 => i32::MAX,
            2 => low - 1,
            3 => high + 1,
            _ => self.range(i64::from(low), i64::from(high)) as i32,
        }
    }

    fn wild_u32(&mut self) -> u32 {
        match self.below(10) {
            0 => 0,
            1 => u32::MAX,
            2 => self.next() as u32,
            _ => self.range(1, 20_000) as u32,
        }
    }
}

fn random_common(rng: &mut Rng, valid: bool) -> EffectCommon {
    let (low, high) = if valid {
        (0, 10_000)
    } else {
        (-20_000, 20_000)
    };
    EffectCommon {
        duration_us: if rng.chance(40) {
            EffectCommon::INFINITE_DURATION
        } else {
            rng.wild_u32()
        },
        start_delay_us: if rng.chance(70) { 0 } else { rng.wild_u32() },
        sample_period_us: if rng.chance(60) { 0 } else { rng.wild_u32() },
        gain: if valid {
            rng.range(low, high) as i32
        } else {
            rng.wild_i32(0, 10_000)
        },
        direction: if valid {
            rng.range(-10_000, 10_000) as i32
        } else {
            rng.wild_i32(-10_000, 10_000)
        },
        envelope: rng.chance(30).then(|| EffectEnvelope {
            attack_level: if valid {
                rng.range(0, 10_000) as i32
            } else {
                rng.wild_i32(0, 10_000)
            },
            attack_time_us: rng.wild_u32(),
            fade_level: if valid {
                rng.range(0, 10_000) as i32
            } else {
                rng.wild_i32(0, 10_000)
            },
            fade_time_us: rng.wild_u32(),
        }),
        axis: if rng.chance(95) {
            0
        } else {
            rng.below(3) as u32
        },
    }
}

fn random_definition(rng: &mut Rng, valid: bool) -> EffectDefinition {
    let common = random_common(rng, valid);
    let signed = |rng: &mut Rng| {
        if valid {
            rng.range(-10_000, 10_000) as i32
        } else {
            rng.wild_i32(-10_000, 10_000)
        }
    };
    let unsigned = |rng: &mut Rng| {
        if valid {
            rng.range(0, 10_000) as i32
        } else {
            rng.wild_i32(0, 10_000)
        }
    };
    let parameters = match rng.below(12) {
        0 => EffectParameters::Constant {
            magnitude: signed(rng),
        },
        1 => EffectParameters::Ramp {
            start: signed(rng),
            end: signed(rng),
        },
        2..=6 => EffectParameters::Periodic {
            waveform: [
                Waveform::Square,
                Waveform::Sine,
                Waveform::Triangle,
                Waveform::SawtoothUp,
                Waveform::SawtoothDown,
            ][rng.below(5) as usize],
            magnitude: unsigned(rng),
            offset: signed(rng),
            phase: rng.next() as u32,
            period_us: if valid {
                rng.range(1, 100_000) as u32
            } else {
                rng.wild_u32()
            },
        },
        7..=10 => EffectParameters::Condition(ConditionParameters {
            kind: [
                ConditionKind::Spring,
                ConditionKind::Damper,
                ConditionKind::Friction,
                ConditionKind::Inertia,
            ][rng.below(4) as usize],
            offset: signed(rng),
            positive_coefficient: signed(rng),
            negative_coefficient: signed(rng),
            positive_saturation: unsigned(rng),
            negative_saturation: unsigned(rng),
            dead_band: unsigned(rng),
        }),
        _ => {
            let count = if valid {
                rng.range(1, 64) as usize
            } else {
                rng.below(70) as usize
            };
            EffectParameters::Custom {
                samples: (0..count).map(|_| signed(rng)).collect(),
            }
        }
    };
    EffectDefinition { common, parameters }
}

fn random_settings(rng: &mut Rng, valid: bool) -> RuntimeSettings {
    let gain = |rng: &mut Rng| {
        if valid {
            rng.range(0, 10_000) as i32
        } else {
            rng.wild_i32(0, 10_000)
        }
    };
    RuntimeSettings {
        range_degrees: if valid {
            rng.range(40, 900) as i32
        } else {
            rng.wild_i32(40, 900)
        },
        master_gain: gain(rng),
        periodic_gain: gain(rng),
        spring_gain: gain(rng),
        damper_gain: gain(rng),
        friction_gain: gain(rng),
        boundary_force: gain(rng),
        idle_autocenter: gain(rng),
    }
}

fn check(snapshot: &logicontrol_engine::MixerSnapshot) {
    assert!(
        (-10_000..=10_000).contains(&snapshot.software_force),
        "software force {} out of range",
        snapshot.software_force
    );
    assert!(snapshot.condition_slot_mask < 0b1000);
}

#[test]
fn engine_software_force_stays_in_range_for_random_valid_effects() {
    for seed in 1..=200u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut engine = EffectEngine::new();
        engine
            .set_runtime_settings(random_settings(&mut rng, true))
            .unwrap();
        engine.set_game_gain(rng.range(0, 10_000) as i32).unwrap();
        let count = rng.range(1, 16);
        for _ in 0..count {
            let handle = engine
                .upsert(0, random_definition(&mut rng, true))
                .expect("valid definition");
            let _ = engine.start(us(0), handle, rng.range(1, 4) as u32, StartFlags::RESTART);
        }
        let mut now = 0i64;
        for _ in 0..200 {
            now += rng.range(0, 5_000);
            if rng.chance(5) {
                let _ = engine.observe_steering_position(rng.range(0, 16_383) as i32);
            }
            check(&engine.render(us(now)));
            while engine.pop_condition_change().is_some() {}
        }
    }
}

#[test]
fn random_engine_calls_never_panic() {
    for seed in 1..=100u64 {
        let mut rng = Rng(seed ^ 0xDEAD_BEEF_CAFE_F00D);
        let mut engine = EffectEngine::new();
        let mut handles: Vec<u32> = vec![0, 1, u32::MAX];
        let mut now: i64 = 0;
        for _ in 0..1_000 {
            now = match rng.below(50) {
                0 => i64::MAX - rng.range(0, 1_000_000),
                1 => i64::MIN + rng.range(0, 1_000_000),
                2 => 0,
                _ => now.wrapping_add(rng.range(-1_000, 20_000)),
            };
            let at = Micros(now);
            let handle = handles[rng.below(handles.len() as u64) as usize];
            match rng.below(16) {
                0 | 1 => {
                    let valid = rng.chance(80);
                    let definition = random_definition(&mut rng, valid);
                    let upserted = if rng.chance(10) {
                        engine.validate(&definition).map(|()| handle)
                    } else {
                        engine.upsert(handle, definition)
                    };
                    if let Ok(new) = upserted
                        && new != 0
                    {
                        handles.push(new);
                    }
                }
                2 | 3 => {
                    let iterations = rng.wild_u32();
                    let flags = start_flags(rng.chance(10), rng.chance(70));
                    let _ = engine.start(at, handle, iterations, flags);
                }
                4 => {
                    let _ = engine.stop(handle);
                }
                5 => {
                    let _ = engine.destroy(handle);
                }
                6 => engine.stop_all(),
                7 => engine.reset(),
                8 => engine.pause(at),
                9 => {
                    engine.continue_playback(at);
                }
                10 => {
                    engine.set_actuators_enabled(rng.chance(50));
                }
                11 => {
                    let _ = engine.set_game_gain(rng.wild_i32(0, 10_000));
                }
                12 => {
                    let valid = rng.chance(70);
                    let _ = engine.set_runtime_settings(random_settings(&mut rng, valid));
                }
                13 => {
                    let _ = engine.observe_steering_position(rng.wild_i32(0, 16_383));
                }
                _ => {
                    check(&engine.render(at));
                    if rng.chance(80) {
                        while engine.pop_condition_change().is_some() {}
                    }
                    let _ = engine.take_stop_all_barrier();
                }
            }
            assert!(engine.downloaded_effect_count() <= 16);
        }
    }
}

#[test]
fn random_coordinator_calls_never_panic_and_force_stays_in_range() {
    for seed in 1..=60u64 {
        let mut rng = Rng(seed.wrapping_mul(0xA24B_AED4_963E_E407) | 1);
        let mut coordinator = Coordinator::default();
        coordinator.set_device_ready(true);
        // Two sessions that are never opened (0 used to be the first; it is
        // no longer representable, so the never-issued u64::MAX stands in).
        let mut sessions: Vec<SessionId> = vec![
            SessionId::new(u64::MAX).unwrap(),
            SessionId::new(999).unwrap(),
        ];
        let mut handles: Vec<u32> = vec![0, 1, 2, 77];
        let mut now: i64 = 0;
        let mut events = Vec::new();
        for _ in 0..1_500 {
            now = match rng.below(80) {
                0 => i64::MAX - rng.range(0, 1_000_000),
                1 => 0,
                _ => now.wrapping_add(rng.range(0, 60_000)),
            };
            let at = Micros(now);
            let session = sessions[rng.below(sessions.len() as u64) as usize];
            let handle = handles[rng.below(handles.len() as u64) as usize];
            match rng.below(30) {
                0 | 1 => {
                    let path = rng.chance(50).then_some("C:\\Games\\x.exe");
                    if let Ok(id) = coordinator.open_session(at, path) {
                        sessions.push(id);
                    }
                }
                2 => {
                    let _ = coordinator.close_session(at, session);
                }
                3 | 4 => {
                    let _ = coordinator.heartbeat(at, session);
                }
                5..=7 => {
                    let mask = if rng.chance(60) {
                        EffectUpdateMask::ALL
                    } else {
                        EffectUpdateMask::from_bits(rng.below(256) as u16)
                            .unwrap_or(EffectUpdateMask::ALL)
                    };
                    let valid = rng.chance(80);
                    let definition = random_definition(&mut rng, valid);
                    let upserted = if rng.chance(10) {
                        coordinator
                            .validate_effect(at, session, handle, mask, &definition)
                            .map(|()| handle)
                    } else {
                        coordinator.upsert_effect(at, session, handle, mask, &definition)
                    };
                    if let Ok(new) = upserted
                        && new != 0
                    {
                        handles.push(new);
                    }
                }
                8 | 9 => {
                    let iterations = rng.wild_u32();
                    let flags = start_flags(rng.chance(10), rng.chance(70));
                    let _ = coordinator.start_effect(at, session, handle, iterations, flags);
                }
                10 => {
                    let _ = coordinator.stop_effect(at, session, handle);
                }
                11 => {
                    let _ = coordinator.destroy_effect(at, session, handle);
                }
                12 => {
                    let _ = coordinator.effect_status(session, handle);
                    let _ = coordinator.device_state(session);
                    let _ = coordinator.global_status();
                }
                13 => {
                    let _ = coordinator.set_gain(at, session, rng.wild_i32(0, 10_000));
                }
                14 => {
                    if let Ok(command) = ProviderDeviceCommand::try_from(rng.below(6) as u8) {
                        let _ = coordinator.device_command(at, session, command);
                    }
                }
                15 => {
                    let valid = rng.chance(70);
                    let _ = coordinator.set_runtime_settings(random_settings(&mut rng, valid));
                }
                16 => {
                    let _ = coordinator.observe_steering_position(at, rng.wild_i32(0, 16_383));
                }
                17 => {
                    let direction = [
                        ForceTestDirection::Left,
                        ForceTestDirection::Stop,
                        ForceTestDirection::Right,
                    ][rng.below(3) as usize];
                    // Control session 0 is unrepresentable (it used to be
                    // refused without side effects), so it is skipped.
                    if let Some(control) = SessionId::new(rng.below(3)) {
                        let _ = coordinator.set_force_test(at, control, direction);
                    }
                }
                18 => match rng.below(6) {
                    0 => coordinator.emergency_stop(),
                    1 | 2 => coordinator.reset_emergency_stop(),
                    3 => coordinator.device_removed(),
                    4 => coordinator.set_device_ready(rng.chance(70)),
                    _ => {
                        if let Some(control) = SessionId::new(rng.below(3)) {
                            coordinator.release_control_session(control);
                        }
                    }
                },
                19 => Mixer::stop_all(&mut coordinator),
                20 | 21 => {
                    // Device commands from a session that does not own the
                    // wheel: never a firmware StopAll barrier.
                    let owner = coordinator.owner_session();
                    if owner != Some(session) {
                        // Consume any earlier request first.
                        let _ = coordinator.take_stop_all_barrier();

                        let command = [
                            ProviderDeviceCommand::Pause,
                            ProviderDeviceCommand::Continue,
                            ProviderDeviceCommand::ActuatorsOn,
                            ProviderDeviceCommand::ActuatorsOff,
                            ProviderDeviceCommand::StopAll,
                            ProviderDeviceCommand::Reset,
                        ][rng.below(6) as usize];
                        let _ = coordinator.device_command(at, session, command);
                        assert!(!coordinator.take_stop_all_barrier(), "{command:?}");
                        assert_eq!(coordinator.owner_session(), owner);
                    } else if let Ok(command) = ProviderDeviceCommand::try_from(rng.below(4) as u8)
                    {
                        // Pause / Continue / actuators from the owner.
                        let _ = coordinator.device_command(at, session, command);
                    }
                }
                22 => match rng.below(4) {
                    0 => coordinator.set_range_lock_enabled(rng.chance(70)),
                    1 => coordinator.clear_steering_position(),
                    _ => Mixer::observe_steering_position(
                        &mut coordinator,
                        at,
                        rng.wild_i32(0, 16_383),
                    ),
                },
                _ => {
                    let owner = coordinator.owner_session();
                    let snapshot = coordinator.render(at);
                    check(&snapshot);
                    let _ = coordinator.take_stop_all_barrier();
                    if coordinator.is_output_inhibited() {
                        assert_eq!(snapshot.software_force, 0);
                    }
                    if let Some(engine) = owner
                        .filter(|owner| coordinator.owner_session() == Some(*owner))
                        .and_then(|owner| coordinator.session_engine(owner))
                    {
                        if !engine.actuators_enabled() {
                            assert_eq!(snapshot.software_force, 0, "actuators off");
                        }
                        if engine.is_paused()
                            && coordinator.range_lock_state() == RangeLockState::Released
                        {
                            assert_eq!(snapshot.software_force, 0, "paused");
                        }
                    }
                    if !coordinator.is_range_lock_enabled() {
                        assert_eq!(coordinator.range_lock_state(), RangeLockState::Released);
                    }
                    if rng.chance(85) {
                        while coordinator.pop_condition_change().is_some() {}
                    }
                    coordinator.drain_events(&mut events);
                    events.clear();
                }
            }
            assert!(coordinator.session_count() <= 32);
        }
    }
}
