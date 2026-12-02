// SPDX-License-Identifier: GPL-3.0-or-later

//! `DIEFFECT` → [`EffectDefinition`] translation. It follows the legacy C++
//! provider's `MarshalEffect`; deliberate differences are marked where they
//! occur.
//!
//! This is the trust boundary for effect data. Every pointer is null-checked,
//! every `dwSize`/`cb` field is checked exactly as the legacy code did before
//! any further field is read, every count is bounded before an array is read,
//! and everything is deep-copied into owned Rust values. Nothing derived from a
//! native pointer layout leaves this module.
//!
//! Partial updates: fields whose `DIEP_*` flag is clear are filled with the
//! legacy defaults (the legacy protocol's default-constructed
//! `EffectDefinition` plus the per-kind presets of its `SetKind`; see
//! [`default_definition`]) and are not marked in the update mask.
//! A field whose flag is clear is never read, nor is any pointer it carries.

use crate::di::{
    self, DICONDITION, DICONSTANTFORCE, DICUSTOMFORCE, DIEFF_CARTESIAN, DIEFFECT, DIENVELOPE,
    DIEP_ALLPARAMS, DIEP_AXES, DIEP_DIRECTION, DIEP_DURATION, DIEP_ENVELOPE, DIEP_GAIN,
    DIEP_NODOWNLOAD, DIEP_NORESTART, DIEP_SAMPLEPERIOD, DIEP_START, DIEP_STARTDELAY,
    DIEP_TYPESPECIFICPARAMS, DIPERIODIC, DIRAMPFORCE,
};
use crate::hresult::{DIERR_INVALIDPARAM, DIERR_UNSUPPORTED, E_OUTOFMEMORY, HRESULT};
use logicontrol_protocol::model::{
    ConditionKind, ConditionParameters, EffectCommon, EffectDefinition, EffectEnvelope,
    EffectParameters, EffectUpdateMask, ForceEffectKind, NOMINAL_MAX, Waveform,
};
use logicontrol_protocol::provider_registry::kind_for_effect_id;
use logicontrol_protocol::validate::MAXIMUM_CUSTOM_SAMPLES;

/// The `DownloadEffect` flags the provider accepts, as the legacy driver did.
/// Any other bit is `DIERR_INVALIDPARAM`.
pub const ACCEPTED_DOWNLOAD_FLAGS: u32 =
    DIEP_ALLPARAMS | DIEP_START | DIEP_NORESTART | DIEP_NODOWNLOAD;

/// An effect deep-copied out of a `DIEFFECT`, ready for the backend.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MarshalledEffect {
    pub definition: EffectDefinition,
    /// Which parts of `definition` the caller supplied.
    pub mask: EffectUpdateMask,
}

/// What `DownloadEffect` was asked to do, decoded from its flags.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DownloadRequest {
    pub effect: MarshalledEffect,
    /// `DIEP_NODOWNLOAD`: validate only; do not store, start or write the handle.
    pub validate_only: bool,
    /// `DIEP_START`: start the effect after a successful download.
    pub start: bool,
    /// Restart flag for that start: `false` when `DIEP_NORESTART` is set.
    pub restart: bool,
}

const fn signed_magnitude(value: i32) -> bool {
    value >= -NOMINAL_MAX && value <= NOMINAL_MAX
}

const fn unsigned_magnitude(value: u32) -> bool {
    value <= NOMINAL_MAX as u32
}

