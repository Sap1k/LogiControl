// SPDX-License-Identifier: GPL-3.0-or-later

//! The session coordinator: up to 32 provider sessions, wheel ownership, the
//! owner heartbeat lease, Emergency Stop, the low-force force test and the
//! global range lock.
//!
//! Ported from the legacy `BrokerSessionCoordinator.cs`. The runtime thread is
//! the only caller, so every method takes `&mut self` and `now`; nothing here
//! reads a clock, blocks, or performs I/O.
//!
//! # Allocation
//!
//! Session slots, the condition drain queue and the event queue are allocated
//! once in [`Coordinator::new`]. [`Coordinator::open_session`] allocates the new
//! session's engine and copies its executable path; effect uploads allocate
//! their definitions. The render path ([`Mixer::render`],
//! [`Mixer::pop_condition_change`], [`Mixer::take_stop_all_barrier`]) never
//! allocates. It may *free* memory: draining a closed session releases it.
//!
//! # Condition drain queue
//!
//! When the wheel owner is released its pending firmware condition changes
//! (typically Stops) must still reach the wheel, so the legacy coordinator
//! queued a "drain" entry naming the released engine and threw when 31 such
//! entries accumulated before the runtime popped them. Draining an engine
//! empties it completely, so a second entry for the same engine can never
//! produce anything the first does not; this port therefore merges a new
//! drain entry into an existing one for the same session (keeping the
//! "remove the session afterwards" flag). There is then at most one entry per
//! live session, the queue never exceeds [`Coordinator::MAXIMUM_SESSIONS`]
//! entries for live sessions, and nothing is ever dropped. When a session that
//! still has a drain entry closes, its engine moves into the entry so that its
//! queued changes are still delivered (the legacy entry held a reference).

use crate::api::{ConditionSlotChange, CoordinatorEvent, Mixer, MixerSnapshot};
use crate::engine::{EffectEngine, MAXIMUM_RAW_STEERING_POSITION, next_range_lock_state};
use logicontrol_common::{Micros, SessionId};
use logicontrol_protocol::ipc::{ResultCode, limits};
use logicontrol_protocol::validate::validate_runtime_settings;
use logicontrol_protocol::{
    EffectCommon, EffectDefinition, EffectParameters, EffectPlaybackState, EffectUpdateMask,
    ForceTestDirection, ProviderDeviceCommand, ProviderDeviceState, RuntimeSettings,
};
use std::collections::VecDeque;

/// Profile selection hooks called synchronously while wheel ownership changes.
///
/// These replace the legacy `RuntimeSettingsResolver` / `RuntimeSettingsApplier`
/// callbacks and are called at exactly the same points:
///
/// - When a session claims the wheel (its first successful-or-attempted
///   `start_effect` while the wheel is unowned), before the effect starts:
///   [`SettingsPolicy::settings_for_owner`] with that session's executable path,
///   then, if it returned settings, [`SettingsPolicy::admit`]. A rejected or
///   invalid profile makes the start fail with `InvalidArgument`. Settings that
///   were applied stay applied even if the start then fails (legacy behaviour).
/// - When ownership is released (the owner becomes idle, stops all, closes,
///   loses its lease, Emergency Stop, device removal):
///   [`SettingsPolicy::settings_when_unowned`], then [`SettingsPolicy::admit`];
///   failures are ignored.
///
/// Implementations run on the 500 Hz runtime thread inside the mix loop: they
/// must be fast and must not block, perform I/O, or wait on locks held by
/// other threads. Prepare the answers ahead of time (for example a snapshot of
/// the profile store refreshed by the service). React to the applied settings
/// outside the mix loop via [`CoordinatorEvent::ProfileSettingsApplied`].
pub trait SettingsPolicy: Send {
    /// Settings for a session that is claiming the wheel. `None` path means the
    /// executable is unknown (the legacy resolver then returned the wheel
    /// default). Return `None` to keep the current settings.
    fn settings_for_owner(&mut self, executable_path: Option<&str>) -> Option<RuntimeSettings>;

    /// Settings for the unowned wheel (normally the wheel default). Return
    /// `None` to keep the current settings.
    fn settings_when_unowned(&mut self) -> Option<RuntimeSettings>;

    /// Final check before resolved settings are applied, for example whether
    /// the selected wheel supports `range_degrees`. The coordinator has already
    /// checked the protocol-wide bounds. The default accepts everything.
    fn admit(&mut self, settings: &RuntimeSettings) -> Result<(), ResultCode> {
        let _ = settings;
        Ok(())
    }
}

/// A [`SettingsPolicy`] without profiles: settings change only through
/// [`Coordinator::set_runtime_settings`] (the legacy coordinator with no resolver).
#[derive(Copy, Clone, Debug, Default)]
pub struct FixedSettingsPolicy;

impl SettingsPolicy for FixedSettingsPolicy {
    fn settings_for_owner(&mut self, _executable_path: Option<&str>) -> Option<RuntimeSettings> {
        None
    }

