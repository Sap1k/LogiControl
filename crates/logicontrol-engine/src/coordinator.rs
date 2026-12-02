// SPDX-License-Identifier: GPL-3.0-or-later

//! The session coordinator: up to 32 provider sessions, wheel ownership, the
//! owner heartbeat lease, Emergency Stop, the low-force force test and the
//! global range lock.
//!
//! Rewritten from the legacy `BrokerSessionCoordinator.cs`. The runtime thread
//! is the only caller, so every method takes `&mut self` and `now`; nothing
//! here reads a clock, blocks, or performs I/O.
//!
//! # Lease
//!
//! Every session-scoped call that names a live session and takes `now`
//! renews that session's lease (IPC v2: every valid provider request renews
//! it), whether or not the call then succeeds. A session that claims the wheel
//! therefore starts with a full lease. The read-only queries
//! ([`Coordinator::effect_status`], [`Coordinator::effect_definition`],
//! [`Coordinator::device_state`]) take no `now` and cannot renew; the service
//! calls [`Coordinator::heartbeat`] for those requests.
//!
//! # Released condition changes
//!
//! When the wheel's owner is released, the firmware condition changes still
//! pending in its engine (typically Stops) are moved into the coordinator's
//! own coalescing queue, which [`Mixer::pop_condition_change`] drains before
//! the current owner's queue. The firmware slots are global, so the same
//! per-slot coalescing applies across sessions; the queue holds at most six
//! changes and never overflows. Because nothing stays behind in the released
//! engine, a closed or expired session is removed immediately: it is gone for
//! every query and admission decision while its Stops are still delivered in
//! order.
//!
//! # Allocation
//!
//! Session slots and both queues are allocated once in [`Coordinator::new`].
//! [`Coordinator::open_session`] allocates the new session's engine and copies
//! its executable path; effect uploads allocate their definitions. The render
//! path ([`Mixer::render`], [`Mixer::pop_condition_change`],
//! [`Mixer::take_stop_all_barrier`]) never allocates. It may *free* memory:
//! a session whose lease expires is dropped.

use crate::api::{ConditionSlotChange, CoordinatorEvent, Mixer, MixerSnapshot};
use crate::condition_queue::ConditionQueue;
use crate::engine::{EffectEngine, MAXIMUM_RAW_STEERING_POSITION, RangeLockState, compose_output};
use crate::timeline::WrappingMicros;
use logicontrol_common::{Micros, SessionId};
use logicontrol_protocol::ipc::{ResultCode, StartFlags, limits};
use logicontrol_protocol::validate::validate_runtime_settings;
use logicontrol_protocol::{
    EffectCommon, EffectDefinition, EffectParameters, EffectPlaybackState, EffectUpdateMask,
    ForceTestDirection, ProviderDeviceCommand, ProviderDeviceState, RuntimeSettings,
};
use std::collections::VecDeque;
use std::num::NonZeroU64;

/// Profile selection hooks called synchronously while wheel ownership changes.
///
/// These replace the legacy `RuntimeSettingsResolver` / `RuntimeSettingsApplier`
/// callbacks and are called at the same points:
///
/// - When a session claims the wheel (its first `start_effect` while the
///   wheel is unowned), before the effect starts:
///   [`SettingsPolicy::settings_for_owner`] with that session's executable path,
///   then, if it returned settings, [`SettingsPolicy::admit`]. A rejected or
///   invalid profile makes the start fail with `InvalidArgument`. If the start
///   then fails for another reason, the previous settings are restored and no
///   [`CoordinatorEvent::ProfileSettingsApplied`] is emitted: a failed claim
///   leaves the runtime settings exactly as they were.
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
    /// Open provider sessions, `0..=32`. A closed or expired session is
    /// removed immediately.
    pub session_count: u32,
    /// Effects downloaded across all sessions.
    pub downloaded_effect_count: u32,
    /// Same as [`Mixer::has_active_effects`].
    pub has_active_effects: bool,
    pub emergency_stop_latched: bool,
    pub force_test_active: bool,
    pub device_ready: bool,
}

/// Index of an occupied session slot, `0..Coordinator::MAXIMUM_SESSIONS`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
struct SessionSlot(usize);

#[derive(Debug)]
struct Session {
    id: SessionId,
    engine: EffectEngine,
    /// When the session was last heard from.
    last_heard: Micros,
    executable_path: Option<String>,
}

