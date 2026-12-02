// SPDX-License-Identifier: GPL-3.0-or-later

//! One provider session's force-feedback effects.
//!
//! Rewritten from the legacy `EffectEngine.cs`. The force arithmetic (integer
//! widths, truncating division, wrapping casts, waveform formulas, clamping) is
//! the legacy arithmetic, unchanged: those values reach the wheel and were
//! validated on hardware. The state handling around it is new; the legacy
//! engine traces in `fixtures/legacy/engine_traces` are still replayed, with
//! every deliberate difference listed in `tests/legacy_traces.rs`.
//!
//! # Playback model
//!
//! An effect is [`Downloaded`](EffectPlaybackState::Downloaded),
//! [`Stopped`](EffectPlaybackState::Stopped),
//! [`Completed`](EffectPlaybackState::Completed) or *active*. An active effect
//! carries its start time and iteration count and is delayed or playing; while
//! the engine is paused every active effect reports
//! [`Paused`](EffectPlaybackState::Paused), including one started during the
//! pause.
//!
//! Effect time runs on its own timeline that stands still while the engine is
//! paused (`effect time = now - total paused time`). An effect started during a
//! pause therefore starts its clock (and its start delay) when playback
//! continues, exactly like an effect that was already playing resumes where it
//! stopped.
//!
//! A firmware condition slot runs if and only if its effect is active and
//! playing (its start delay has elapsed), the actuators are enabled and the
//! engine is not paused. Every state change re-evaluates that rule and emits
//! the Start or Stop that makes the firmware match.
//!
//! # Allocation
//!
//! Effect slots, condition slots and the condition-change queue are fixed
//! capacity and allocated once in [`EffectEngine::new`]. Only
//! [`EffectEngine::upsert`] allocates (it stores the effect definition, whose
//! custom-force samples live in a `Vec`). [`EffectEngine::render`],
//! [`EffectEngine::pop_condition_change`] and
//! [`EffectEngine::take_stop_all_barrier`] never allocate.
//!
//! # Condition-change queue
//!
//! Firmware condition changes (Start/Update/Stop for the three firmware
//! condition slots) are queued for the output stage and coalesced per slot
//! (see `condition_queue.rs`): at most one Stop followed by at most one
//! Start/Update per slot is pending, so the queue holds at most six changes,
//! can never overflow, and no operation is ever refused because of it. The
//! legacy engine held 63 entries and threw when a 64th was added.

use crate::api::{ConditionChange, ConditionSlotChange, MixerSnapshot};
use crate::condition_queue::ConditionQueue;
use crate::sine_table::{SINE_TABLE, SINE_TABLE_BITS};
use logicontrol_common::Micros;
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::validate::{
    MAXIMUM_EFFECTS_PER_SESSION, validate_effect, validate_runtime_settings,
};
use logicontrol_protocol::{
    ConditionKind, ConditionParameters, EffectCommon, EffectDefinition, EffectParameters,
    EffectPlaybackState, RuntimeSettings, Waveform,
};

/// Lowest raw steering position (on the `0..=16_383` axis) that engages the left range lock.
pub const RANGE_LOCK_ENGAGE_LOW: i32 = 256;
/// Raw position at or above which an engaged left range lock releases.
pub const RANGE_LOCK_RELEASE_LOW: i32 = 1_024;
/// Raw position at or above which the right range lock engages.
pub const RANGE_LOCK_ENGAGE_HIGH: i32 = 16_127;
/// Raw position at or below which an engaged right range lock releases.
pub const RANGE_LOCK_RELEASE_HIGH: i32 = 15_359;
/// Largest raw steering position.
pub const MAXIMUM_RAW_STEERING_POSITION: i32 = 16_383;

/// Number of firmware condition slots (wire slots 1..=3).
pub const CONDITION_SLOT_COUNT: usize = 3;

/// `v * g / 10_000` in 64-bit arithmetic, truncating toward zero (legacy `Scale`).
#[inline]
pub(crate) fn scale(value: i64, gain: i32) -> i64 {
    value.wrapping_mul(i64::from(gain)) / 10_000
}

/// Engagement of the range lock (soft stop), which follows the raw steering
/// position with hysteresis (see the `RANGE_LOCK_*` constants).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
pub enum RangeLockState {
    /// No end stop is engaged; no boundary force.
    #[default]
    Released,
    /// The low raw end (wheel turned fully left) is engaged:
    /// `+boundary_force` pushes the wheel back to the right.
    LowEndEngaged,
    /// The high raw end (wheel turned fully right) is engaged:
    /// `-boundary_force` pushes the wheel back to the left.
    HighEndEngaged,
}

