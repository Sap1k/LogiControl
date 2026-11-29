// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared helpers: a scripted mixer, effect builders, fake wheels and runtimes on fake time.

#![allow(dead_code)]

use logicontrol_common::{Clock, ManualClock, Micros, SessionId};
use logicontrol_engine::{
    ConditionSlotChange, Coordinator, CoordinatorEvent, Mixer, MixerSnapshot,
};
use logicontrol_hid::HidDeviceInfo;
use logicontrol_hid::testing::{
    FakeTransportControl, FakeTransportFactory, OutputLog, OutputPath, devices,
};
use logicontrol_protocol::catalog::definition;
use logicontrol_protocol::{
    ClassicWheelProtocol, EffectCommon, EffectDefinition, EffectParameters, EffectUpdateMask,
    LogitechCommand, RuntimeSettings, WheelModel,
};
use logicontrol_runtime::{
    HidOutputPump, ManualTimer, ManualTimerControl, PumpOptions, RuntimeCore, RuntimeHandle,
    RuntimeOptions,
};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// Generous real-time bound for waits that normally finish in microseconds.
pub const LONG: Duration = Duration::from_secs(10);
pub const START: Micros = Micros(1_000_000);

pub fn protocol(model: WheelModel) -> ClassicWheelProtocol {
    ClassicWheelProtocol::new(definition(model)).expect("built-in protocol")
}

pub fn dfgt() -> ClassicWheelProtocol {
    protocol(WheelModel::DrivingForceGT)
}

pub fn dfp() -> ClassicWheelProtocol {
    protocol(WheelModel::DrivingForcePro)
}

pub fn cmd(bytes: [u8; 7]) -> LogitechCommand {
    LogitechCommand(bytes)
}

// ------------------------------------------------------------ scripted mixer

#[derive(Debug)]
pub struct ScriptState {
    pub force: i32,
    pub active_count: u32,
    pub has_active: bool,
    pub inhibited: bool,
    pub settings: RuntimeSettings,
    pub changes: VecDeque<ConditionSlotChange>,
    pub stop_all_pending: bool,
    pub stop_all_calls: u32,
    pub renders: u64,
    pub panic_on_render: Option<u64>,
    pub events: Vec<CoordinatorEvent>,
    /// Advances this clock by the span inside every render (simulated computation time).
    pub render_cost: Option<(ManualClock, Micros)>,
}

impl Default for ScriptState {
    fn default() -> Self {
        Self {
            force: 0,
            active_count: 0,
            has_active: false,
            inhibited: false,
            settings: RuntimeSettings::DEFAULT,
            changes: VecDeque::new(),
            stop_all_pending: false,
            stop_all_calls: 0,
            renders: 0,
            panic_on_render: None,
            events: Vec::new(),
            render_cost: None,
        }
    }
}

/// The test's handle onto a [`ScriptedMixer`].
#[derive(Clone, Debug, Default)]
pub struct Script(Arc<Mutex<ScriptState>>);

impl Script {
    pub fn lock(&self) -> MutexGuard<'_, ScriptState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn mixer(&self) -> ScriptedMixer {
        ScriptedMixer(self.clone())
    }

    /// One active software effect producing `force`.
    pub fn play(&self, force: i32) {
        let mut state = self.lock();
        state.force = force;
        state.active_count = 1;
        state.has_active = true;
    }

    pub fn stop_all_calls(&self) -> u32 {
        self.lock().stop_all_calls
    }
}

pub struct ScriptedMixer(pub Script);

impl Mixer for ScriptedMixer {
    fn render(&mut self, now: Micros) -> MixerSnapshot {
        let (panic, snapshot) = {
            let mut state = self.0.lock();
            state.renders += 1;
            if let Some((clock, cost)) = &state.render_cost {
                clock.advance(*cost);
            }
            (
                state.panic_on_render == Some(state.renders),
                MixerSnapshot {
                    timestamp: now,
                    software_force: state.force,
                    active_effect_count: state.active_count,
                    ..MixerSnapshot::default()
                },
            )
        };
        if panic {
            panic!("scripted mixer panic");
        }
        snapshot
    }

    fn pop_condition_change(&mut self) -> Option<ConditionSlotChange> {
        self.0.lock().changes.pop_front()
    }

    fn take_stop_all_barrier(&mut self) -> bool {
        std::mem::take(&mut self.0.lock().stop_all_pending)
    }

    fn stop_all(&mut self, _now: Micros) {
        let mut state = self.0.lock();
        state.stop_all_calls += 1;
        state.force = 0;
        state.active_count = 0;
        state.has_active = false;
        state.stop_all_pending = true;
    }

    fn runtime_settings(&self) -> RuntimeSettings {
        self.0.lock().settings
    }

    fn is_output_inhibited(&self) -> bool {
        self.0.lock().inhibited
    }

    fn has_active_effects(&self) -> bool {
        self.0.lock().has_active
    }

    fn drain_events(&mut self, out: &mut Vec<CoordinatorEvent>) {
        out.append(&mut self.0.lock().events);
    }
}

// ------------------------------------------------------------ effects