/// The definition `MarshalEffect` starts from for `effect_id`: the
/// legacy default-constructed `EffectDefinition` with the kind and its
/// `SetKind` presets: infinite duration, full gain, positive direction, no
/// envelope, zero magnitudes and coefficients, a 1 µs period for periodic
/// forces, and for a custom force one zero sample with a 1 µs sample period.
///
/// The effect ID is translated with the protocol crate's registration table
/// ([`kind_for_effect_id`]), the same table the setup tool registers; an ID
/// it does not know is `DIERR_UNSUPPORTED`.
pub fn default_definition(effect_id: u32) -> Result<EffectDefinition, HRESULT> {
    let mut common = EffectCommon {
        duration_us: EffectCommon::INFINITE_DURATION,
        start_delay_us: 0,
        sample_period_us: 0,
        gain: NOMINAL_MAX,
        direction: NOMINAL_MAX,
        envelope: None,
        axis: 0,
    };
    let periodic = |waveform| EffectParameters::Periodic {
        waveform,
        magnitude: 0,
        offset: 0,
        phase: 0,
        period_us: 1,
    };
    let condition = |kind| {
        EffectParameters::Condition(ConditionParameters {
            kind,
            offset: 0,
            positive_coefficient: 0,
            negative_coefficient: 0,
            positive_saturation: 0,
            negative_saturation: 0,
            dead_band: 0,
        })
    };
    let Some(kind) = kind_for_effect_id(effect_id) else {
        return Err(DIERR_UNSUPPORTED);
    };
    let parameters = match kind {
        ForceEffectKind::Constant => EffectParameters::Constant { magnitude: 0 },
        ForceEffectKind::Ramp => EffectParameters::Ramp { start: 0, end: 0 },
        ForceEffectKind::Square => periodic(Waveform::Square),
        ForceEffectKind::Sine => periodic(Waveform::Sine),
        ForceEffectKind::Triangle => periodic(Waveform::Triangle),
        ForceEffectKind::SawtoothUp => periodic(Waveform::SawtoothUp),
        ForceEffectKind::SawtoothDown => periodic(Waveform::SawtoothDown),
        ForceEffectKind::Spring => condition(ConditionKind::Spring),
        ForceEffectKind::Damper => condition(ConditionKind::Damper),
        ForceEffectKind::Inertia => condition(ConditionKind::Inertia),
        ForceEffectKind::Friction => condition(ConditionKind::Friction),
        ForceEffectKind::Custom => {
            common.sample_period_us = 1;
            EffectParameters::Custom { samples: vec![0] }
        }
    };
    Ok(EffectDefinition { common, parameters })
}

/// Decodes `DownloadEffect`'s flags and marshals the effect.
///
/// Unknown flag bits are rejected before the effect is read, as the legacy
/// driver did, so a bad flag never touches the caller's effect memory.
///
/// # Safety
///
/// Same contract as [`marshal_effect`].
pub unsafe fn marshal_download(
    effect_id: u32,
    effect: *const DIEFFECT,
    flags: u32,
) -> Result<DownloadRequest, HRESULT> {
    if flags & !ACCEPTED_DOWNLOAD_FLAGS != 0 {
        return Err(DIERR_INVALIDPARAM);
    }
    // SAFETY: forwarded caller contract.
    let effect = unsafe { marshal_effect(effect_id, effect, flags) }?;
    Ok(DownloadRequest {
        effect,
        validate_only: flags & DIEP_NODOWNLOAD != 0,
        start: flags & DIEP_START != 0,
        restart: flags & DIEP_NORESTART == 0,
    })
}