/// The global soft stop. See [Coordinator::set_range_lock_enabled].
#[derive(Copy, Clone, Debug, Default)]
struct RangeLock {
    enabled: bool,
    state: RangeLockState,
    /// When the last position was observed.
    observed_at: Micros,
}

impl RangeLock {
    fn release(&mut self) {
        self.state = RangeLockState::Released;
    }
}

#[derive(Copy, Clone, Debug)]
struct ForceTest {
    owner: SessionId,
    direction: ForceTestDirection,
    started_at: Micros,
    renewed_at: Micros,
}

/// Coordinates provider sessions, wheel ownership and safety state, and
/// implements the [`Mixer`] the 500 Hz runtime drives.
pub struct Coordinator {
    sessions: Box<[Option<Session>]>,
    /// Invariant: names an occupied slot.
    owner: Option<SessionSlot>,
    /// Condition changes left behind by released owners.
    released: ConditionQueue,
    next_session_id: SessionId,
    runtime_settings: RuntimeSettings,
    range_lock: RangeLock,
    stop_all_barrier_pending: bool,
    emergency_stop_latched: bool,
    device_ready: bool,
    force_test: Option<ForceTest>,
    events: VecDeque<CoordinatorEvent>,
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
    /// since the session was last heard from (any session-scoped call with
    /// `now`, see the module documentation).
    pub const OWNER_LEASE: Micros = Micros::from_millis(limits::OWNER_LEASE_MS as i64);
    /// The force test stops when not renewed for strictly more than this.
    pub const FORCE_TEST_LEASE: Micros = Micros::from_millis(limits::FORCE_TEST_LEASE_MS as i64);
    /// The force test ramps linearly from 0 to its magnitude over this span.
    pub const FORCE_TEST_RAMP: Micros = Micros::from_millis(limits::FORCE_TEST_RAMP_MS as i64);
    /// Force-test magnitude on the `0..=10_000` scale.
    pub const FORCE_TEST_MAGNITUDE: i32 = limits::FORCE_TEST_MAGNITUDE;
    /// An engaged range lock releases when no steering position has been
    /// observed for strictly more than this (the wheel reports continuously
    /// while it moves; a lock without fresh samples is in an unknown state).
    pub const RANGE_LOCK_STALE_AFTER: Micros = Micros::from_millis(100);
    /// Pending events kept for [`Mixer::drain_events`]; older ones are dropped
    /// when the host does not drain.
    pub const EVENT_QUEUE_CAPACITY: usize = 256;

    /// Creates a coordinator with default runtime settings, no sessions, no
    /// owner, Emergency Stop reset and the device not ready.
    pub fn new(policy: Box<dyn SettingsPolicy>) -> Self {
        Self {
            sessions: std::iter::repeat_with(|| None)
                .take(Self::MAXIMUM_SESSIONS)
                .collect(),
            owner: None,
            released: ConditionQueue::new(),
            next_session_id: SessionId::from(NonZeroU64::MIN),
            runtime_settings: RuntimeSettings::DEFAULT,
            range_lock: RangeLock::default(),
            stop_all_barrier_pending: false,
            emergency_stop_latched: false,
            device_ready: false,
            force_test: None,
            events: VecDeque::with_capacity(Self::EVENT_QUEUE_CAPACITY),
            policy,
        }
    }

    // ----------------------------------------------------------------- queries

    /// The session owning the wheel.
    pub fn owner_session(&self) -> Option<SessionId> {
        self.owner.map(|slot| self.session(slot).id)
    }

    /// Executable path of the owning session, when known.
    pub fn owner_executable_path(&self) -> Option<&str> {
        self.owner
            .and_then(|slot| self.session(slot).executable_path.as_deref())
    }

    /// True from [`Self::emergency_stop`] until [`Self::reset_emergency_stop`].
    pub fn is_emergency_stop_latched(&self) -> bool {
        self.emergency_stop_latched
    }

    /// True while the force test is running (until stop, lease expiry or a safety transition).
    pub fn is_force_test_active(&self) -> bool {
        self.force_test.is_some()
    }