pub fn common(duration_us: u32) -> EffectCommon {
    EffectCommon {
        duration_us,
        start_delay_us: 0,
        sample_period_us: 0,
        gain: 10_000,
        direction: 10_000,
        envelope: None,
        axis: 0,
    }
}

pub fn constant(magnitude: i32) -> EffectDefinition {
    EffectDefinition {
        common: common(EffectCommon::INFINITE_DURATION),
        parameters: EffectParameters::Constant { magnitude },
    }
}

/// Opens a session and downloads (but does not start) an infinite constant force.
pub fn download_constant(
    coordinator: &mut Coordinator,
    now: Micros,
    magnitude: i32,
) -> (SessionId, u32) {
    let session = coordinator
        .open_session(now, Some("C:\\game.exe"))
        .expect("open session");
    let handle = coordinator
        .upsert_effect(
            now,
            session,
            0,
            EffectUpdateMask::ALL,
            &constant(magnitude),
            false,
        )
        .expect("upsert");
    (session, handle)
}

/// Opens a session and starts an infinite constant force.
pub fn play_constant(
    coordinator: &mut Coordinator,
    now: Micros,
    magnitude: i32,
) -> (SessionId, u32) {
    let (session, handle) = download_constant(coordinator, now, magnitude);
    coordinator
        .start_effect(now, session, handle, 1, false, true)
        .expect("start");
    (session, handle)
}

// ------------------------------------------------------------ core on fake time

pub fn core<M: Mixer>(mixer: M) -> (RuntimeCore<M>, ManualClock) {
    let clock = ManualClock::new(START);
    (RuntimeCore::new(mixer, Arc::new(clock.clone())), clock)
}

/// Runs `f` as a command batch at the clock's current time.
pub fn command<M: Mixer + 'static>(
    core: &mut RuntimeCore<M>,
    clock: &ManualClock,
    f: impl FnOnce(&mut RuntimeCore<M>, Micros) + Send + 'static,
) {
    let now = clock.now();
    core.submit(
        now,
        Box::new(move |core: &mut RuntimeCore<M>, now| {
            f(core, now);
            None
        }),
    );
    let report = core.step(now);
    assert_eq!(report.kind, logicontrol_runtime::StepKind::Commands);
}

// ------------------------------------------------------------ fake wheels

pub struct FakeWheel {
    pub factory: FakeTransportFactory,
    pub control: FakeTransportControl,
    pub log: OutputLog,
    pub device: HidDeviceInfo,
    pub protocol: ClassicWheelProtocol,
}

pub fn fake_wheel(model: WheelModel) -> FakeWheel {
    let device = devices::native(model, "runtime");
    let factory = FakeTransportFactory::new();
    FakeWheel {
        control: factory.control(&device.path),
        log: factory.log(),
        factory,
        device,
        protocol: protocol(model),
    }
}

pub fn pump_options() -> PumpOptions {
    let mut options = PumpOptions::new(Arc::new(ManualClock::new(START)));
    options.write_timeout = Duration::from_secs(1);
    options.raise_priority = false;
    options
}

impl FakeWheel {
    pub fn pump(&self) -> Arc<HidOutputPump> {
        self.pump_with(pump_options())
    }

    pub fn pump_with(&self, options: PumpOptions) -> Arc<HidOutputPump> {
        use logicontrol_hid::HidTransportFactory;
        let transport = self
            .factory
            .open_for_output(&self.device)
            .expect("open fake");
        HidOutputPump::new(transport, self.protocol, options).expect("pump")
    }

    /// Successful interrupt writes, as seven-byte commands (report ID stripped).
    pub fn writes(&self) -> Vec<[u8; 7]> {
        self.log
            .reports(OutputPath::Write)
            .iter()
            .map(|report| {
                assert_eq!(report.len(), usize::from(self.device.output_report_len));
                assert_eq!(report[0], self.protocol.report_id());
                let mut command = [0u8; 7];
                command.copy_from_slice(&report[1..8]);
                command
            })
            .collect()
    }

    /// Command byte of every write attempt, including failed ones.
    pub fn attempts(&self) -> Vec<(u8, bool)> {
        self.log
            .records()
            .iter()
            .map(|record| (record.report[1], record.outcome.is_ok()))
            .collect()
    }

    pub fn wait_writes(&self, count: usize) -> bool {
        self.log.wait_until(LONG, |records| {
            records
                .iter()
                .filter(|r| r.path == OutputPath::Write && r.outcome.is_ok())
                .count()
                >= count
        })
    }
}

// ------------------------------------------------------------ runtime on fake time

pub fn start_manual<M: Mixer + 'static>(mixer: M) -> (RuntimeHandle<M>, ManualTimerControl) {
    let clock = ManualClock::new(START);
    let (timer, control) = ManualTimer::new(clock.clone());
    let options = RuntimeOptions {
        raise_priority: false,
        ..RuntimeOptions::default()
    };
    let handle = logicontrol_runtime::start(mixer, Arc::new(clock), Box::new(timer), options)
        .expect("start runtime");
    (handle, control)
}