impl RangeLockState {
    /// The state after observing `raw_position` (`0..=16_383`) with the
    /// wheel's `range_degrees`. Shared by the engine and the coordinator.
    /// A range of 900 degrees or more never engages.
    pub(crate) fn next(self, range_degrees: i32, raw_position: i32) -> Self {
        if range_degrees >= 900 {
            return Self::Released;
        }

        match self {
            Self::Released if raw_position <= RANGE_LOCK_ENGAGE_LOW => Self::LowEndEngaged,
            Self::Released if raw_position >= RANGE_LOCK_ENGAGE_HIGH => Self::HighEndEngaged,
            Self::LowEndEngaged if raw_position >= RANGE_LOCK_RELEASE_LOW => Self::Released,
            Self::HighEndEngaged if raw_position <= RANGE_LOCK_RELEASE_HIGH => Self::Released,
            state => state,
        }
    }

    /// The end-stop force for this state, `-10_000..=10_000`; `None` while
    /// released. Shared by the engine and the coordinator.
    ///
    /// The force always pushes the wheel back towards centre. The steering
    /// axis increases to the right and a positive force turns the wheel to
    /// the right, so the low raw end produces `+boundary_force` and the high
    /// raw end `-boundary_force`, clamped to ±10 000. The legacy code had the
    /// opposite sign, which only opposed rotation under its reversed
    /// constant-force encoding (hardware observation, 2026-11-29).
    pub(crate) fn boundary_force(self, boundary_force: i32) -> Option<i32> {
        match self {
            Self::Released => None,
            Self::LowEndEngaged => Some(boundary_force.clamp(-10_000, 10_000)),
            Self::HighEndEngaged => Some(boundary_force.saturating_neg().clamp(-10_000, 10_000)),
        }
    }
}

/// The one rule for what a session's mix sends to the wheel, shared by the
/// engine and the coordinator.
///
/// - Actuators off: nothing at all, not even the range-lock boundary force.
/// - Range lock engaged (`boundary` is `Some`): the boundary force. It is a
///   safety end-stop, not a game effect, so it stays in force while the game
///   has paused playback.
/// - Paused: nothing (game effects are frozen).
/// - Otherwise the game's software mix.
pub(crate) fn compose_output(
    game_force: i32,
    boundary: Option<i32>,
    paused: bool,
    actuators_enabled: bool,
) -> i32 {
    match (actuators_enabled, boundary) {
        (false, _) => 0,
        (true, Some(boundary)) => boundary,
        (true, None) if paused => 0,
        (true, None) => game_force,
    }
}

/// Where an active effect is on its timeline.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum Phase {
    /// Waiting for its start delay.
    Delayed,
    /// Past its start delay (set when started without delay, or by the first
    /// render at or after the start time).
    Playing,
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum Playback {
    Downloaded,
    Stopped,
    Completed,
    Active {
        /// Start time on the effect timeline (start delay included).
        start: i64,
        /// At least 1.
        iterations: u32,
        phase: Phase,
    },
}

impl Playback {
    fn is_active(self) -> bool {
        matches!(self, Self::Active { .. })
    }
}

/// A firmware condition slot reserved by an effect.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
struct SlotBinding {
    /// Zero-based firmware condition slot, `0..3`.
    slot: u8,
    /// True while the firmware has been told to run it (a Start was queued
    /// and no Stop since).
    running: bool,
}

#[derive(Clone, Debug)]
struct Entry {
    handle: u32,
    definition: EffectDefinition,
    playback: Playback,
    condition: Option<SlotBinding>,
}

impl Entry {
    fn is_condition(&self) -> bool {
        matches!(self.definition.parameters, EffectParameters::Condition(_))
    }
}

/// One provider session's effects: 16 effect slots, software mixing of
/// constant/ramp/periodic/custom effects into one force value, and three
/// firmware condition slots.
///
/// The engine never reads a clock: every time-dependent method takes `now`.
#[derive(Clone, Debug)]
pub struct EffectEngine {
    entries: [Option<Entry>; MAXIMUM_EFFECTS_PER_SESSION],
    /// Index into `entries` of the effect owning each condition slot.
    condition_owners: [Option<usize>; CONDITION_SLOT_COUNT],
    condition_queue: ConditionQueue,
    next_handle: u32,
    settings: RuntimeSettings,
    game_gain: i32,
    /// Real time at which playback was paused, while paused.
    paused_at: Option<i64>,
    /// Total paused time: effect time is `now - time_offset` (wrapping).
    time_offset: i64,
    actuators_enabled: bool,
    unclamped_peak: i64,
    clipped_ticks: u64,
    rendered_ticks: u64,
    range_lock: RangeLockState,
    stop_all_barrier_pending: bool,
}

impl Default for EffectEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl EffectEngine {
    /// Effect slots per session.
    pub const EFFECT_CAPACITY: usize = MAXIMUM_EFFECTS_PER_SESSION;
    /// Retained for API compatibility; no longer used. The condition queue
    /// coalesces per slot, holds at most six changes and never refuses an
    /// operation.
    pub const CONDITION_QUEUE_ADMISSION_LIMIT: usize = 63;
    /// Retained for API compatibility; no longer used (see
    /// [`Self::CONDITION_QUEUE_ADMISSION_LIMIT`]).
    pub const CONDITION_QUEUE_RESERVE: usize = 17;