/// Translates one `DIEFFECT` exactly as `MarshalEffect` did.
///
/// Rejections are `DIERR_INVALIDPARAM`, except an unknown `effect_id`
/// (`DIERR_UNSUPPORTED`) and a failed allocation for custom samples
/// (`E_OUTOFMEMORY`). A null `effect` is `DIERR_INVALIDPARAM`.
///
/// The result is additionally passed through
/// [`logicontrol_protocol::validate::validate_effect`]; the marshaller's own
/// range checks are stricter, so that can only fail if this module has a bug.
///
/// # Safety
///
/// `effect` must be null or valid for reads of 4 bytes, and of
/// `size_of::<DIEFFECT>()` bytes when its `dwSize` is at least that. For each
/// part selected by `flags`, the pointers inside it must be valid as DirectInput
/// documents: `rgdwAxes`/`rglDirection` for `cAxes` elements, `lpEnvelope` for
/// 4 bytes and for a whole `DIENVELOPE` when its `dwSize` says so,
/// `lpvTypeSpecificParams` for `cbTypeSpecificParams` bytes, and custom force
/// data for `cSamples` elements. Fields not selected by `flags` are not read.
pub unsafe fn marshal_effect(
    effect_id: u32,
    effect: *const DIEFFECT,
    flags: u32,
) -> Result<MarshalledEffect, HRESULT> {
    if effect.is_null() {
        return Err(DIERR_INVALIDPARAM);
    }
    // SAFETY: `effect` is non-null and the caller guarantees 4 readable bytes;
    // `dwSize` is the first field (offset 0, asserted in `di`).
    let declared_size = unsafe { effect.cast::<u32>().read_unaligned() };
    if declared_size < di::DIEFFECT_SIZE {
        return Err(DIERR_INVALIDPARAM);
    }
    // SAFETY: `dwSize >= sizeof(DIEFFECT)`, so by the caller contract the whole
    // struct is readable. Unaligned read: the caller's alignment is not trusted.
    let source = unsafe { effect.read_unaligned() };

    let mut definition = default_definition(effect_id)?;
    let mut mask = EffectUpdateMask::empty();

    if flags & DIEP_DURATION != 0 {
        definition.common.duration_us = source.dwDuration;
        mask |= EffectUpdateMask::DURATION;
    }
    if flags & DIEP_STARTDELAY != 0 {
        definition.common.start_delay_us = source.dwStartDelay;
        mask |= EffectUpdateMask::START_DELAY;
    }
    if flags & DIEP_SAMPLEPERIOD != 0 {
        definition.common.sample_period_us = source.dwSamplePeriod;
        mask |= EffectUpdateMask::SAMPLE_PERIOD;
    }
    if flags & DIEP_GAIN != 0 {
        if !unsigned_magnitude(source.dwGain) {
            return Err(DIERR_INVALIDPARAM);
        }
        definition.common.gain = source.dwGain as i32;
        mask |= EffectUpdateMask::GAIN;
    }
    if flags & DIEP_AXES != 0 {
        if source.cAxes != 1 || source.rgdwAxes.is_null() {
            return Err(DIERR_INVALIDPARAM);
        }
        // SAFETY: non-null and `cAxes == 1`, so one element is readable.
        definition.common.axis = unsafe { source.rgdwAxes.cast_const().read_unaligned() };
        mask |= EffectUpdateMask::AXIS;
    }
    if flags & DIEP_DIRECTION != 0 {
        if source.cAxes != 1
            || source.rglDirection.is_null()
            || source.dwFlags & DIEFF_CARTESIAN == 0
        {
            return Err(DIERR_INVALIDPARAM);
        }
        // SAFETY: non-null and `cAxes == 1`, so one element is readable.
        let direction = unsafe { source.rglDirection.cast_const().read_unaligned() };
        if !signed_magnitude(direction) {
            return Err(DIERR_INVALIDPARAM);
        }
        // DirectInput documents Cartesian zero for single-axis effects as the
        // default orientation, not zero magnitude: keep a positive unit gain.
        definition.common.direction = if direction < 0 {
            -NOMINAL_MAX
        } else {
            NOMINAL_MAX
        };
        mask |= EffectUpdateMask::DIRECTION;
    }
    if flags & DIEP_ENVELOPE != 0 {
        if !source.lpEnvelope.is_null() {
            // SAFETY: non-null; the caller contract covers a selected envelope.
            definition.common.envelope = Some(unsafe { read_envelope(source.lpEnvelope) }?);
        }
        // A null envelope with DIEP_ENVELOPE removes it (mask still set).
        mask |= EffectUpdateMask::ENVELOPE;
    }
    if flags & DIEP_TYPESPECIFICPARAMS != 0 {
        // SAFETY: forwarded caller contract for the type-specific block.
        let (parameters, custom_period) =
            unsafe { read_type_specific(&source, &definition.parameters) }?;
        definition.parameters = parameters;
        mask |= EffectUpdateMask::TYPE_SPECIFIC;
        if let Some(custom_period) = custom_period {
            if flags & DIEP_SAMPLEPERIOD != 0
                && source.dwSamplePeriod != 0
                && source.dwSamplePeriod != custom_period
            {
                return Err(DIERR_INVALIDPARAM);
            }
            definition.common.sample_period_us = custom_period;
            mask |= EffectUpdateMask::SAMPLE_PERIOD;
        }
    }

    if logicontrol_protocol::validate::validate_effect(&definition).is_err() {
        return Err(DIERR_INVALIDPARAM);
    }
    Ok(MarshalledEffect { definition, mask })
}