    /// Open provider sessions (see [`GlobalStatus::session_count`]).
    pub fn session_count(&self) -> u32 {
        self.sessions.iter().flatten().count() as u32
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
            has_active_effects: self.needs_rendering(),
            emergency_stop_latched: self.emergency_stop_latched,
            force_test_active: self.force_test.is_some(),
            device_ready: self.device_ready,
        }
    }

    /// The effect engine of a session, for diagnostics and tests.
    pub fn session_engine(&self, session: SessionId) -> Option<&EffectEngine> {
        self.find_session(session)
            .map(|slot| &self.session(slot).engine)
    }

    // ---------------------------------------------------------------- sessions

    /// Opens a provider session (Hello on the provider pipe).
    ///
    /// Ends a running force test (StopAll barrier) once the session is
    /// admitted. Errors (no side effects): `EmergencyStopLatched`,
    /// `DeviceFull` (32 sessions), `InternalError` (identifier space
    /// exhausted). Session IDs start at 1 and are never reused within the process.
    pub fn open_session(
        &mut self,
        now: Micros,
        executable_path: Option<&str>,
    ) -> Result<SessionId, ResultCode> {
        if self.emergency_stop_latched {
            return Err(ResultCode::EmergencyStopLatched);
        }

        let index = self
            .sessions
            .iter()
            .position(Option::is_none)
            .ok_or(ResultCode::DeviceFull)?;
        let id = self.next_session_id;
        let next = id
            .get()
            .checked_add(1)
            .and_then(SessionId::new)
            .ok_or(ResultCode::InternalError)?;

        self.end_force_test(true);
        self.next_session_id = next;
        let mut engine = EffectEngine::new();
        engine.apply_runtime_settings(self.runtime_settings);
        self.sessions[index] = Some(Session {
            id,
            engine,
            last_heard: now,
            executable_path: executable_path.map(str::to_owned),
        });
        Ok(id)
    }

    /// Renews the session's owner lease (Heartbeat). Error: `SessionLost`.
    ///
    /// Every other session-scoped call with `now` renews the lease too; this
    /// one exists for the provider's idle heartbeat and for the read-only
    /// queries, which cannot renew by themselves.
    pub fn heartbeat(&mut self, now: Micros, session: SessionId) -> Result<(), ResultCode> {
        self.live_session(now, session).map(|_| ())
    }

    /// Closes a provider session (Goodbye or IPC loss): resets its effects and,
    /// when it owned the wheel, requests a StopAll barrier and releases
    /// ownership. The session is gone immediately; its pending firmware
    /// condition Stops are still delivered. Never refused for a known
    /// session. Error: `SessionLost`.
    pub fn close_session(&mut self, now: Micros, session: SessionId) -> Result<(), ResultCode> {
        let slot = self.live_session(now, session)?;
        self.session_mut(slot).engine.reset();
        if self.owner == Some(slot) {
            self.stop_all_barrier_pending = true;
            self.release_owner(slot);
        }

        self.remove_session(slot);
        Ok(())
    }

    // ----------------------------------------------------------------- effects

    /// Stores an effect (UpsertEffect). Returns the effect's handle (`handle`
    /// itself when updating).
    ///
    /// `handle == 0` creates an effect and requires `mask == ALL`. Otherwise
    /// the masked fields of `definition` are merged into the stored effect
    /// (kind and axis must not change) and the merged result is validated;
    /// unmasked fields of `definition` are ignored and need not be valid.
    /// Errors: `SessionLost`, `InvalidArgument`, `NotFound`, `DeviceFull`.
    pub fn upsert_effect(
        &mut self,
        now: Micros,
        session: SessionId,
        handle: u32,
        mask: EffectUpdateMask,
        definition: &EffectDefinition,
    ) -> Result<u32, ResultCode> {
        let slot = self.live_session(now, session)?;
        let engine = &mut self.session_mut(slot).engine;
        let effective = effective_definition(engine, handle, mask, definition)?;
        engine.upsert(handle, effective)
    }

    /// Checks what [`Self::upsert_effect`] with the same arguments would
    /// store, without storing it (ValidateEffect). Renews the lease.
    /// Errors: `SessionLost`, `InvalidArgument`, `NotFound`.
    pub fn validate_effect(
        &mut self,
        now: Micros,
        session: SessionId,
        handle: u32,
        mask: EffectUpdateMask,
        definition: &EffectDefinition,
    ) -> Result<(), ResultCode> {
        let slot = self.live_session(now, session)?;
        let engine = &self.session(slot).engine;
        engine.validate(&effective_definition(engine, handle, mask, definition)?)
    }

    /// Starts an effect (StartEffect). The first session to start an effect
    /// while the wheel is unowned claims it (see [`SettingsPolicy`]).
    ///
    /// `flags` as for [`EffectEngine::start`]. Errors, in order of checking:
    /// `EmergencyStopLatched`, `SessionLost`, `InvalidArgument`
    /// (`iterations == 0`, or the claimed profile was rejected),
    /// `OtherApplicationHasPriority`, then the engine's `NotFound`,
    /// `DeviceFull` and `InternalError`. A failed claim leaves ownership and
    /// runtime settings exactly as they were.
    pub fn start_effect(
        &mut self,
        now: Micros,
        session: SessionId,
        handle: u32,
        iterations: u32,
        flags: StartFlags,
    ) -> Result<(), ResultCode> {
        if self.emergency_stop_latched {
            return Err(ResultCode::EmergencyStopLatched);
        }

        let slot = self.live_session(now, session)?;
        if iterations == 0 {
            return Err(ResultCode::InvalidArgument);
        }

        match self.owner {
            Some(owner) if owner == slot => {
                return self
                    .session_mut(slot)
                    .engine
                    .start(now, handle, iterations, flags);
            }
            Some(_) => return Err(ResultCode::OtherApplicationHasPriority),
            None => {}
        }

        // Claim: apply the owner's profile first (the start's condition
        // parameters depend on it), and undo it if the start fails.
        let previous = (self.runtime_settings, self.range_lock);
        let path = self.session(slot).executable_path.clone();
        let profile = match self.policy.settings_for_owner(path.as_deref()) {
            Some(settings) => {
                self.admit_policy_settings(settings)
                    .map_err(|_| ResultCode::InvalidArgument)?;
                self.apply_settings(settings);
                Some(settings)
            }
            None => None,
        };

        self.owner = Some(slot);
        let result = self
            .session_mut(slot)
            .engine
            .start(now, handle, iterations, flags);
        match result {
            Ok(()) => {
                if let Some(settings) = profile {
                    self.push_event(CoordinatorEvent::ProfileSettingsApplied { settings });
                }
                self.push_event(CoordinatorEvent::OwnerChanged {
                    session: Some(session),
                    executable_path: path,
                });
            }
            Err(_) => {
                self.owner = None;
                if profile.is_some() {
                    // No engine runs a firmware condition while the wheel is
                    // unowned, so restoring emits no condition change.
                    self.apply_settings(previous.0);
                    self.range_lock = previous.1;
                }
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
        let slot = self.live_session(now, session)?;
        let result = self.session_mut(slot).engine.stop(handle);
        self.release_if_idle(slot);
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
        let slot = self.live_session(now, session)?;
        let result = self.session_mut(slot).engine.destroy(handle);
        self.release_if_idle(slot);
        result
    }

    /// Playback state of an effect (QueryEffectStatus). Does not renew the
    /// lease (no `now`). Errors: `SessionLost`, `NotFound`.
    pub fn effect_status(
        &self,
        session: SessionId,
        handle: u32,
    ) -> Result<EffectPlaybackState, ResultCode> {
        let slot = self.find_session(session).ok_or(ResultCode::SessionLost)?;
        self.session(slot)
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
        let slot = self.find_session(session).ok_or(ResultCode::SessionLost)?;
        self.session(slot)
            .engine
            .definition(handle)
            .ok_or(ResultCode::NotFound)
    }

    /// Sets the session's device gain (SetGain, `0..=10_000`).
    /// Errors: `SessionLost`, `InvalidArgument`.
    pub fn set_gain(
        &mut self,
        now: Micros,
        session: SessionId,
        gain: i32,
    ) -> Result<(), ResultCode> {
        let slot = self.live_session(now, session)?;
        self.session_mut(slot).engine.set_game_gain(gain)
    }

    /// Applies a provider device command (DeviceCommand) to the session's own effects.
    ///
    /// Continue and ActuatorsOn are refused with `EmergencyStopLatched` while
    /// latched. StopAll and Reset from the wheel's owner request a StopAll
    /// barrier and release ownership when the session becomes idle; from any
    /// other session they affect only that session's effects and produce no
    /// firmware output (a non-owner never runs a firmware condition). Pause,
    /// ActuatorsOff, StopAll and Reset are never refused for a known session.
    /// There is deliberately no provider path to Emergency Stop. Errors:
    /// `SessionLost`, `EmergencyStopLatched`.
    pub fn device_command(
        &mut self,
        now: Micros,
        session: SessionId,
        command: ProviderDeviceCommand,
    ) -> Result<(), ResultCode> {
        let slot = self.live_session(now, session)?;
        if self.emergency_stop_latched
            && matches!(
                command,
                ProviderDeviceCommand::Continue | ProviderDeviceCommand::ActuatorsOn
            )
        {
            return Err(ResultCode::EmergencyStopLatched);
        }

        let is_owner = self.owner == Some(slot);
        let engine = &mut self.session_mut(slot).engine;
        match command {
            ProviderDeviceCommand::Pause => engine.pause(now),
            ProviderDeviceCommand::Continue => engine.continue_playback(now),
            ProviderDeviceCommand::ActuatorsOn => engine.set_actuators_enabled(true),
            ProviderDeviceCommand::ActuatorsOff => engine.set_actuators_enabled(false),
            ProviderDeviceCommand::StopAll | ProviderDeviceCommand::Reset => {
                if command == ProviderDeviceCommand::StopAll {
                    engine.stop_all();
                } else {
                    engine.reset();
                }
                // The engine's own barrier flag is not used by the coordinator.
                let _ = engine.take_stop_all_barrier();
                if is_owner {
                    self.stop_all_barrier_pending = true;
                    self.release_if_idle(slot);
                }
            }
        }

        Ok(())
    }

    /// Device state for the session (QueryDeviceState). Reveals nothing about
    /// other sessions. Does not renew the lease (no `now`). Error: `SessionLost`.
    pub fn device_state(&self, session: SessionId) -> Result<ProviderDeviceState, ResultCode> {
        let slot = self.find_session(session).ok_or(ResultCode::SessionLost)?;
        let engine = &self.session(slot).engine;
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
    /// clears the range lock. Error: `InvalidArgument`.
    pub fn set_runtime_settings(&mut self, settings: RuntimeSettings) -> Result<(), ResultCode> {
        validate_runtime_settings(&settings).map_err(|_| ResultCode::InvalidArgument)?;
        self.apply_settings(settings);
        Ok(())
    }

    /// Feeds the raw steering position observed at `now` to the global range
    /// lock (soft stop). See [`Self::set_range_lock_enabled`] for the rules.
    ///
    /// Errors: `InvalidArgument` when `raw_position` is outside
    /// `0..=MAXIMUM_RAW_STEERING_POSITION` (nothing changes). While the range
    /// lock is disabled a valid position is accepted and ignored.
    pub fn observe_steering_position(
        &mut self,
        now: Micros,
        raw_position: i32,
    ) -> Result<(), ResultCode> {
        if !(0..=MAXIMUM_RAW_STEERING_POSITION).contains(&raw_position) {
            return Err(ResultCode::InvalidArgument);
        }

        if self.range_lock.enabled {
            self.range_lock.state = self
                .range_lock
                .state
                .next(self.runtime_settings.range_degrees, raw_position);
            self.range_lock.observed_at = now;
        }
        Ok(())
    }

    /// Turns the range lock (soft stop) on or off. It is off by default, and
    /// while off observed positions are ignored and no boundary force is ever
    /// produced. Turning it off while engaged releases it immediately.
    ///
    /// While on, the lock follows the raw steering position on the
    /// `0..=16_383` axis with hysteresis, only while `range_degrees < 900`:
    ///
    /// | state | engages at | releases at | `software_force` |
    /// |---|---|---|---|
    /// | low end | raw ≤ [`RANGE_LOCK_ENGAGE_LOW`](crate::RANGE_LOCK_ENGAGE_LOW) (256) | raw ≥ [`RANGE_LOCK_RELEASE_LOW`](crate::RANGE_LOCK_RELEASE_LOW) (1024) | `+boundary_force` |
    /// | high end | raw ≥ [`RANGE_LOCK_ENGAGE_HIGH`](crate::RANGE_LOCK_ENGAGE_HIGH) (16127) | raw ≤ [`RANGE_LOCK_RELEASE_HIGH`](crate::RANGE_LOCK_RELEASE_HIGH) (15359) | `−boundary_force` |
    ///
    /// While engaged the boundary force replaces the owner's software mix
    /// (clamped to ±10 000; `boundary_force` is `0..=10_000`). Sign
    /// convention: the force always pushes the wheel back towards centre.
    /// The steering axis increases to the right and a positive force turns
    /// the wheel to the right (see [`MixerSnapshot::software_force`]), so the
    /// low raw end (wheel turned fully left) produces a positive force and the
    /// high end a negative one. The legacy code had the opposite sign, which
    /// opposed rotation only under its reversed constant-force encoding
    /// (hardware observation, 2026-11-29). The corrected end-stop direction is
    /// covered by automated tests only; **unverified on hardware.**
    ///
    /// The boundary force applies with or without an owner and while the owner
    /// has paused playback (it is a safety end-stop, not a game effect). It is
    /// never applied while the owner has disabled its actuators. It is released
    /// by Emergency Stop, [`Mixer::stop_all`], [`Self::device_removed`],
    /// [`Self::clear_steering_position`], a range of 900 degrees or more, and
    /// when no position has been observed for more than
    /// [`Self::RANGE_LOCK_STALE_AFTER`] (checked on render). A
    /// `boundary_force` of zero engages the lock without producing force.
    pub fn set_range_lock_enabled(&mut self, enabled: bool) {
        self.range_lock.enabled = enabled;
        if !enabled {
            self.range_lock.release();
        }
    }

    /// Whether the range lock is turned on (see [`Self::set_range_lock_enabled`]).
    pub fn is_range_lock_enabled(&self) -> bool {
        self.range_lock.enabled
    }

    /// Current range-lock engagement.
    pub fn range_lock_state(&self) -> RangeLockState {
        self.range_lock.state
    }

    /// The steering position is no longer known (device detached, input
    /// reader stopped): releases the range lock immediately.
    pub fn clear_steering_position(&mut self) {
        self.range_lock.release();
    }

    /// Tells the coordinator whether a ready wheel is attached. Starts false.
    /// Becoming not ready ends a running force test (StopAll barrier).
    pub fn set_device_ready(&mut self, ready: bool) {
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
    /// Errors: `OtherApplicationHasPriority` (another control session holds the test),
    /// `EmergencyStopLatched`, `Conflict` (a provider session is open),
    /// `DeviceNotReady`. `Stop` is accepted while latched or without a device.
    pub fn set_force_test(
        &mut self,
        now: Micros,
        control_session: SessionId,
        direction: ForceTestDirection,
    ) -> Result<(), ResultCode> {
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
    pub fn release_control_session(&mut self, control_session: SessionId) {
        if self
            .force_test
            .is_some_and(|test| test.owner == control_session)
        {
            self.end_force_test(true);
        }
    }

    /// Latches Emergency Stop (control role only): output is inhibited, the
    /// range lock is released and the force test cleared, the owner's effects stop, a
    /// StopAll barrier is requested and ownership is released. Provider
    /// `open_session` and `start_effect` are refused until
    /// [`Self::reset_emergency_stop`].
    pub fn emergency_stop(&mut self) {
        let was_latched = self.emergency_stop_latched;
        self.emergency_stop_latched = true;
        self.stop_owner();

        if !was_latched {
            self.push_event(CoordinatorEvent::EmergencyStopChanged { latched: true });
        }
    }

    /// Clears the Emergency Stop latch. Restarts nothing.
    pub fn reset_emergency_stop(&mut self) {
        if self.emergency_stop_latched {
            self.emergency_stop_latched = false;
            self.push_event(CoordinatorEvent::EmergencyStopChanged { latched: false });
        }
    }

    /// The wheel went away: ends the force test, resets every session's effects
    /// (all handles become stale), releases ownership, clears the range lock,
    /// marks the device not ready and requests a StopAll barrier. Sessions stay open.
    pub fn device_removed(&mut self) {
        self.end_force_test(true);
        self.stop_all_barrier_pending = true;
        for session in self.sessions.iter_mut().flatten() {
            session.engine.reset();
        }

        if let Some(owner) = self.owner {
            self.release_owner(owner);
        }

        self.range_lock.release();
        self.device_ready = false;
    }

    // ---------------------------------------------------------------- internals

    fn render_inner(&mut self, now: Micros) -> MixerSnapshot {
        self.expire_owner_lease(now);
        self.expire_force_test_lease(now);
        self.expire_range_lock(now);
        if self.emergency_stop_latched {
            return MixerSnapshot {
                timestamp: now,
                ..MixerSnapshot::default()
            };
        }

        if let Some(test) = self.force_test {
            let elapsed = now.wrapping_sub(test.started_at).as_micros().max(0);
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

        let boundary = self.boundary_force();
        let Some(owner) = self.owner else {
            return MixerSnapshot {
                timestamp: now,
                software_force: boundary.unwrap_or(0),
                ..MixerSnapshot::default()
            };
        };

        let engine = &mut self.session_mut(owner).engine;
        let mut snapshot = engine.render(now);
        // The engine composed its own output (without a range lock of its own
        // in coordinator use); apply the global boundary with the same rule.
        snapshot.software_force = compose_output(
            snapshot.software_force,
            boundary,
            engine.is_paused(),
            engine.actuators_enabled(),
        );

        self.release_if_idle(owner);
        snapshot
    }

    fn pop_inner(&mut self) -> Option<ConditionSlotChange> {
        if let Some(change) = self.released.pop() {
            return Some(change);
        }

        let owner = self.owner?;
        self.session_mut(owner).engine.pop_condition_change()
    }

    /// Ends the force test, releases the range lock, stops the owner's
    /// effects, requests a StopAll barrier and releases ownership.
    fn stop_owner(&mut self) {
        self.end_force_test(true);
        self.range_lock.release();
        self.stop_all_barrier_pending = true;
        if let Some(owner) = self.owner {
            self.session_mut(owner).engine.stop_all();
            self.release_owner(owner);
        }
    }

    fn expire_owner_lease(&mut self, now: Micros) {
        let Some(owner) = self.owner else {
            return;
        };
        let session = self.session_mut(owner);
        if now.wrapping_sub(session.last_heard) <= Self::OWNER_LEASE {
            return;
        }

        let id = session.id;
        session.engine.reset();
        self.stop_all_barrier_pending = true;
        self.push_event(CoordinatorEvent::LeaseExpired { session: id });
        self.release_owner(owner);
        self.remove_session(owner);
    }

    /// Releases an engaged range lock whose last observation is stale.
    fn expire_range_lock(&mut self, now: Micros) {
        if self.range_lock.state != RangeLockState::Released
            && now.wrapping_sub(self.range_lock.observed_at) > Self::RANGE_LOCK_STALE_AFTER
        {
            self.range_lock.release();
        }
    }

    fn expire_force_test_lease(&mut self, now: Micros) {
        if self
            .force_test
            .is_some_and(|test| now.wrapping_sub(test.renewed_at) > Self::FORCE_TEST_LEASE)
        {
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

    /// The global range-lock boundary force, while engaged.
    fn boundary_force(&self) -> Option<i32> {
        self.range_lock
            .state
            .boundary_force(self.runtime_settings.boundary_force)
    }

    /// See [`Mixer::has_active_effects`].
    fn needs_rendering(&self) -> bool {
        if self.force_test.is_some() {
            return true;
        }
        if self.emergency_stop_latched {
            return false;
        }

        let owner = self.owner.map(|slot| &self.session(slot).engine);
        let owner_active = owner.is_some_and(EffectEngine::has_active_effects);
        let boundary_applies = self.boundary_force().is_some_and(|force| force != 0)
            && owner.is_none_or(EffectEngine::actuators_enabled);
        owner_active || boundary_applies
    }

    fn release_if_idle(&mut self, slot: SessionSlot) {
        if self.owner == Some(slot) && !self.session(slot).engine.has_active_effects() {
            self.release_owner(slot);
        }
    }

    /// Releases ownership: applies the unowned settings and moves the
    /// released engine's pending condition changes into `released`.
    fn release_owner(&mut self, slot: SessionSlot) {
        self.owner = None;
        if let Some(settings) = self.policy.settings_when_unowned()
            && self.admit_policy_settings(settings).is_ok()
        {
            self.apply_settings(settings);
            self.push_event(CoordinatorEvent::ProfileSettingsApplied { settings });
        }

        if let Some(session) = self.sessions[slot.0].as_mut() {
            session
                .engine
                .move_condition_changes_into(&mut self.released);
        }

        self.push_event(CoordinatorEvent::OwnerChanged {
            session: None,
            executable_path: None,
        });
    }

    /// Removes a session that is not the owner, keeping its pending
    /// condition changes for delivery.
    fn remove_session(&mut self, slot: SessionSlot) {
        debug_assert_ne!(self.owner, Some(slot));
        if let Some(mut session) = self.sessions[slot.0].take() {
            session
                .engine
                .move_condition_changes_into(&mut self.released);
        }
    }

    fn admit_policy_settings(&mut self, settings: RuntimeSettings) -> Result<(), ResultCode> {
        validate_runtime_settings(&settings).map_err(|_| ResultCode::InvalidArgument)?;
        self.policy.admit(&settings)
    }

    fn apply_settings(&mut self, settings: RuntimeSettings) {
        self.runtime_settings = settings;
        if settings.range_degrees >= 900 {
            self.range_lock.release();
        }

        for session in self.sessions.iter_mut().flatten() {
            session.engine.apply_runtime_settings(settings);
        }
    }

    fn push_event(&mut self, event: CoordinatorEvent) {
        if self.events.len() >= Self::EVENT_QUEUE_CAPACITY {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }

    fn find_session(&self, id: SessionId) -> Option<SessionSlot> {
        self.sessions
            .iter()
            .position(|session| session.as_ref().is_some_and(|session| session.id == id))
            .map(SessionSlot)
    }

    /// Finds a live session and renews its lease.
    fn live_session(&mut self, now: Micros, id: SessionId) -> Result<SessionSlot, ResultCode> {
        let slot = self.find_session(id).ok_or(ResultCode::SessionLost)?;
        self.session_mut(slot).last_heard = now;
        Ok(slot)
    }

    fn session(&self, slot: SessionSlot) -> &Session {
        match &self.sessions[slot.0] {
            Some(session) => session,
            None => unreachable!("session slot {} is empty", slot.0),
        }
    }

    fn session_mut(&mut self, slot: SessionSlot) -> &mut Session {
        match &mut self.sessions[slot.0] {
            Some(session) => session,
            None => unreachable!("session slot {} is empty", slot.0),
        }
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
    /// barrier and releases ownership (shutdown, output fault, internal
    /// failure). Non-owners never have active effects.
    fn stop_all(&mut self) {
        self.stop_owner();
    }

    fn runtime_settings(&self) -> RuntimeSettings {
        self.runtime_settings
    }

    fn is_output_inhibited(&self) -> bool {
        self.emergency_stop_latched
    }

    /// True whenever rendering is needed to keep the output correct: the
    /// force test runs, the owner has active effects, or the range lock is
    /// engaged with a non-zero boundary force that reaches the wheel (no owner,
    /// or an owner with actuators enabled). False while Emergency Stop is
    /// latched (output is forced to zero) unless the force test runs, which
    /// cannot happen while latched.
    fn has_active_effects(&self) -> bool {
        self.needs_rendering()
    }

    fn drain_events(&mut self, out: &mut Vec<CoordinatorEvent>) {
        out.extend(self.events.drain(..));
    }

    /// Delegates to [`Coordinator::observe_steering_position`]; an
    /// out-of-range position is ignored.
    fn observe_steering_position(&mut self, now: Micros, raw_position: i32) {
        let _ = Coordinator::observe_steering_position(self, now, raw_position);
    }

    /// Delegates to [`Coordinator::clear_steering_position`].
    fn clear_steering_position(&mut self) {
        Coordinator::clear_steering_position(self);
    }
}

/// The definition an upsert of `definition` with `mask` stores: a new effect
/// (`handle == 0`, which requires `mask == ALL`) or the merge into the stored
/// one. Errors: `InvalidArgument`, `NotFound`.
fn effective_definition(
    engine: &EffectEngine,
    handle: u32,
    mask: EffectUpdateMask,
    definition: &EffectDefinition,
) -> Result<EffectDefinition, ResultCode> {
    if handle == 0 {
        if mask != EffectUpdateMask::ALL {
            return Err(ResultCode::InvalidArgument);
        }
        return Ok(definition.clone());
    }

    let existing = engine.definition(handle).ok_or(ResultCode::NotFound)?;
    merge(existing, definition, mask).ok_or(ResultCode::InvalidArgument)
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