    /// Creates an engine with default runtime settings, game gain 10 000,
    /// actuators enabled and not paused.
    pub fn new() -> Self {
        Self {
            entries: [const { None }; MAXIMUM_EFFECTS_PER_SESSION],
            condition_owners: [None; CONDITION_SLOT_COUNT],
            condition_queue: ConditionQueue::new(),
            next_handle: 1,
            settings: RuntimeSettings::DEFAULT,
            game_gain: 10_000,
            paused_at: None,
            time_offset: 0,
            actuators_enabled: true,
            unclamped_peak: 0,
            clipped_ticks: 0,
            rendered_ticks: 0,
            range_lock: RangeLockState::Released,
            stop_all_barrier_pending: false,
        }
    }

    /// Current runtime settings (gains on the `0..=10_000` scale).
    pub fn settings(&self) -> RuntimeSettings {
        self.settings
    }

    /// Device gain set by the game (`0..=10_000`).
    pub fn game_gain(&self) -> i32 {
        self.game_gain
    }

    /// True between [`Self::pause`] and [`Self::continue_playback`]; effect time is frozen.
    pub fn is_paused(&self) -> bool {
        self.paused_at.is_some()
    }

    /// False after the game disabled the actuators: output is zero (including
    /// the range-lock boundary force) and firmware conditions are stopped, but
    /// effect time keeps running.
    pub fn actuators_enabled(&self) -> bool {
        self.actuators_enabled
    }

    /// Number of downloaded (created and not destroyed) effects, `0..=16`.
    pub fn downloaded_effect_count(&self) -> u32 {
        self.entries.iter().flatten().count() as u32
    }

    /// Number of condition changes waiting for [`Self::pop_condition_change`],
    /// `0..=6` (at most one Stop and one Start/Update per slot).
    pub fn pending_condition_changes(&self) -> usize {
        self.condition_queue.len()
    }

    /// True while any effect is delayed, playing or paused.
    pub fn has_active_effects(&self) -> bool {
        self.entries
            .iter()
            .flatten()
            .any(|entry| entry.playback.is_active())
    }

    /// Validates a complete definition without changing state.
    pub fn validate(&self, definition: &EffectDefinition) -> Result<(), ResultCode> {
        validate_effect(definition).map_err(|_| ResultCode::InvalidArgument)
    }

    /// Creates (`handle == 0`) or replaces an effect. Returns the effect's handle.
    ///
    /// With `validate_only` the definition is only validated and `handle` is
    /// returned unchanged. Replacing a started firmware condition queues an
    /// Update. Errors: `InvalidArgument` (invalid definition, or a replacement
    /// of a different kind: a DirectInput effect's type is fixed for its
    /// lifetime), `DeviceFull` (16 effects exist), `NotFound` (stale handle).
    pub fn upsert(
        &mut self,
        handle: u32,
        definition: EffectDefinition,
        validate_only: bool,
    ) -> Result<u32, ResultCode> {
        self.validate(&definition)?;
        if validate_only {
            return Ok(handle);
        }

        if handle == 0 {
            let free = self
                .entries
                .iter()
                .position(Option::is_none)
                .ok_or(ResultCode::DeviceFull)?;
            let new_handle = self.allocate_handle()?;
            self.entries[free] = Some(Entry {
                handle: new_handle,
                definition,
                playback: Playback::Downloaded,
                condition: None,
            });
            return Ok(new_handle);
        }

        let index = self.find_entry(handle).ok_or(ResultCode::NotFound)?;
        let entry = self.entries[index].as_mut().ok_or(ResultCode::NotFound)?;
        if entry.definition.kind() != definition.kind() {
            return Err(ResultCode::InvalidArgument);
        }

        entry.definition = definition;
        if entry.condition.is_some_and(|binding| binding.running) {
            self.queue_condition(index, ConditionChange::Update);
        }

        Ok(handle)
    }