    fn settings_when_unowned(&mut self) -> Option<RuntimeSettings> {
        None
    }
}

/// Broker-wide state for the control plane.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct GlobalStatus {
    /// Session that owns the wheel, if any.
    pub owner: Option<SessionId>,
    /// Occupied session slots, `0..=32`. A closed owner session counts until
    /// its condition changes have been drained (legacy behaviour).
    pub session_count: u32,
    /// Effects downloaded across all sessions.
    pub downloaded_effect_count: u32,
    pub has_active_effects: bool,
    pub emergency_stop_latched: bool,
    pub force_test_active: bool,
    pub device_ready: bool,
}

#[derive(Debug)]
struct Session {
    id: SessionId,
    engine: EffectEngine,
    last_heartbeat: i64,
    executable_path: Option<String>,
}

#[derive(Debug)]
struct Drain {
    slot: usize,
    session: SessionId,
    clear_session_after_drain: bool,
    /// The engine of a session that closed while this entry was pending.
    detached: Option<Box<EffectEngine>>,
}

#[derive(Copy, Clone, Debug)]
struct ForceTest {
    owner: SessionId,
    direction: ForceTestDirection,
    started_at: i64,
    renewed_at: i64,
}

/// Coordinates provider sessions, wheel ownership and safety state, and
/// implements the [`Mixer`] the 500 Hz runtime drives.
pub struct Coordinator {
    sessions: Vec<Option<Session>>,
    drains: VecDeque<Drain>,
    owner: Option<usize>,
    next_session_id: u64,
    runtime_settings: RuntimeSettings,
    range_lock_state: i32,
    stop_all_barrier_pending: bool,
    emergency_stop_latched: bool,
    device_ready: bool,
    force_test: Option<ForceTest>,
    events: VecDeque<CoordinatorEvent>,
    dropped_events: u64,
    policy: Box<dyn SettingsPolicy>,
}

impl std::fmt::Debug for Coordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Coordinator")
            .field("owner", &self.owner_session())
            .field("session_count", &self.session_count())
            .field("runtime_settings", &self.runtime_settings)
            .field("emergency_stop_latched", &self.emergency_stop_latched)
            .field("device_ready", &self.device_ready)
            .field("force_test", &self.force_test)
            .finish_non_exhaustive()
    }
}

impl Default for Coordinator {
    fn default() -> Self {
        Self::new(Box::new(FixedSettingsPolicy))
    }
}

impl Coordinator {
    /// Maximum concurrent provider sessions.
    pub const MAXIMUM_SESSIONS: usize = limits::MAX_PROVIDER_SESSIONS as usize;
    /// Expected provider heartbeat interval.
    pub const HEARTBEAT_INTERVAL: Micros = Micros::from_millis(limits::HEARTBEAT_MS as i64);
    /// The owner's lease: it expires when strictly more than this has passed
    /// since its last heartbeat (or since the session opened).
    pub const OWNER_LEASE: Micros = Micros::from_millis(limits::OWNER_LEASE_MS as i64);
    /// The force test stops when not renewed for strictly more than this.
    pub const FORCE_TEST_LEASE: Micros = Micros::from_millis(limits::FORCE_TEST_LEASE_MS as i64);
    /// The force test ramps linearly from 0 to its magnitude over this span.
    pub const FORCE_TEST_RAMP: Micros = Micros::from_millis(limits::FORCE_TEST_RAMP_MS as i64);
    /// Force-test magnitude on the `0..=10_000` scale.
    pub const FORCE_TEST_MAGNITUDE: i32 = limits::FORCE_TEST_MAGNITUDE;
    /// Pending events kept for [`Mixer::drain_events`]; older ones are dropped
    /// (and counted) when the host does not drain.
    pub const EVENT_QUEUE_CAPACITY: usize = 256;

    /// Creates a coordinator with default runtime settings, no sessions, no
    /// owner, Emergency Stop reset and the device not ready.
    pub fn new(policy: Box<dyn SettingsPolicy>) -> Self {
        let mut sessions = Vec::with_capacity(Self::MAXIMUM_SESSIONS);
        sessions.resize_with(Self::MAXIMUM_SESSIONS, || None);
        Self {
            sessions,
            drains: VecDeque::with_capacity(Self::MAXIMUM_SESSIONS),
            owner: None,
            next_session_id: 1,
            runtime_settings: RuntimeSettings::DEFAULT,
            range_lock_state: 0,
            stop_all_barrier_pending: false,
            emergency_stop_latched: false,
            device_ready: false,
            force_test: None,
            events: VecDeque::with_capacity(Self::EVENT_QUEUE_CAPACITY),
            dropped_events: 0,
            policy,
        }
    }

    // ----------------------------------------------------------------- queries

    /// The session owning the wheel.
    pub fn owner_session(&self) -> Option<SessionId> {
        self.owner
            .and_then(|index| self.sessions[index].as_ref())
            .map(|session| session.id)
    }

