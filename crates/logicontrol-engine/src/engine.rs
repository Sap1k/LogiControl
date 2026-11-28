// SPDX-License-Identifier: GPL-3.0-or-later

//! One provider session's force-feedback effects.
//!
//! Ported from the legacy `EffectEngine.cs`. The arithmetic (integer widths,
//! truncating division, wrapping casts) is reproduced exactly; the legacy
//! engine traces in `fixtures/legacy/engine_traces` are the oracle.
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
//! condition slots) are queued for the output stage. The legacy queue held 63
//! entries and threw `InvalidOperationException` when a 64th was added, which
//! could tear an operation in half. Here:
//!
//! - Operations that can add *Start* or *Update* changes (`upsert`, `start`,
//!   `continue_playback`, enabling actuators, `set_game_gain`,
//!   `set_runtime_settings`) first check that their worst case fits within
//!   [`EffectEngine::CONDITION_QUEUE_ADMISSION_LIMIT`] (63, the legacy usable
//!   capacity). If it does not, they change nothing and return
//!   [`ResultCode::InternalError`].
//! - Operations that only reduce force (`stop`, `destroy`, `stop_all`, `reset`,
//!   `pause`, disabling actuators) and changes produced by `render` are never
//!   refused. They use a reserve above the admission limit. Every slot can add
//!   at most two such changes between two admitted operations (one Start when a
//!   delayed effect begins, one Stop), so the reserve of
//!   [`EffectEngine::CONDITION_QUEUE_RESERVE`] entries is never exhausted; if it
//!   ever were, the queue grows instead of dropping a change.

use crate::api::{ConditionChangeKind, ConditionSlotChange, MixerSnapshot};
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
use std::collections::VecDeque;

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

/// Range-lock state machine shared by the engine and the coordinator.
///
/// Returns the new state (`-1`, `0` or `1`).
pub(crate) fn next_range_lock_state(state: i32, range_degrees: i32, raw_position: i32) -> i32 {
    if range_degrees >= 900 {
        return 0;
    }

    if state == 0 {
        if raw_position <= RANGE_LOCK_ENGAGE_LOW {
            -1
        } else if raw_position >= RANGE_LOCK_ENGAGE_HIGH {
            1
        } else {
            0
        }
    } else if state < 0 && raw_position >= RANGE_LOCK_RELEASE_LOW
        || state > 0 && raw_position <= RANGE_LOCK_RELEASE_HIGH
    {
        0
    } else {
        state
    }
}

#[derive(Clone, Debug)]
struct Entry {
    handle: u32,
    definition: EffectDefinition,
    state: EffectPlaybackState,
    state_before_pause: EffectPlaybackState,
    /// Effect start time in microseconds (start delay included).
    start: i64,
    iterations: u32,
    /// Zero-based firmware condition slot.
    condition_slot: Option<u8>,
    condition_started: bool,
}