    /// Starts (or restarts) an effect at `now`.
    ///
    /// `iterations == 0` is treated as 1 (legacy engine behaviour). With
    /// `restart == false` an effect that is already delayed, playing or paused
    /// is left alone. With `solo` every effect is stopped first (and a StopAll
    /// barrier requested). While paused the effect is queued to start when
    /// playback continues: its clock and start delay begin then.
    /// Errors (nothing changed): `NotFound`, `DeviceFull` (no free condition
    /// slot), `InternalError` (start time overflow).
    pub fn start(
        &mut self,
        now: Micros,
        handle: u32,
        iterations: u32,
        solo: bool,
        restart: bool,
    ) -> Result<(), ResultCode> {
        let index = self.find_entry(handle).ok_or(ResultCode::NotFound)?;
        let entry = self.entries[index].as_ref().ok_or(ResultCode::NotFound)?;
        if !restart && entry.playback.is_active() {
            return Ok(());
        }

        let start_delay = entry.definition.common.start_delay_us;
        // Legacy: `checked(now + StartDelayMicroseconds)` threw OverflowException.
        let start = self
            .effect_time(now)
            .checked_add(i64::from(start_delay))
            .ok_or(ResultCode::InternalError)?;
        let needs_slot = entry.is_condition() && (solo || entry.condition.is_none());
        if needs_slot && !solo && self.free_condition_slot().is_none() {
            return Err(ResultCode::DeviceFull);
        }

        if solo {
            // Frees every condition slot, so the allocation below succeeds.
            self.stop_all();
        }

        if needs_slot {
            let slot = self.free_condition_slot().ok_or(ResultCode::DeviceFull)?;
            self.condition_owners[slot] = Some(index);
            if let Some(entry) = self.entries[index].as_mut() {
                entry.condition = Some(SlotBinding {
                    slot: slot as u8,
                    running: false,
                });
            }
        }

        if let Some(entry) = self.entries[index].as_mut() {
            entry.playback = Playback::Active {
                start,
                iterations: iterations.max(1),
                phase: if start_delay == 0 {
                    Phase::Playing
                } else {
                    Phase::Delayed
                },
            };
        }
        self.sync_condition(index);
        Ok(())
    }

    /// Stops an effect and releases its condition slot. Never refused.
    pub fn stop(&mut self, handle: u32) -> Result<(), ResultCode> {
        let index = self.find_entry(handle).ok_or(ResultCode::NotFound)?;
        self.finish_entry(index, Playback::Stopped);
        Ok(())
    }

    /// Stops and removes an effect. Never refused.
    pub fn destroy(&mut self, handle: u32) -> Result<(), ResultCode> {
        let index = self.find_entry(handle).ok_or(ResultCode::NotFound)?;
        self.finish_entry(index, Playback::Stopped);
        self.entries[index] = None;
        Ok(())
    }

    /// Stops every effect (downloads are kept) and requests a StopAll barrier.
    pub fn stop_all(&mut self) {
        self.stop_all_barrier_pending = true;
        for index in 0..self.entries.len() {
            if self.entries[index].is_some() {
                self.finish_entry(index, Playback::Stopped);
            }
        }
    }

    /// Stops every effect, requests a StopAll barrier and destroys every effect.
    pub fn reset(&mut self) {
        self.stop_all();
        self.entries.fill(None);
    }

    /// Pauses playback at `now`: effect time freezes and running firmware
    /// conditions stop. Never refused.
    pub fn pause(&mut self, now: Micros) {
        if self.paused_at.is_some() {
            return;
        }

        self.paused_at = Some(now.as_micros());
        self.sync_all_conditions();
    }

    /// Continues after [`Self::pause`]; effect time resumes where it stopped,
    /// and effects started during the pause begin now. Never refused.
    pub fn continue_playback(&mut self, now: Micros) -> Result<(), ResultCode> {
        let Some(paused_at) = self.paused_at.take() else {
            return Ok(());
        };

        self.time_offset = self
            .time_offset
            .wrapping_add(now.as_micros().wrapping_sub(paused_at));
        self.sync_all_conditions();
        Ok(())
    }

    /// Enables or disables the actuators, stopping or restarting firmware
    /// conditions accordingly. Never refused.
    pub fn set_actuators_enabled(&mut self, enabled: bool) -> Result<(), ResultCode> {
        if self.actuators_enabled != enabled {
            self.actuators_enabled = enabled;
            self.sync_all_conditions();
        }
        Ok(())
    }

    /// Sets the game's device gain (`0..=10_000`, else `InvalidArgument`) and
    /// refreshes running firmware conditions.
    pub fn set_game_gain(&mut self, gain: i32) -> Result<(), ResultCode> {
        if !(0..=10_000).contains(&gain) {
            return Err(ResultCode::InvalidArgument);
        }

        self.game_gain = gain;
        self.refresh_running_conditions();
        Ok(())
    }

    /// Replaces the runtime settings (validated, else `InvalidArgument`) and
    /// refreshes running firmware conditions. A range of 900 degrees or more
    /// clears the range lock.
    pub fn set_runtime_settings(&mut self, settings: RuntimeSettings) -> Result<(), ResultCode> {
        validate_runtime_settings(&settings).map_err(|_| ResultCode::InvalidArgument)?;
        self.apply_runtime_settings(settings);
        Ok(())
    }

    /// Applies already-validated settings.
    pub(crate) fn apply_runtime_settings(&mut self, settings: RuntimeSettings) {
        self.settings = settings;
        if settings.range_degrees >= 900 {
            self.range_lock = RangeLockState::Released;
        }

        self.refresh_running_conditions();
    }