    /// Executable path of the owning session, when known.
    pub fn owner_executable_path(&self) -> Option<&str> {
        self.owner
            .and_then(|index| self.sessions[index].as_ref())
            .and_then(|session| session.executable_path.as_deref())
    }

    /// True from [`Self::emergency_stop`] until [`Self::reset_emergency_stop`].
    pub fn is_emergency_stop_latched(&self) -> bool {
        self.emergency_stop_latched
    }

    /// Last value given to [`Self::set_device_ready`] (false after [`Self::device_removed`]).
    pub fn is_device_ready(&self) -> bool {
        self.device_ready
    }

    /// True while the force test is running (until stop, lease expiry or a safety transition).
    pub fn is_force_test_active(&self) -> bool {
        self.force_test.is_some()
    }

    /// Occupied session slots (see [`GlobalStatus::session_count`]).
    pub fn session_count(&self) -> u32 {
        self.sessions.iter().flatten().count() as u32
    }

    /// Events dropped because the host did not drain them in time.
    pub fn dropped_event_count(&self) -> u64 {
        self.dropped_events
    }

    /// Broker-wide status for the control plane.
    pub fn global_status(&self) -> GlobalStatus {
        let mut session_count = 0u32;
        let mut downloaded = 0u32;
        for session in self.sessions.iter().flatten() {
            session_count += 1;
            downloaded += session.engine.downloaded_effect_count();
        }

        GlobalStatus {
            owner: self.owner_session(),
            session_count,
            downloaded_effect_count: downloaded,
            has_active_effects: self.has_active_effects(),
            emergency_stop_latched: self.emergency_stop_latched,
            force_test_active: self.force_test.is_some(),
            device_ready: self.device_ready,
        }
    }

    /// The effect engine of a session, for diagnostics and tests.
    pub fn session_engine(&self, session: SessionId) -> Option<&EffectEngine> {
        self.find_session(session)
            .and_then(|index| self.sessions[index].as_ref())
            .map(|session| &session.engine)
    }

    // ---------------------------------------------------------------- sessions

    /// Opens a provider session (Hello on the provider pipe).
    ///
    /// Ends a running force test (StopAll barrier). Errors:
    /// `EmergencyStopLatched`, `DeviceFull` (32 sessions; the force test has
    /// already been ended), `InternalError` (identifier space exhausted).
    /// Session IDs start at 1 and are never reused within the process.
    pub fn open_session(
        &mut self,
        now: Micros,
        executable_path: Option<&str>,
    ) -> Result<SessionId, ResultCode> {
        if self.emergency_stop_latched {
            return Err(ResultCode::EmergencyStopLatched);
        }

        self.end_force_test(true);
        let index = self
            .sessions
            .iter()
            .position(Option::is_none)
            .ok_or(ResultCode::DeviceFull)?;
        let id = self.next_session_id;
        self.next_session_id = id.checked_add(1).ok_or(ResultCode::InternalError)?;
        let mut engine = EffectEngine::new();
        engine.apply_runtime_settings(self.runtime_settings);
        self.sessions[index] = Some(Session {
            id: SessionId(id),
            engine,
            last_heartbeat: now.as_micros(),
            executable_path: executable_path.map(str::to_owned),
        });
        Ok(SessionId(id))
    }

    /// Renews the session's owner lease (Heartbeat). Error: `SessionLost`.
    ///
    /// This is the only call that renews the lease; claiming ownership does
    /// not. IPC v2 says every valid provider request renews the lease, so the
    /// service calls this before dispatching each valid provider request.
    pub fn heartbeat(&mut self, now: Micros, session: SessionId) -> Result<(), ResultCode> {
        let index = self.find_session(session).ok_or(ResultCode::SessionLost)?;
        if let Some(session) = self.sessions[index].as_mut() {
            session.last_heartbeat = now.as_micros();
        }
        Ok(())
    }

    /// Closes a provider session (Goodbye or IPC loss): resets its effects and,
    /// when it owned the wheel, requests a StopAll barrier and releases
    /// ownership. Never refused for a known session. Error: `SessionLost`.
    pub fn close_session(&mut self, now: Micros, session: SessionId) -> Result<(), ResultCode> {
        let _ = now;
        let index = self.find_session(session).ok_or(ResultCode::SessionLost)?;
        if let Some(session) = self.sessions[index].as_mut() {
            session.engine.reset();
        }

        if self.owner == Some(index) {
            self.stop_all_barrier_pending = true;
            self.release_owner(index, true);
        } else if let Some(closed) = self.sessions[index].take() {
            self.detach_drain(closed);
        }

        Ok(())
    }

    // ----------------------------------------------------------------- effects