/// Reads and checks a non-null `DIENVELOPE`: `dwSize` first, then both levels
/// within `0..=10_000`, as the legacy marshaller did.
///
/// # Safety
///
/// `envelope` must be non-null and valid for reads of 4 bytes, and of a whole
/// `DIENVELOPE` when its `dwSize` is at least that.
unsafe fn read_envelope(envelope: *const DIENVELOPE) -> Result<EffectEnvelope, HRESULT> {
    // SAFETY: non-null, 4 readable bytes; `dwSize` is at offset 0.
    let declared_size = unsafe { envelope.cast::<u32>().read_unaligned() };
    if declared_size < di::DIENVELOPE_SIZE {
        return Err(DIERR_INVALIDPARAM);
    }
    // SAFETY: `dwSize >= sizeof(DIENVELOPE)`, so the whole struct is readable.
    let value = unsafe { envelope.read_unaligned() };
    if !unsigned_magnitude(value.dwAttackLevel) || !unsigned_magnitude(value.dwFadeLevel) {
        return Err(DIERR_INVALIDPARAM);
    }
    Ok(EffectEnvelope {
        attack_level: value.dwAttackLevel as i32,
        attack_time_us: value.dwAttackTime,
        fade_level: value.dwFadeLevel as i32,
        fade_time_us: value.dwFadeTime,
    })
}