    /// Feeds the raw steering position (`0..=16_383`, else `InvalidArgument`)
    /// to the range-lock state machine.
    pub fn observe_steering_position(&mut self, raw_position: i32) -> Result<(), ResultCode> {
        if !(0..=MAXIMUM_RAW_STEERING_POSITION).contains(&raw_position) {
            return Err(ResultCode::InvalidArgument);
        }

        self.range_lock = self
            .range_lock
            .next(self.settings.range_degrees, raw_position);
        Ok(())
    }

    /// Playback state of an effect, or `None` for an unknown handle.
    pub fn state(&self, handle: u32) -> Option<EffectPlaybackState> {
        let entry = self.entries[self.find_entry(handle)?].as_ref()?;
        Some(match entry.playback {
            Playback::Downloaded => EffectPlaybackState::Downloaded,
            Playback::Stopped => EffectPlaybackState::Stopped,
            Playback::Completed => EffectPlaybackState::Completed,
            Playback::Active { .. } if self.is_paused() => EffectPlaybackState::Paused,
            Playback::Active {
                phase: Phase::Delayed,
                ..
            } => EffectPlaybackState::Delayed,
            Playback::Active {
                phase: Phase::Playing,
                ..
            } => EffectPlaybackState::Playing,
        })
    }

    /// Stored definition of an effect, or `None` for an unknown handle.
    pub fn definition(&self, handle: u32) -> Option<&EffectDefinition> {
        self.entries[self.find_entry(handle)?]
            .as_ref()
            .map(|entry| &entry.definition)
    }

    /// Advances playback to `now` (frozen at the pause time while paused) and
    /// returns the output force (see `compose_output`). Never allocates.
    pub fn render(&mut self, now: Micros) -> MixerSnapshot {
        let paused = self.is_paused();
        let timestamp = self.paused_at.unwrap_or(now.as_micros());
        let effect_now = self.effect_time(now);
        let mut mixed: i64 = 0;
        let mut active: u32 = 0;
        let mut condition_mask: u8 = 0;

        for index in 0..self.entries.len() {
            let Some(entry) = self.entries[index].as_mut() else {
                continue;
            };
            let Playback::Active {
                start,
                iterations,
                ref mut phase,
            } = entry.playback
            else {
                continue;
            };

            active += 1;
            let slot = entry.condition.map(|binding| binding.slot);
            if let Some(slot) = slot {
                condition_mask |= 1 << slot;
            }

            if paused || effect_now < start {
                continue;
            }

            if *phase == Phase::Delayed {
                *phase = Phase::Playing;
                self.sync_condition(index);
            }

            let elapsed = effect_now.wrapping_sub(start);
            let Some(entry) = self.entries[index].as_ref() else {
                continue;
            };
            let duration = entry.definition.common.duration_us;
            if duration != EffectCommon::INFINITE_DURATION {
                let total = u64::from(duration) * u64::from(iterations);
                if elapsed as u64 >= total {
                    self.finish_entry(index, Playback::Completed);
                    active -= 1;
                    if let Some(slot) = slot {
                        condition_mask &= !(1 << slot);
                    }

                    continue;
                }
            }

            if slot.is_some() {
                continue;
            }

            mixed = mixed.wrapping_add(self.evaluate_software(&entry.definition, elapsed));
        }

        let scaled = scale(scale(mixed, self.game_gain), self.settings.master_gain);
        let magnitude = i64::try_from(scaled.unsigned_abs()).unwrap_or(i64::MAX);
        self.unclamped_peak = self.unclamped_peak.max(magnitude);
        if !(-10_000..=10_000).contains(&scaled) {
            self.clipped_ticks = self.clipped_ticks.wrapping_add(1);
        }

        self.rendered_ticks = self.rendered_ticks.wrapping_add(1);
        let output = compose_output(
            scaled.clamp(-10_000, 10_000) as i32,
            self.boundary_force(),
            paused,
            self.actuators_enabled,
        );

        MixerSnapshot {
            timestamp: Micros(timestamp),
            software_force: output,
            active_effect_count: active,
            condition_slot_mask: condition_mask,
            unclamped_peak: self.unclamped_peak,
            clipped_ticks: self.clipped_ticks,
            rendered_ticks: self.rendered_ticks,
        }
    }

    /// Pops the oldest pending firmware condition change. Never allocates.
    pub fn pop_condition_change(&mut self) -> Option<ConditionSlotChange> {
        self.condition_queue.pop()
    }

    /// Returns true once after [`Self::stop_all`] or [`Self::reset`] (including a solo start).
    pub fn take_stop_all_barrier(&mut self) -> bool {
        std::mem::take(&mut self.stop_all_barrier_pending)
    }

    /// Moves every pending condition change into `target` (used by the
    /// coordinator when this engine stops owning the wheel).
    pub(crate) fn move_condition_changes_into(&mut self, target: &mut ConditionQueue) {
        self.condition_queue.move_into(target);
    }