    /// Validates (`validate_only`) or stores an effect (ValidateEffect /
    /// UpsertEffect). Returns the effect's handle (`handle` itself when
    /// validating or updating).
    ///
    /// `handle == 0` creates an effect and requires `mask == ALL`. Otherwise
    /// the masked fields of `definition` are merged into the stored effect
    /// (kind and axis must not change) and the merged result is validated;
    /// unmasked fields of `definition` are ignored and need not be valid.
    /// Errors: `SessionLost`, `InvalidArgument`, `NotFound`, `DeviceFull`,
    /// `InternalError` (condition queue full; nothing changed).
    pub fn upsert_effect(
        &mut self,
        now: Micros,
        session: SessionId,
        handle: u32,
        mask: EffectUpdateMask,
        definition: &EffectDefinition,
        validate_only: bool,
    ) -> Result<u32, ResultCode> {
        let _ = now;
        let index = self.find_session(session).ok_or(ResultCode::SessionLost)?;
        let engine = &mut self.session_mut(index)?.engine;
        let effective = if handle == 0 {
            if mask != EffectUpdateMask::ALL {
                return Err(ResultCode::InvalidArgument);
            }
            definition.clone()
        } else {
            let existing = engine.definition(handle).ok_or(ResultCode::NotFound)?;
            merge(existing, definition, mask).ok_or(ResultCode::InvalidArgument)?
        };

        engine.upsert(handle, effective, validate_only)
    }

    /// Starts an effect (StartEffect). The first session to start an effect
    /// while the wheel is unowned claims it (see [`SettingsPolicy`]).
    ///
    /// Errors, in order of checking: `EmergencyStopLatched`, `SessionLost`,
    /// `InvalidArgument` (`iterations == 0`, or the claimed profile was
    /// rejected), `OtherApplicationHasPriority`, then the engine's `NotFound`,
    /// `DeviceFull` and `InternalError`. A failed claim releases the wheel
    /// again but keeps profile settings applied during the attempt.
    pub fn start_effect(
        &mut self,
        now: Micros,
        session: SessionId,
        handle: u32,
        iterations: u32,
        solo: bool,
        restart: bool,
    ) -> Result<(), ResultCode> {
        if self.emergency_stop_latched {
            return Err(ResultCode::EmergencyStopLatched);
        }

        let index = self.find_session(session).ok_or(ResultCode::SessionLost)?;
        if iterations == 0 {
            return Err(ResultCode::InvalidArgument);
        }

        if self.owner.is_some_and(|owner| owner != index) {
            return Err(ResultCode::OtherApplicationHasPriority);
        }

        let claimed = self.owner.is_none();
        if claimed {
            let path = self.sessions[index]
                .as_ref()
                .and_then(|session| session.executable_path.clone());
            if let Some(settings) = self.policy.settings_for_owner(path.as_deref())
                && self.apply_policy_settings(settings).is_err()
            {
                return Err(ResultCode::InvalidArgument);
            }

            self.owner = Some(index);
        }

        let result = self
            .session_mut(index)?
            .engine
            .start(now, handle, iterations, solo, restart);
        if claimed {
            if result.is_err() {
                self.owner = None;
            } else {
                let path = self.sessions[index]
                    .as_ref()
                    .and_then(|session| session.executable_path.clone());
                self.push_event(CoordinatorEvent::OwnerChanged {
                    session: Some(session),
                    executable_path: path,
                });
            }
        }

        result
    }

    /// Stops an effect (StopEffect); releases ownership when the owner becomes idle.
    /// Errors: `SessionLost`, `NotFound`.
    pub fn stop_effect(
        &mut self,
        now: Micros,
        session: SessionId,
        handle: u32,
    ) -> Result<(), ResultCode> {
        let _ = now;
        let index = self.find_session(session).ok_or(ResultCode::SessionLost)?;
        let result = self.session_mut(index)?.engine.stop(handle);
        self.release_if_idle(index);
        result
    }

    /// Stops and removes an effect (DestroyEffect); releases ownership when the
    /// owner becomes idle. Errors: `SessionLost`, `NotFound`.
    pub fn destroy_effect(
        &mut self,
        now: Micros,
        session: SessionId,
        handle: u32,
    ) -> Result<(), ResultCode> {
        let _ = now;
        let index = self.find_session(session).ok_or(ResultCode::SessionLost)?;
        let result = self.session_mut(index)?.engine.destroy(handle);
        self.release_if_idle(index);
        result
    }

    /// Playback state of an effect (QueryEffectStatus). Errors: `SessionLost`, `NotFound`.
    pub fn effect_status(
        &self,
        session: SessionId,
        handle: u32,
    ) -> Result<EffectPlaybackState, ResultCode> {
        let index = self.find_session(session).ok_or(ResultCode::SessionLost)?;
        self.session_ref(index)?
            .engine
            .state(handle)
            .ok_or(ResultCode::NotFound)
    }

    /// Stored (merged) definition of an effect, for diagnostics and tests.
    /// Errors: `SessionLost`, `NotFound`.
    pub fn effect_definition(
        &self,
        session: SessionId,
        handle: u32,
    ) -> Result<&EffectDefinition, ResultCode> {
        let index = self.find_session(session).ok_or(ResultCode::SessionLost)?;
        self.session_ref(index)?
            .engine
            .definition(handle)
            .ok_or(ResultCode::NotFound)
    }

