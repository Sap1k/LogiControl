// SPDX-License-Identifier: GPL-3.0-or-later

//! The control plane: runtime settings, the range lock (soft stop), device
//! readiness, the force test and Emergency Stop.

use super::{Coordinator, ForceTest};
use crate::api::CoordinatorEvent;
use crate::range_lock::{MAXIMUM_RAW_STEERING_POSITION, RangeLockState};
use logicontrol_common::{Micros, SessionId};
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::validate::validate_runtime_settings;
use logicontrol_protocol::{ForceTestDirection, RuntimeSettings};

impl Coordinator {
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
    /// the wheel to the right (see [`MixerSnapshot::software_force`](crate::MixerSnapshot::software_force)), so the
    /// low raw end (wheel turned fully left) produces a positive force and the
    /// high end a negative one. The legacy code had the opposite sign, which
    /// opposed rotation only under its reversed constant-force encoding
    /// (hardware observation, 2026-11-29). The corrected end-stop direction is
    /// covered by automated tests only; **unverified on hardware.**
    ///
    /// The boundary force applies with or without an owner and while the owner
    /// has paused playback (it is a safety end-stop, not a game effect). It is
    /// never applied while the owner has disabled its actuators. It is released
    /// by Emergency Stop, [`Mixer::stop_all`](crate::Mixer::stop_all), [`Self::device_removed`],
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
}