/// Reads `lpvTypeSpecificParams` as the struct belonging to the effect's kind,
/// whose size `cbTypeSpecificParams` must match exactly, as the legacy
/// marshaller required. `current` supplies the kind. For a custom
/// force the second value is its `dwSamplePeriod`, taken from the same single
/// read of the caller's block.
///
/// # Safety
///
/// `source.lpvTypeSpecificParams` must be null or valid for reads of
/// `source.cbTypeSpecificParams` bytes; for a custom force, its
/// `rglForceData` must be valid for `cSamples` elements.
unsafe fn read_type_specific(
    source: &DIEFFECT,
    current: &EffectParameters,
) -> Result<(EffectParameters, Option<u32>), HRESULT> {
    let data = source.lpvTypeSpecificParams.cast_const();
    if data.is_null() {
        return Err(DIERR_INVALIDPARAM);
    }
    let size = source.cbTypeSpecificParams;
    match current {
        EffectParameters::Constant { .. } => {
            if size != di::DICONSTANTFORCE_SIZE {
                return Err(DIERR_INVALIDPARAM);
            }
            // SAFETY: non-null and `cb` equals the struct size.
            let value = unsafe { data.cast::<DICONSTANTFORCE>().read_unaligned() };
            if !signed_magnitude(value.lMagnitude) {
                return Err(DIERR_INVALIDPARAM);
            }
            Ok((
                EffectParameters::Constant {
                    magnitude: value.lMagnitude,
                },
                None,
            ))
        }
        EffectParameters::Ramp { .. } => {
            if size != di::DIRAMPFORCE_SIZE {
                return Err(DIERR_INVALIDPARAM);
            }
            // SAFETY: non-null and `cb` equals the struct size.
            let value = unsafe { data.cast::<DIRAMPFORCE>().read_unaligned() };
            if !signed_magnitude(value.lStart) || !signed_magnitude(value.lEnd) {
                return Err(DIERR_INVALIDPARAM);
            }
            Ok((
                EffectParameters::Ramp {
                    start: value.lStart,
                    end: value.lEnd,
                },
                None,
            ))
        }
        EffectParameters::Periodic { waveform, .. } => {
            if size != di::DIPERIODIC_SIZE {
                return Err(DIERR_INVALIDPARAM);
            }
            // SAFETY: non-null and `cb` equals the struct size.
            let value = unsafe { data.cast::<DIPERIODIC>().read_unaligned() };
            if !unsigned_magnitude(value.dwMagnitude)
                || !signed_magnitude(value.lOffset)
                || value.dwPhase >= 36_000
                || value.dwPeriod == 0
            {
                return Err(DIERR_INVALIDPARAM);
            }
            Ok((
                EffectParameters::Periodic {
                    waveform: *waveform,
                    magnitude: value.dwMagnitude as i32,
                    offset: value.lOffset,
                    phase: value.dwPhase,
                    period_us: value.dwPeriod,
                },
                None,
            ))
        }
        EffectParameters::Condition(condition) => {
            if size != di::DICONDITION_SIZE {
                return Err(DIERR_INVALIDPARAM);
            }
            // SAFETY: non-null and `cb` equals the size of exactly one block.
            let value = unsafe { data.cast::<DICONDITION>().read_unaligned() };
            if !signed_magnitude(value.lOffset)
                || !signed_magnitude(value.lPositiveCoefficient)
                || !signed_magnitude(value.lNegativeCoefficient)
                || !unsigned_magnitude(value.dwPositiveSaturation)
                || !unsigned_magnitude(value.dwNegativeSaturation)
                || value.lDeadBand < 0
                || value.lDeadBand > NOMINAL_MAX
            {
                return Err(DIERR_INVALIDPARAM);
            }
            Ok((
                EffectParameters::Condition(ConditionParameters {
                    kind: condition.kind,
                    offset: value.lOffset,
                    positive_coefficient: value.lPositiveCoefficient,
                    negative_coefficient: value.lNegativeCoefficient,
                    positive_saturation: value.dwPositiveSaturation as i32,
                    negative_saturation: value.dwNegativeSaturation as i32,
                    dead_band: value.lDeadBand,
                }),
                None,
            ))
        }
        EffectParameters::Custom { .. } => {
            if size != di::DICUSTOMFORCE_SIZE {
                return Err(DIERR_INVALIDPARAM);
            }
            // SAFETY: non-null and `cb` equals the struct size.
            let value = unsafe { data.cast::<DICUSTOMFORCE>().read_unaligned() };
            let count = value.cSamples as usize;
            if value.cChannels != 1
                || value.dwSamplePeriod == 0
                || count == 0
                || count > MAXIMUM_CUSTOM_SAMPLES
                || value.rglForceData.is_null()
            {
                return Err(DIERR_INVALIDPARAM);
            }
            let mut samples = Vec::new();
            if samples.try_reserve_exact(count).is_err() {
                return Err(E_OUTOFMEMORY);
            }
            let force_data = value.rglForceData.cast_const();
            for index in 0..count {
                // SAFETY: `index < cSamples <= 4096` and the caller guarantees
                // `cSamples` readable elements; unaligned reads by design.
                samples.push(unsafe { force_data.add(index).read_unaligned() });
            }
            // Copy first, then check every sample, as the legacy marshaller did:
            // the caller's buffer is read exactly once.
            if !samples.iter().all(|sample| signed_magnitude(*sample)) {
                return Err(DIERR_INVALIDPARAM);
            }
            Ok((
                EffectParameters::Custom { samples },
                Some(value.dwSamplePeriod),
            ))
        }
    }
}