    /// Sets the session's device gain (SetGain, `0..=10_000`).
    /// Errors: `SessionLost`, `InvalidArgument`, `InternalError` (queue full).
    pub fn set_gain(
        &mut self,
        now: Micros,
        session: SessionId,
        gain: i32,
    ) -> Result<(), ResultCode> {
        let _ = now;
        let index = self.find_session(session).ok_or(ResultCode::SessionLost)?;
        self.session_mut(index)?.engine.set_game_gain(gain)
    }

    /// Applies a provider device command (DeviceCommand).
    ///
    /// Continue and ActuatorsOn are refused with `EmergencyStopLatched` while
    /// latched. StopAll and Reset request a StopAll barrier and release
    /// ownership when the session becomes idle. Pause, ActuatorsOff, StopAll
    /// and Reset are never refused for a known session. There is deliberately
    /// no provider path to Emergency Stop. Errors: `SessionLost`,
    /// `EmergencyStopLatched`, `InternalError` (queue full; nothing changed).
    pub fn device_command(
        &mut self,
        now: Micros,
        session: SessionId,
        command: ProviderDeviceCommand,
    ) -> Result<(), ResultCode> {
        let index = self.find_session(session).ok_or(ResultCode::SessionLost)?;
        if self.emergency_stop_latched
            && matches!(
                command,
                ProviderDeviceCommand::Continue | ProviderDeviceCommand::ActuatorsOn
            )
        {
            return Err(ResultCode::EmergencyStopLatched);
        }

        let engine = &mut self.session_mut(index)?.engine;
        match command {
            ProviderDeviceCommand::Pause => engine.pause(now),
            ProviderDeviceCommand::Continue => engine.continue_playback(now)?,
            ProviderDeviceCommand::ActuatorsOn => engine.set_actuators_enabled(true)?,
            ProviderDeviceCommand::ActuatorsOff => engine.set_actuators_enabled(false)?,
            ProviderDeviceCommand::StopAll => {
                engine.stop_all();
                self.stop_all_barrier_pending = true;
                self.release_if_idle(index);
            }
            ProviderDeviceCommand::Reset => {
                engine.reset();
                self.stop_all_barrier_pending = true;
                self.release_if_idle(index);
            }
        }

        Ok(())
    }

    /// Device state for the session (QueryDeviceState). Reveals nothing about
    /// other sessions. Error: `SessionLost`.
    pub fn device_state(&self, session: SessionId) -> Result<ProviderDeviceState, ResultCode> {
        let index = self.find_session(session).ok_or(ResultCode::SessionLost)?;
        let engine = &self.session_ref(index)?.engine;
        Ok(ProviderDeviceState {
            paused: engine.is_paused(),
            actuators_enabled: engine.actuators_enabled(),
            has_active_effects: engine.has_active_effects(),
            ready: self.device_ready,
            emergency_stop_latched: self.emergency_stop_latched,
            downloaded_effect_count: engine.downloaded_effect_count(),
        })
    }

    // ------------------------------------------------------------ control plane

    /// Current runtime settings.
    pub fn runtime_settings(&self) -> RuntimeSettings {
        self.runtime_settings
    }

    /// Replaces the runtime settings of the coordinator and every session
    /// (SetRuntimeSettings). Checks only the protocol-wide bounds; the service
    /// checks wheel-specific support first. A range of 900 degrees or more
    /// clears the range lock. Errors: `InvalidArgument`, `InternalError`
    /// (a session's condition queue is full; nothing changed).
    pub fn set_runtime_settings(
        &mut self,
        now: Micros,
        settings: RuntimeSettings,
    ) -> Result<(), ResultCode> {
        let _ = now;
        validate_runtime_settings(&settings).map_err(|_| ResultCode::InvalidArgument)?;
        let room = self.sessions.iter().flatten().all(|session| {
            session
                .engine
                .has_room_for(session.engine.started_condition_count())
        });
        if !room {
            return Err(ResultCode::InternalError);
        }

        self.apply_settings(settings);
        Ok(())
    }

    /// Feeds the raw steering position (`0..=16_383`, else `InvalidArgument`)
    /// to the global range lock. While engaged (range below 900 degrees and the
    /// wheel near a hard stop) the software force becomes
    /// `±boundary_force`, with or without an owner.
    pub fn observe_steering_position(
        &mut self,
        now: Micros,
        raw_position: i32,
    ) -> Result<(), ResultCode> {
        let _ = now;
        if !(0..=MAXIMUM_RAW_STEERING_POSITION).contains(&raw_position) {
            return Err(ResultCode::InvalidArgument);
        }

        self.range_lock_state = next_range_lock_state(
            self.range_lock_state,
            self.runtime_settings.range_degrees,
            raw_position,
        );
        Ok(())
    }

    /// Tells the coordinator whether a ready wheel is attached. Starts false.
    /// Becoming not ready ends a running force test (StopAll barrier).
    pub fn set_device_ready(&mut self, now: Micros, ready: bool) {
        let _ = now;
        self.device_ready = ready;
        if !ready {
            self.end_force_test(true);
        }
    }