    /// The engine's own range-lock boundary force, while engaged.
    fn boundary_force(&self) -> Option<i32> {
        self.range_lock.boundary_force(self.settings.boundary_force)
    }

    /// True while rendering can produce output: an active effect, or an
    /// engaged range lock whose boundary force reaches the wheel.
    fn needs_rendering(&self) -> bool {
        self.has_active_effects()
            || self.actuators_enabled && self.boundary_force().is_some_and(|force| force != 0)
    }

    /// Current time on the effect timeline (frozen while paused).
    fn effect_time(&self, now: Micros) -> i64 {
        self.paused_at
            .unwrap_or(now.as_micros())
            .wrapping_sub(self.time_offset)
    }

    fn evaluate_software(&self, definition: &EffectDefinition, elapsed: i64) -> i64 {
        let common = &definition.common;
        let mut local = elapsed;
        if common.duration_us != EffectCommon::INFINITE_DURATION && common.duration_us > 0 {
            local %= i64::from(common.duration_us);
        }

        if common.sample_period_us > 0 {
            let period = i64::from(common.sample_period_us);
            local = local / period * period;
        }

        let raw = match &definition.parameters {
            EffectParameters::Constant { magnitude } => i64::from(*magnitude),
            EffectParameters::Ramp { start, end } => evaluate_ramp(common, *start, *end, local),
            EffectParameters::Periodic {
                waveform,
                magnitude,
                offset,
                phase,
                period_us,
            } => evaluate_periodic(*waveform, *magnitude, *offset, *phase, *period_us, local),
            EffectParameters::Custom { samples } => evaluate_custom(common, samples, local),
            EffectParameters::Condition(_) => 0,
        };

        let mut raw = scale(raw, envelope_level(common, local));
        raw = scale(raw, common.gain);
        raw = scale(raw, common.direction);
        if matches!(
            definition.parameters,
            EffectParameters::Periodic { .. } | EffectParameters::Custom { .. }
        ) {
            raw = scale(raw, self.settings.periodic_gain);
        }

        raw
    }

    /// Ends an effect's playback (`Stopped` or `Completed`) and releases its
    /// condition slot, stopping the firmware condition if it was running.
    fn finish_entry(&mut self, index: usize, outcome: Playback) {
        let Some(entry) = self.entries[index].as_mut() else {
            return;
        };
        entry.playback = outcome;
        self.sync_condition(index);
        let Some(entry) = self.entries[index].as_mut() else {
            return;
        };
        if let Some(binding) = entry.condition.take() {
            self.condition_owners[usize::from(binding.slot)] = None;
        }
    }

    /// Whether the effect's firmware condition must run now.
    fn condition_should_run(&self, entry: &Entry) -> bool {
        matches!(
            entry.playback,
            Playback::Active {
                phase: Phase::Playing,
                ..
            }
        ) && self.actuators_enabled
            && !self.is_paused()
    }

    /// Emits the Start or Stop that makes the firmware slot of `index` match
    /// [`Self::condition_should_run`].
    fn sync_condition(&mut self, index: usize) {
        let Some(entry) = self.entries[index].as_ref() else {
            return;
        };
        let Some(binding) = entry.condition else {
            return;
        };
        let should_run = self.condition_should_run(entry);
        if should_run == binding.running {
            return;
        }

        if should_run {
            self.queue_condition(index, ConditionChange::Start);
        } else {
            self.queue_condition_stop(index);
        }
        if let Some(binding) = self.entries[index]
            .as_mut()
            .and_then(|entry| entry.condition.as_mut())
        {
            binding.running = should_run;
        }
    }

    fn sync_all_conditions(&mut self) {
        for index in 0..self.entries.len() {
            self.sync_condition(index);
        }
    }

    /// Queues an Update for every running firmware condition.
    fn refresh_running_conditions(&mut self) {
        for index in 0..self.entries.len() {
            let running = self.entries[index]
                .as_ref()
                .and_then(|entry| entry.condition)
                .is_some_and(|binding| binding.running);
            if running {
                self.queue_condition(index, ConditionChange::Update);
            }
        }
    }

    /// Queues a Start or Update (`make`) with the effect's current scaled
    /// parameters for the condition slot bound to `index`.
    fn queue_condition(&mut self, index: usize, make: fn(ConditionParameters) -> ConditionChange) {
        let Some(entry) = self.entries[index].as_ref() else {
            return;
        };
        // Only condition effects are ever bound to a slot.
        let (Some(binding), EffectParameters::Condition(condition)) =
            (entry.condition, &entry.definition.parameters)
        else {
            return;
        };
        let change = make(self.prepare_condition(&entry.definition.common, condition));
        self.condition_queue.push(ConditionSlotChange {
            change,
            slot: binding.slot,
            handle: entry.handle,
        });
    }