impl Entry {
    fn is_active(&self) -> bool {
        matches!(
            self.state,
            EffectPlaybackState::Delayed
                | EffectPlaybackState::Playing
                | EffectPlaybackState::Paused
        )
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
    condition_queue: VecDeque<ConditionSlotChange>,
    next_handle: u32,
    settings: RuntimeSettings,
    game_gain: i32,
    paused: bool,
    actuators_enabled: bool,
    paused_at: i64,
    unclamped_peak: i64,
    clipped_ticks: u64,
    rendered_ticks: u64,
    range_lock_state: i32,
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
    /// Admitted operations never leave more than this many condition changes queued.
    pub const CONDITION_QUEUE_ADMISSION_LIMIT: usize = 63;
    /// Extra room for force-reducing operations and render-time changes.
    pub const CONDITION_QUEUE_RESERVE: usize = 17;

    /// Creates an engine with default runtime settings, game gain 10 000,
    /// actuators enabled and not paused.
    pub fn new() -> Self {
        Self {
            entries: [const { None }; MAXIMUM_EFFECTS_PER_SESSION],
            condition_owners: [None; CONDITION_SLOT_COUNT],
            condition_queue: VecDeque::with_capacity(
                Self::CONDITION_QUEUE_ADMISSION_LIMIT + Self::CONDITION_QUEUE_RESERVE,
            ),
            next_handle: 1,
            settings: RuntimeSettings::DEFAULT,
            game_gain: 10_000,
            paused: false,
            actuators_enabled: true,
            paused_at: 0,
            unclamped_peak: 0,
            clipped_ticks: 0,
            rendered_ticks: 0,
            range_lock_state: 0,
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
        self.paused
    }

    /// False after the game disabled the actuators: output is zero and firmware
    /// conditions are stopped, but effect time keeps running.
    pub fn actuators_enabled(&self) -> bool {
        self.actuators_enabled
    }

    /// Number of downloaded (created and not destroyed) effects, `0..=16`.
    pub fn downloaded_effect_count(&self) -> u32 {
        self.entries.iter().filter(|entry| entry.is_some()).count() as u32
    }

    /// Number of condition changes waiting for [`Self::pop_condition_change`].
    pub fn pending_condition_changes(&self) -> usize {
        self.condition_queue.len()
    }

    /// True while any effect is delayed, playing or paused.
    pub fn has_active_effects(&self) -> bool {
        self.entries.iter().flatten().any(Entry::is_active)
    }

    /// Validates a complete definition without changing state.
    pub fn validate(&self, definition: &EffectDefinition) -> Result<(), ResultCode> {
        validate_effect(definition).map_err(|_| ResultCode::InvalidArgument)
    }

    /// Creates (`handle == 0`) or replaces an effect. Returns the effect's handle.
    ///
    /// With `validate_only` the definition is only validated and `handle` is
    /// returned unchanged. Errors: `InvalidArgument` (invalid definition),
    /// `DeviceFull` (16 effects exist), `NotFound` (stale handle),
    /// `InternalError` (condition queue full, nothing changed).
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
                state: EffectPlaybackState::Downloaded,
                state_before_pause: EffectPlaybackState::Downloaded,
                start: 0,
                iterations: 0,
                condition_slot: None,
                condition_started: false,
            });
            return Ok(new_handle);
        }

        let index = self.find_entry(handle).ok_or(ResultCode::NotFound)?;
        let needs_change = self.entries[index]
            .as_ref()
            .is_some_and(|entry| entry.condition_slot.is_some() && entry.condition_started);
        self.ensure_queue_room(usize::from(needs_change))?;

        let kind_changed = self.entries[index]
            .as_ref()
            .is_some_and(|entry| entry.definition.kind() != definition.kind());
        if kind_changed {
            self.release_condition(index);
        }

        let prepared = match &definition.parameters {
            EffectParameters::Condition(condition) => {
                Some(self.prepare_condition(&definition.common, condition))
            }
            _ => None,
        };
        let mut update = None;
        if let Some(entry) = self.entries[index].as_mut() {
            entry.definition = definition;
            if let (Some(slot), true) = (entry.condition_slot, entry.condition_started) {
                update = Some(ConditionSlotChange {
                    change: ConditionChangeKind::Update,
                    slot,
                    handle: entry.handle,
                    parameters: prepared,
                });
            }
        }
        if let Some(change) = update {
            self.enqueue(change);
        }

        Ok(handle)
    }

    /// Starts (or restarts) an effect at `now`.
    ///
    /// `iterations == 0` is treated as 1 (legacy engine behaviour). With
    /// `restart == false` an effect that is already delayed, playing or paused
    /// is left alone. With `solo` every effect is stopped first (and a StopAll
    /// barrier requested). Errors: `NotFound`, `DeviceFull` (no free condition
    /// slot; a solo stop has already happened), `InternalError` (condition
    /// queue full or start time overflow; nothing changed).
    pub fn start(
        &mut self,
        now: Micros,
        handle: u32,
        iterations: u32,
        solo: bool,
        restart: bool,
    ) -> Result<(), ResultCode> {
        let index = self.find_entry(handle).ok_or(ResultCode::NotFound)?;
        let (active, start_delay) = match self.entries[index].as_ref() {
            Some(entry) => (entry.is_active(), entry.definition.common.start_delay_us),
            None => return Err(ResultCode::NotFound),
        };
        if !restart && active {
            return Ok(());
        }

        let need = if solo {
            self.started_condition_count()
        } else {
            0
        } + 1;
        self.ensure_queue_room(need)?;
        // Legacy: `checked(now + StartDelayMicroseconds)` threw OverflowException.
        let start = now
            .as_micros()
            .checked_add(i64::from(start_delay))
            .ok_or(ResultCode::InternalError)?;

        if solo {
            self.stop_all();
        }

        let is_condition = matches!(
            self.entries[index]
                .as_ref()
                .map(|e| &e.definition.parameters),
            Some(EffectParameters::Condition(_))
        );
        let has_slot = self.entries[index]
            .as_ref()
            .is_some_and(|entry| entry.condition_slot.is_some());
        if is_condition && !has_slot {
            let owner = self
                .condition_owners
                .iter()
                .position(Option::is_none)
                .ok_or(ResultCode::DeviceFull)?;
            self.condition_owners[owner] = Some(index);
            if let Some(entry) = self.entries[index].as_mut() {
                entry.condition_slot = Some(owner as u8);
            }
        }

        let activate = {
            let actuators = self.actuators_enabled;
            let paused = self.paused;
            let Some(entry) = self.entries[index].as_mut() else {
                return Err(ResultCode::NotFound);
            };
            entry.start = start;
            entry.iterations = if iterations == 0 { 1 } else { iterations };
            entry.state = if start_delay == 0 {
                EffectPlaybackState::Playing
            } else {
                EffectPlaybackState::Delayed
            };
            entry.state == EffectPlaybackState::Playing && actuators && !paused
        };
        if activate {
            self.activate_condition(index);
        }

        Ok(())
    }

    /// Stops an effect and releases its condition slot. Never refused.
    pub fn stop(&mut self, handle: u32) -> Result<(), ResultCode> {
        let index = self.find_entry(handle).ok_or(ResultCode::NotFound)?;
        self.stop_entry(index);
        Ok(())
    }

    /// Stops and removes an effect. Never refused.
    pub fn destroy(&mut self, handle: u32) -> Result<(), ResultCode> {
        let index = self.find_entry(handle).ok_or(ResultCode::NotFound)?;
        self.stop_entry(index);
        self.entries[index] = None;
        Ok(())
    }

    /// Stops every effect (downloads are kept) and requests a StopAll barrier.
    pub fn stop_all(&mut self) {
        self.stop_all_barrier_pending = true;
        for index in 0..self.entries.len() {
            if self.entries[index].is_some() {
                self.stop_entry(index);
            }
        }
    }

    /// Stops every effect, requests a StopAll barrier and destroys every effect.
    pub fn reset(&mut self) {
        self.stop_all();
        self.entries.fill(None);
    }

    /// Pauses playback at `now`: delayed and playing effects freeze and their
    /// firmware conditions stop. Never refused.
    pub fn pause(&mut self, now: Micros) {
        if self.paused {
            return;
        }

        self.paused = true;
        self.paused_at = now.as_micros();
        for index in 0..self.entries.len() {
            let pausable = self.entries[index].as_ref().is_some_and(|entry| {
                matches!(
                    entry.state,
                    EffectPlaybackState::Playing | EffectPlaybackState::Delayed
                )
            });
            if pausable {
                self.deactivate_condition(index);
                if let Some(entry) = self.entries[index].as_mut() {
                    entry.state_before_pause = entry.state;
                    entry.state = EffectPlaybackState::Paused;
                }
            }
        }
    }

    /// Continues after [`Self::pause`]; effect time resumes where it stopped.
    pub fn continue_playback(&mut self, now: Micros) -> Result<(), ResultCode> {
        if !self.paused {
            return Ok(());
        }

        self.ensure_queue_room(self.unstarted_condition_count())?;
        let pause_duration = now.as_micros().wrapping_sub(self.paused_at);
        self.paused = false;
        for index in 0..self.entries.len() {
            let mut activate = false;
            if let Some(entry) = self.entries[index].as_mut()
                && entry.state == EffectPlaybackState::Paused
            {
                entry.start = entry.start.wrapping_add(pause_duration);
                entry.state = entry.state_before_pause;
                activate = entry.state == EffectPlaybackState::Playing && self.actuators_enabled;
            }
            if activate {
                self.activate_condition(index);
            }
        }

        Ok(())
    }

    /// Enables or disables the actuators. Disabling is never refused; enabling
    /// fails with `InternalError` (nothing changed) when the condition queue is full.
    pub fn set_actuators_enabled(&mut self, enabled: bool) -> Result<(), ResultCode> {
        if self.actuators_enabled == enabled {
            return Ok(());
        }

        if enabled {
            self.ensure_queue_room(self.unstarted_condition_count())?;
        }

        self.actuators_enabled = enabled;
        for index in 0..self.entries.len() {
            let Some(entry) = self.entries[index].as_ref() else {
                continue;
            };
            if !enabled {
                self.deactivate_condition(index);
            } else if !self.paused && entry.state == EffectPlaybackState::Playing {
                self.activate_condition(index);
            }
        }

        Ok(())
    }

    /// Sets the game's device gain (`0..=10_000`, else `InvalidArgument`) and
    /// refreshes started firmware conditions.
    pub fn set_game_gain(&mut self, gain: i32) -> Result<(), ResultCode> {
        if !(0..=10_000).contains(&gain) {
            return Err(ResultCode::InvalidArgument);
        }

        self.ensure_queue_room(self.started_condition_count())?;
        self.game_gain = gain;
        self.refresh_active_conditions();
        Ok(())
    }

    /// Replaces the runtime settings (validated, else `InvalidArgument`) and
    /// refreshes started firmware conditions. A range of 900 degrees or more
    /// clears the range lock.
    pub fn set_runtime_settings(&mut self, settings: RuntimeSettings) -> Result<(), ResultCode> {
        validate_runtime_settings(&settings).map_err(|_| ResultCode::InvalidArgument)?;
        self.ensure_queue_room(self.started_condition_count())?;
        self.apply_runtime_settings(settings);
        Ok(())
    }

    /// Applies already-validated settings without the queue admission check.
    pub(crate) fn apply_runtime_settings(&mut self, settings: RuntimeSettings) {
        self.settings = settings;
        if settings.range_degrees >= 900 {
            self.range_lock_state = 0;
        }

        self.refresh_active_conditions();
    }

    /// Feeds the raw steering position (`0..=16_383`, else `InvalidArgument`)
    /// to the range-lock state machine.
    pub fn observe_steering_position(&mut self, raw_position: i32) -> Result<(), ResultCode> {
        if !(0..=MAXIMUM_RAW_STEERING_POSITION).contains(&raw_position) {
            return Err(ResultCode::InvalidArgument);
        }

        self.range_lock_state = next_range_lock_state(
            self.range_lock_state,
            self.settings.range_degrees,
            raw_position,
        );
        Ok(())
    }

    /// Playback state of an effect, or `None` for an unknown handle.
    pub fn state(&self, handle: u32) -> Option<EffectPlaybackState> {
        self.find_entry(handle)
            .and_then(|index| self.entries[index].as_ref())
            .map(|entry| entry.state)
    }

    /// Stored definition of an effect, or `None` for an unknown handle.
    pub fn definition(&self, handle: u32) -> Option<&EffectDefinition> {
        self.find_entry(handle)
            .and_then(|index| self.entries[index].as_ref())
            .map(|entry| &entry.definition)
    }

    /// Advances playback to `now` (frozen at the pause time while paused) and
    /// returns the software-mixed force. Never allocates.
    pub fn render(&mut self, now: Micros) -> MixerSnapshot {
        let now = if self.paused {
            self.paused_at
        } else {
            now.as_micros()
        };
        let mut mixed: i64 = 0;
        let mut active: u32 = 0;
        let mut condition_mask: u8 = 0;

        for index in 0..self.entries.len() {
            let (slot, start) = match self.entries[index].as_ref() {
                Some(entry) if entry.is_active() => (entry.condition_slot, entry.start),
                _ => continue,
            };

            active += 1;
            if let Some(slot) = slot {
                condition_mask |= 1 << slot;
            }

            let paused_entry = self.entries[index]
                .as_ref()
                .is_some_and(|entry| entry.state == EffectPlaybackState::Paused);
            if paused_entry || now < start {
                continue;
            }

            if let Some(entry) = self.entries[index].as_mut() {
                entry.state = EffectPlaybackState::Playing;
            }
            if slot.is_some() && self.actuators_enabled {
                self.activate_condition(index);
            }

            let elapsed = now.wrapping_sub(start);
            let Some(entry) = self.entries[index].as_ref() else {
                continue;
            };
            let duration = entry.definition.common.duration_us;
            if duration != EffectCommon::INFINITE_DURATION {
                let total = u64::from(duration) * u64::from(entry.iterations);
                if elapsed as u64 >= total {
                    self.complete_entry(index);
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
        let output = if self.actuators_enabled && !self.paused {
            if self.range_lock_state == 0 {
                scaled.clamp(-10_000, 10_000) as i32
            } else {
                self.range_lock_state
                    .wrapping_mul(self.settings.boundary_force)
            }
        } else {
            0
        };

        MixerSnapshot {
            timestamp: Micros(now),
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
        self.condition_queue.pop_front()
    }

    /// Returns true once after [`Self::stop_all`] or [`Self::reset`] (including a solo start).
    pub fn take_stop_all_barrier(&mut self) -> bool {
        std::mem::take(&mut self.stop_all_barrier_pending)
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

    fn stop_entry(&mut self, index: usize) {
        self.release_condition(index);
        if let Some(entry) = self.entries[index].as_mut() {
            entry.state = EffectPlaybackState::Stopped;
        }
    }

    fn complete_entry(&mut self, index: usize) {
        self.release_condition(index);
        if let Some(entry) = self.entries[index].as_mut() {
            entry.state = EffectPlaybackState::Completed;
        }
    }

    fn release_condition(&mut self, index: usize) {
        let Some(slot) = self.entries[index]
            .as_ref()
            .and_then(|entry| entry.condition_slot)
        else {
            return;
        };

        self.deactivate_condition(index);
        self.condition_owners[usize::from(slot)] = None;
        if let Some(entry) = self.entries[index].as_mut() {
            entry.condition_slot = None;
        }
    }

    fn activate_condition(&mut self, index: usize) {
        let change = {
            let Some(entry) = self.entries[index].as_ref() else {
                return;
            };
            let Some(slot) = entry.condition_slot else {
                return;
            };
            if entry.condition_started {
                return;
            }

            let parameters = match &entry.definition.parameters {
                EffectParameters::Condition(condition) => {
                    Some(self.prepare_condition(&entry.definition.common, condition))
                }
                _ => None,
            };
            ConditionSlotChange {
                change: ConditionChangeKind::Start,
                slot,
                handle: entry.handle,
                parameters,
            }
        };

        if let Some(entry) = self.entries[index].as_mut() {
            entry.condition_started = true;
        }
        self.enqueue(change);
    }

    fn deactivate_condition(&mut self, index: usize) {
        let Some(entry) = self.entries[index].as_mut() else {
            return;
        };
        let Some(slot) = entry.condition_slot else {
            return;
        };
        if !entry.condition_started {
            return;
        }

        entry.condition_started = false;
        let change = ConditionSlotChange {
            change: ConditionChangeKind::Stop,
            slot,
            handle: entry.handle,
            parameters: None,
        };
        self.enqueue(change);
    }

    fn refresh_active_conditions(&mut self) {
        for index in 0..self.entries.len() {
            let change = match self.entries[index].as_ref() {
                Some(entry) if entry.condition_started => {
                    let Some(slot) = entry.condition_slot else {
                        continue;
                    };
                    let parameters = match &entry.definition.parameters {
                        EffectParameters::Condition(condition) => {
                            Some(self.prepare_condition(&entry.definition.common, condition))
                        }
                        _ => None,
                    };
                    ConditionSlotChange {
                        change: ConditionChangeKind::Update,
                        slot,
                        handle: entry.handle,
                        parameters,
                    }
                }
                _ => continue,
            };
            self.enqueue(change);
        }
    }

    /// Scales condition parameters by direction, effect gain, game gain, master
    /// gain (signed, into the coefficients) and the per-class gain (into the
    /// saturations), exactly as the legacy `PrepareConditionDefinition`.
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
        let signed_gain = signed_gain as i32;
        ConditionParameters {
            kind: condition.kind,
            offset: condition.offset,
            positive_coefficient: scale(i64::from(condition.positive_coefficient), signed_gain)
                as i32,
            negative_coefficient: scale(i64::from(condition.negative_coefficient), signed_gain)
                as i32,
            positive_saturation: scale(i64::from(condition.positive_saturation), saturation_gain)
                as i32,
            negative_saturation: scale(i64::from(condition.negative_saturation), saturation_gain)
                as i32,
            dead_band: condition.dead_band,
        }
    }

    fn enqueue(&mut self, change: ConditionSlotChange) {
        // Never drops: see the module documentation for why the preallocated
        // reserve suffices; `push_back` would grow rather than lose a change.
        self.condition_queue.push_back(change);
    }

    fn ensure_queue_room(&self, need: usize) -> Result<(), ResultCode> {
        if self.condition_queue.len().saturating_add(need) > Self::CONDITION_QUEUE_ADMISSION_LIMIT {
            Err(ResultCode::InternalError)
        } else {
            Ok(())
        }
    }

    /// Number of started firmware conditions (each can produce one change).
    pub(crate) fn started_condition_count(&self) -> usize {
        self.entries
            .iter()
            .flatten()
            .filter(|entry| entry.condition_slot.is_some() && entry.condition_started)
            .count()
    }

    fn unstarted_condition_count(&self) -> usize {
        self.entries
            .iter()
            .flatten()
            .filter(|entry| entry.condition_slot.is_some() && !entry.condition_started)
            .count()
    }

    pub(crate) fn has_room_for(&self, need: usize) -> bool {
        self.ensure_queue_room(need).is_ok()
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

    fn has_active_effects(&self) -> bool {
        EffectEngine::has_active_effects(self)
    }

    fn drain_events(&mut self, _out: &mut Vec<crate::api::CoordinatorEvent>) {}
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