    /// Starts, renews or stops the low-force hold-to-run force test (SetForceTest).
    ///
    /// The test ramps linearly to [`Self::FORCE_TEST_MAGNITUDE`] over
    /// [`Self::FORCE_TEST_RAMP`] and stops when not renewed for more than
    /// [`Self::FORCE_TEST_LEASE`]. Renewing in the same direction keeps the
    /// ramp; changing direction requests a StopAll barrier and restarts it.
    /// Errors: `InvalidArgument` (`control_session` zero),
    /// `OtherApplicationHasPriority` (another control session holds the test),
    /// `EmergencyStopLatched`, `Conflict` (a provider session is open — any
    /// occupied slot, including a closed owner still draining),
    /// `DeviceNotReady`. `Stop` is accepted while latched or without a device.
    pub fn set_force_test(
        &mut self,
        now: Micros,
        control_session: SessionId,
        direction: ForceTestDirection,
    ) -> Result<(), ResultCode> {
        if control_session.0 == 0 {
            return Err(ResultCode::InvalidArgument);
        }

        let held_by_other = self
            .force_test
            .is_some_and(|test| test.owner != control_session);
        if direction == ForceTestDirection::Stop {
            if held_by_other {
                return Err(ResultCode::OtherApplicationHasPriority);
            }

            self.end_force_test(false);
            return Ok(());
        }

        if self.emergency_stop_latched {
            return Err(ResultCode::EmergencyStopLatched);
        }

        if self.sessions.iter().any(Option::is_some) {
            return Err(ResultCode::Conflict);
        }

        if !self.device_ready {
            return Err(ResultCode::DeviceNotReady);
        }

        if held_by_other {
            return Err(ResultCode::OtherApplicationHasPriority);
        }

        let now = now.as_micros();
        let started_at = match self.force_test {
            Some(test) if test.direction == direction => test.started_at,
            Some(_) => {
                self.stop_all_barrier_pending = true;
                now
            }
            None => now,
        };
        self.force_test = Some(ForceTest {
            owner: control_session,
            direction,
            started_at,
            renewed_at: now,
        });
        Ok(())
    }

    /// A control connection went away: ends its force test (StopAll barrier).
    pub fn release_control_session(&mut self, now: Micros, control_session: SessionId) {
        let _ = now;
        if self
            .force_test
            .is_some_and(|test| test.owner == control_session)
        {
            self.end_force_test(true);
        }
    }

    /// Latches Emergency Stop (control role only): output is inhibited, the
    /// range lock and force test are cleared, the owner's effects stop, a
    /// StopAll barrier is requested and ownership is released. Provider
    /// `open_session` and `start_effect` are refused until
    /// [`Self::reset_emergency_stop`].
    pub fn emergency_stop(&mut self, now: Micros) {
        let _ = now;
        let was_latched = self.emergency_stop_latched;
        self.emergency_stop_latched = true;
        self.range_lock_state = 0;
        self.end_force_test(true);
        self.stop_all_barrier_pending = true;
        if let Some(index) = self.owner {
            if let Some(session) = self.sessions[index].as_mut() {
                session.engine.stop_all();
            }
            self.release_owner(index, false);
        }

        if !was_latched {
            self.push_event(CoordinatorEvent::EmergencyStopChanged { latched: true });
        }
    }

    /// Clears the Emergency Stop latch. Restarts nothing.
    pub fn reset_emergency_stop(&mut self, now: Micros) {
        let _ = now;
        if self.emergency_stop_latched {
            self.emergency_stop_latched = false;
            self.push_event(CoordinatorEvent::EmergencyStopChanged { latched: false });
        }
    }

    /// The wheel went away: ends the force test, resets every session's effects
    /// (all handles become stale), releases ownership, clears the range lock,
    /// marks the device not ready and requests a StopAll barrier. Sessions stay open.
    pub fn device_removed(&mut self, now: Micros) {
        let _ = now;
        self.end_force_test(true);
        self.stop_all_barrier_pending = true;
        let previous_owner = self.owner;
        for session in self.sessions.iter_mut().flatten() {
            session.engine.reset();
        }

        if let Some(index) = previous_owner {
            self.release_owner(index, false);
        }

        self.range_lock_state = 0;
        self.device_ready = false;
    }

    // ---------------------------------------------------------------- internals