    /// Queues a Stop for the condition slot bound to `index`.
    fn queue_condition_stop(&mut self, index: usize) {
        let Some(entry) = self.entries[index].as_ref() else {
            return;
        };
        let Some(binding) = entry.condition else {
            return;
        };
        self.condition_queue.push(ConditionSlotChange {
            change: ConditionChange::Stop,
            slot: binding.slot,
            handle: entry.handle,
        });
    }

    /// Scales condition parameters by the effect gain, game gain and master
    /// gain (into the coefficients) and additionally by the per-class gain
    /// (into the saturations).
    ///
    /// The effect's direction contributes only its magnitude. A condition
    /// acts along the steering axis whatever direction the game supplies, so
    /// a negative direction must not flip the coefficient signs: that would
    /// turn a centring spring into one that pushes away from centre. The
    /// first implementation did flip them; new-lg4ff, the reference for the
    /// wheel protocol, does not use the direction for conditions at all.
    fn prepare_condition(
        &self,
        common: &EffectCommon,
        condition: &ConditionParameters,
    ) -> ConditionParameters {
        let class_gain = match condition.kind {
            ConditionKind::Spring => self.settings.spring_gain,
            ConditionKind::Friction => self.settings.friction_gain,
            ConditionKind::Damper | ConditionKind::Inertia => self.settings.damper_gain,
        };
        let mut signed_gain = i64::from(common.direction);
        signed_gain = scale(signed_gain, common.gain);
        signed_gain = scale(signed_gain, self.game_gain);
        signed_gain = scale(signed_gain, self.settings.master_gain);
        let response_gain = signed_gain.unsigned_abs() as i32;
        let saturation_gain = scale(i64::from(response_gain), class_gain) as i32;
        ConditionParameters {
            kind: condition.kind,
            offset: condition.offset,
            positive_coefficient: scale(i64::from(condition.positive_coefficient), response_gain)
                as i32,
            negative_coefficient: scale(i64::from(condition.negative_coefficient), response_gain)
                as i32,
            positive_saturation: scale(i64::from(condition.positive_saturation), saturation_gain)
                as i32,
            negative_saturation: scale(i64::from(condition.negative_saturation), saturation_gain)
                as i32,
            dead_band: condition.dead_band,
        }
    }

    fn free_condition_slot(&self) -> Option<usize> {
        self.condition_owners.iter().position(Option::is_none)
    }

    fn find_entry(&self, handle: u32) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.as_ref().is_some_and(|entry| entry.handle == handle))
    }

    fn allocate_handle(&mut self) -> Result<u32, ResultCode> {
        let first = self.next_handle;
        loop {
            let candidate = self.next_handle;
            self.next_handle = self.next_handle.wrapping_add(1);
            if self.next_handle == 0 {
                self.next_handle = 1;
            }

            if candidate != 0 && self.find_entry(candidate).is_none() {
                return Ok(candidate);
            }

            if self.next_handle == first {
                // Unreachable with 16 slots and 2^32 - 1 handles; the legacy code threw.
                return Err(ResultCode::InternalError);
            }
        }
    }
}

/// A standalone engine can drive the runtime directly (legacy `EffectEngine`
/// implemented `IRuntimeMixer`). It never inhibits output and emits no events.
impl crate::api::Mixer for EffectEngine {
    fn render(&mut self, now: Micros) -> MixerSnapshot {
        EffectEngine::render(self, now)
    }

    fn pop_condition_change(&mut self) -> Option<ConditionSlotChange> {
        EffectEngine::pop_condition_change(self)
    }

    fn take_stop_all_barrier(&mut self) -> bool {
        EffectEngine::take_stop_all_barrier(self)
    }

    fn stop_all(&mut self, _now: Micros) {
        EffectEngine::stop_all(self);
    }

    fn runtime_settings(&self) -> RuntimeSettings {
        self.settings
    }

    fn is_output_inhibited(&self) -> bool {
        false
    }

    /// Active effects, or an engaged range lock whose boundary force reaches
    /// the wheel.
    fn has_active_effects(&self) -> bool {
        self.needs_rendering()
    }

    fn drain_events(&mut self, _out: &mut Vec<crate::api::CoordinatorEvent>) {}

    /// Delegates to [`EffectEngine::observe_steering_position`] (out-of-range
    /// positions are ignored). The standalone engine's range lock is the
    /// legacy one: always enabled and without the coordinator's staleness
    /// timeout. The coordinator never feeds its session engines.
    fn observe_steering_position(&mut self, _now: Micros, raw_position: i32) {
        let _ = EffectEngine::observe_steering_position(self, raw_position);
    }
}

fn evaluate_ramp(common: &EffectCommon, start: i32, end: i32, local: i64) -> i64 {
    let duration = common.duration_us;
    if duration == 0 || duration == EffectCommon::INFINITE_DURATION {
        return i64::from(start);
    }

    i64::from(start) + (i64::from(end) - i64::from(start)).wrapping_mul(local) / i64::from(duration)
}