    fn render_inner(&mut self, now: Micros) -> MixerSnapshot {
        self.expire_owner_lease(now);
        self.expire_force_test_lease(now);
        if self.emergency_stop_latched {
            return MixerSnapshot {
                timestamp: now,
                ..MixerSnapshot::default()
            };
        }

        if let Some(test) = self.force_test {
            let elapsed = now.as_micros().wrapping_sub(test.started_at).max(0);
            // Legacy: `elapsed * 3000` wrapped for absurd spans; saturate instead
            // so the magnitude can never exceed the constant.
            let magnitude = elapsed
                .saturating_mul(i64::from(Self::FORCE_TEST_MAGNITUDE))
                .checked_div(Self::FORCE_TEST_RAMP.as_micros())
                .unwrap_or(0)
                .min(i64::from(Self::FORCE_TEST_MAGNITUDE)) as i32;
            let force = if test.direction == ForceTestDirection::Left {
                -magnitude
            } else {
                magnitude
            };
            return MixerSnapshot {
                timestamp: now,
                software_force: force,
                active_effect_count: 1,
                condition_slot_mask: 0,
                unclamped_peak: i64::from(force.unsigned_abs()),
                clipped_ticks: 0,
                rendered_ticks: 0,
            };
        }

        let boundary = self
            .range_lock_state
            .wrapping_mul(self.runtime_settings.boundary_force);
        let Some(owner) = self.owner else {
            return MixerSnapshot {
                timestamp: now,
                software_force: boundary,
                ..MixerSnapshot::default()
            };
        };

        let Some(session) = self.sessions[owner].as_mut() else {
            self.owner = None;
            return MixerSnapshot {
                timestamp: now,
                software_force: boundary,
                ..MixerSnapshot::default()
            };
        };
        let mut snapshot = session.engine.render(now);
        if self.range_lock_state != 0 {
            snapshot.software_force = boundary;
        }

        self.release_if_idle(owner);
        snapshot
    }

    fn pop_inner(&mut self) -> Option<ConditionSlotChange> {
        while let Some(front) = self.drains.front_mut() {
            let change = if let Some(engine) = front.detached.as_mut() {
                engine.pop_condition_change()
            } else {
                match self.sessions[front.slot].as_mut() {
                    Some(session) if session.id == front.session => {
                        session.engine.pop_condition_change()
                    }
                    _ => None,
                }
            };
            if change.is_some() {
                return change;
            }

            if front.clear_session_after_drain
                && front.detached.is_none()
                && self.sessions[front.slot]
                    .as_ref()
                    .is_some_and(|session| session.id == front.session)
            {
                self.sessions[front.slot] = None;
            }

            self.drains.pop_front();
        }

        let owner = self.owner?;
        self.sessions[owner]
            .as_mut()
            .and_then(|session| session.engine.pop_condition_change())
    }

    fn stop_all_inner(&mut self) {
        self.end_force_test(true);
        self.stop_all_barrier_pending = true;
        if let Some(index) = self.owner {
            if let Some(session) = self.sessions[index].as_mut() {
                session.engine.stop_all();
            }
            self.release_owner(index, false);
        }
    }

    fn expire_owner_lease(&mut self, now: Micros) {
        let Some(index) = self.owner else {
            return;
        };
        let Some(session) = self.sessions[index].as_mut() else {
            return;
        };
        if now.as_micros().wrapping_sub(session.last_heartbeat) <= Self::OWNER_LEASE.as_micros() {
            return;
        }

        let id = session.id;
        session.engine.reset();
        self.stop_all_barrier_pending = true;
        self.push_event(CoordinatorEvent::LeaseExpired { session: id });
        self.release_owner(index, true);
    }

    fn expire_force_test_lease(&mut self, now: Micros) {
        if self.force_test.is_some_and(|test| {
            now.as_micros().wrapping_sub(test.renewed_at) > Self::FORCE_TEST_LEASE.as_micros()
        }) {
            self.end_force_test(true);
        }
    }

    /// Ends the force test, requesting a StopAll barrier when one was running.
    fn end_force_test(&mut self, notify: bool) {
        if self.force_test.take().is_some() {
            self.stop_all_barrier_pending = true;
            if notify {
                self.push_event(CoordinatorEvent::ForceTestEnded);
            }
        }
    }

    fn release_if_idle(&mut self, index: usize) {
        let idle = self.owner == Some(index)
            && self.sessions[index]
                .as_ref()
                .is_none_or(|session| !session.engine.has_active_effects());
        if idle {
            self.release_owner(index, false);
        }
    }

    fn release_owner(&mut self, index: usize, clear_session_after_drain: bool) {
        self.owner = None;
        if let Some(settings) = self.policy.settings_when_unowned() {
            let _ = self.apply_policy_settings(settings);
        }

        if let Some(session) = self.sessions[index].as_ref() {
            let id = session.id;
            if let Some(existing) = self
                .drains
                .iter_mut()
                .find(|drain| drain.detached.is_none() && drain.session == id)
            {
                existing.clear_session_after_drain |= clear_session_after_drain;
            } else {
                self.drains.push_back(Drain {
                    slot: index,
                    session: id,
                    clear_session_after_drain,
                    detached: None,
                });
            }
        }

        self.push_event(CoordinatorEvent::OwnerChanged {
            session: None,
            executable_path: None,
        });
    }