fn evaluate_periodic(
    waveform: Waveform,
    magnitude: i32,
    offset: i32,
    phase_hundredths: u32,
    period_us: u32,
    local: i64,
) -> i64 {
    if period_us == 0 {
        // Rejected by validation; guard against division by zero regardless.
        return i64::from(offset);
    }

    let period = u64::from(period_us);
    let mut phase = (u64::from(phase_hundredths % 36_000) << 32) / 36_000;
    let cycle = (local as u64) % period;
    phase = phase.wrapping_add((cycle << 32) / period);
    let turn = phase as u32;
    let unit: i64 = match waveform {
        Waveform::Square => {
            if turn < 0x8000_0000 {
                32_767
            } else {
                -32_767
            }
        }
        Waveform::Sine => i64::from(SINE_TABLE[(turn >> (32 - SINE_TABLE_BITS)) as usize]),
        Waveform::Triangle => i64::from(triangle(turn)),
        Waveform::SawtoothUp => i64::from(turn >> 16) * 65_534 / 65_535 - 32_767,
        Waveform::SawtoothDown => 32_767 - i64::from(turn >> 16) * 65_534 / 65_535,
    };
    // The legacy code cast the sawtooth result to `int`; it always fits.
    i64::from(offset) + i64::from(magnitude) * unit / 32_767
}

fn triangle(turn: u32) -> i32 {
    let quadrant = turn >> 30;
    let within = (turn >> 15) & 0x7FFF;
    let ramp = (within * 32_767 / 0x8000) as i32;
    match quadrant {
        0 => 32_767 - ramp,
        1 => -ramp,
        2 => -32_767 + ramp,
        _ => ramp,
    }
}

fn evaluate_custom(common: &EffectCommon, samples: &[i32], local: i64) -> i64 {
    if samples.is_empty() {
        // Rejected by validation; guard against division by zero regardless.
        return 0;
    }

    let count = samples.len() as u32;
    let mut sample_period = common.sample_period_us;
    if sample_period == 0 {
        let duration = common.duration_us;
        sample_period = if duration == 0 || duration == EffectCommon::INFINITE_DURATION {
            1
        } else {
            (duration / count).max(1)
        };
    }

    let index = ((local as u64) / u64::from(sample_period) % u64::from(count)) as usize;
    samples.get(index).copied().map_or(0, i64::from)
}

fn envelope_level(common: &EffectCommon, local: i64) -> i32 {
    let Some(envelope) = common.envelope else {
        return 10_000;
    };

    if envelope.attack_time_us > 0 && local < i64::from(envelope.attack_time_us) {
        let delta = (10_000i64 - i64::from(envelope.attack_level)).wrapping_mul(local)
            / i64::from(envelope.attack_time_us);
        return envelope.attack_level.wrapping_add(delta as i32);
    }

    let duration = common.duration_us;
    if duration != EffectCommon::INFINITE_DURATION && envelope.fade_time_us > 0 {
        let fade_length = duration.min(envelope.fade_time_us);
        let fade_start = i64::from(duration - fade_length);
        if local >= fade_start {
            // `fade_length` is zero only for a zero-duration effect, which completes
            // before it is ever evaluated; guard the division regardless.
            let delta = i64::from(envelope.fade_level.wrapping_sub(10_000))
                .wrapping_mul(local.wrapping_sub(fade_start))
                .checked_div(i64::from(fade_length))
                .unwrap_or(0);
            return 10_000i32.wrapping_add(delta as i32);
        }
    }

    10_000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sine_table_matches_legacy_fixture() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/legacy/sine_table.bin"
        );
        let bytes = std::fs::read(path).expect("fixture readable");
        assert_eq!(bytes.len(), 8192);
        for (index, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
            let expected = i16::from_le_bytes(*pair);
            assert_eq!(SINE_TABLE[index], expected, "entry {index}");
        }
    }

    #[test]
    fn sine_table_matches_its_defining_formula() {
        // Informational cross-check of the embedded constants; the fixture is the oracle.
        let mismatches = (0..4096)
            .filter(|&i| {
                let value = (2.0 * std::f64::consts::PI * f64::from(i) / 4096.0).sin() * 32_767.0;
                value.round_ties_even() as i16 != SINE_TABLE[i as usize]
            })
            .count();
        assert!(mismatches <= 4, "{mismatches} entries differ from f64::sin");
    }

    #[test]
    fn scale_truncates_toward_zero() {
        assert_eq!(scale(-1, 5_000), 0);
        assert_eq!(scale(-3, 5_000), -1);
        assert_eq!(scale(10_000, 3_333), 3_333);
    }

    #[test]
    fn triangle_quadrants() {
        assert_eq!(triangle(0), 32_767);
        assert_eq!(triangle(0x4000_0000), 0);
        assert_eq!(triangle(0x8000_0000), -32_767);
        assert_eq!(triangle(0xC000_0000), 0);
    }
}