    /// A non-owner session closed: keep its engine for a pending drain entry.
    fn detach_drain(&mut self, closed: Session) {
        let Some(position) = self
            .drains
            .iter()
            .position(|drain| drain.detached.is_none() && drain.session == closed.id)
        else {
            return;
        };

        if closed.engine.pending_condition_changes() == 0 {
            self.drains.remove(position);
        } else if let Some(drain) = self.drains.get_mut(position) {
            drain.detached = Some(Box::new(closed.engine));
        }
    }

    fn apply_policy_settings(&mut self, settings: RuntimeSettings) -> Result<(), ResultCode> {
        validate_runtime_settings(&settings).map_err(|_| ResultCode::InvalidArgument)?;
        self.policy.admit(&settings)?;
        self.apply_settings(settings);
        self.push_event(CoordinatorEvent::ProfileSettingsApplied { settings });
        Ok(())
    }

    fn apply_settings(&mut self, settings: RuntimeSettings) {
        self.runtime_settings = settings;
        if settings.range_degrees >= 900 {
            self.range_lock_state = 0;
        }

        for session in self.sessions.iter_mut().flatten() {
            session.engine.apply_runtime_settings(settings);
        }
    }

    fn push_event(&mut self, event: CoordinatorEvent) {
        if self.events.len() >= Self::EVENT_QUEUE_CAPACITY {
            self.events.pop_front();
            self.dropped_events = self.dropped_events.saturating_add(1);
        }
        self.events.push_back(event);
    }

    fn find_session(&self, id: SessionId) -> Option<usize> {
        if id.0 == 0 {
            return None;
        }

        self.sessions
            .iter()
            .position(|session| session.as_ref().is_some_and(|session| session.id == id))
    }

    fn session_ref(&self, index: usize) -> Result<&Session, ResultCode> {
        self.sessions[index].as_ref().ok_or(ResultCode::SessionLost)
    }

    fn session_mut(&mut self, index: usize) -> Result<&mut Session, ResultCode> {
        self.sessions[index].as_mut().ok_or(ResultCode::SessionLost)
    }
}

impl Mixer for Coordinator {
    fn render(&mut self, now: Micros) -> MixerSnapshot {
        self.render_inner(now)
    }

    fn pop_condition_change(&mut self) -> Option<ConditionSlotChange> {
        self.pop_inner()
    }

    fn take_stop_all_barrier(&mut self) -> bool {
        std::mem::take(&mut self.stop_all_barrier_pending)
    }

    /// Ends the force test, stops the owner's effects, requests a StopAll
    /// barrier and releases ownership (shutdown, output fault, internal failure).
    fn stop_all(&mut self, now: Micros) {
        let _ = now;
        self.stop_all_inner();
    }

    fn runtime_settings(&self) -> RuntimeSettings {
        self.runtime_settings
    }

    fn is_output_inhibited(&self) -> bool {
        self.emergency_stop_latched
    }

    fn has_active_effects(&self) -> bool {
        self.force_test.is_some()
            || self
                .owner
                .and_then(|index| self.sessions[index].as_ref())
                .is_some_and(|session| session.engine.has_active_effects())
    }

    fn drain_events(&mut self, out: &mut Vec<CoordinatorEvent>) {
        out.extend(self.events.drain(..));
    }
}

/// Merges the masked fields of `update` into `existing` (legacy `TryMerge`).
///
/// Returns `None` when the kinds differ, the axis would change, or the merged
/// definition is invalid.
pub fn merge(
    existing: &EffectDefinition,
    update: &EffectDefinition,
    mask: EffectUpdateMask,
) -> Option<EffectDefinition> {
    if existing.kind() != update.kind() {
        return None;
    }

    let old = &existing.common;
    let incoming = &update.common;
    let axis = if mask.contains(EffectUpdateMask::AXIS) {
        incoming.axis
    } else {
        old.axis
    };
    if axis != old.axis {
        return None;
    }

    let pick = |bit: EffectUpdateMask| mask.contains(bit);
    let common = EffectCommon {
        duration_us: if pick(EffectUpdateMask::DURATION) {
            incoming.duration_us
        } else {
            old.duration_us
        },
        start_delay_us: if pick(EffectUpdateMask::START_DELAY) {
            incoming.start_delay_us
        } else {
            old.start_delay_us
        },
        sample_period_us: if pick(EffectUpdateMask::SAMPLE_PERIOD) {
            incoming.sample_period_us
        } else {
            old.sample_period_us
        },
        gain: if pick(EffectUpdateMask::GAIN) {
            incoming.gain
        } else {
            old.gain
        },
        direction: if pick(EffectUpdateMask::DIRECTION) {
            incoming.direction
        } else {
            old.direction
        },
        envelope: if pick(EffectUpdateMask::ENVELOPE) {
            incoming.envelope
        } else {
            old.envelope
        },
        axis,
    };
    let parameters: EffectParameters = if pick(EffectUpdateMask::TYPE_SPECIFIC) {
        update.parameters.clone()
    } else {
        existing.parameters.clone()
    };
    let merged = EffectDefinition { common, parameters };
    logicontrol_protocol::validate::validate_effect(&merged).ok()?;
    Some(merged)
}
