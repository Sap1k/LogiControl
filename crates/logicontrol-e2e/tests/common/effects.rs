// SPDX-License-Identifier: GPL-3.0-or-later

//! Valid (and deliberately invalid) `DIEFFECT` structures for every effect
//! type, built the way a DirectInput game fills them in: one axis by object
//! ID, Cartesian direction, type-specific block by pointer and size.

use logicontrol_protocol::model::{EffectDefinition, ForceEffectKind};
use logicontrol_protocol::provider_registry::EFFECT_REGISTRATIONS;
use windows::Win32::Devices::HumanInterfaceDevice::{
    DICONDITION, DICONSTANTFORCE, DICUSTOMFORCE, DIEB_NOTRIGGER, DIEFF_CARTESIAN, DIEFF_OBJECTIDS,
    DIEFFECT, DIENVELOPE, DIEP_ALLPARAMS, DIPERIODIC, DIRAMPFORCE,
};

/// `DIEFFECT.dwDuration` for an infinite effect.
pub const INFINITE: u32 = u32::MAX;

/// The DirectInput effect ID registered for `kind` (the protocol crate's
/// registration table, the same one the setup tool registers).
pub fn effect_id(kind: ForceEffectKind) -> u32 {
    EFFECT_REGISTRATIONS
        .iter()
        .find(|registration| registration.kind == kind)
        .map(|registration| registration.effect_id)
        .unwrap_or_else(|| panic!("{kind:?} is not registered"))
}

/// The type-specific block.
#[derive(Clone, Debug)]
pub enum Params {
    Constant(DICONSTANTFORCE),
    Ramp(DIRAMPFORCE),
    Periodic(DIPERIODIC),
    Condition(DICONDITION),
    Custom { period: u32, samples: Vec<i32> },
}

/// Owns everything a `DIEFFECT` points to. [`Effect::raw`] builds the
/// `DIEFFECT` on demand with pointers into `self`, so the structure is valid
/// for as long as the borrow lasts.
#[derive(Clone, Debug)]
pub struct Effect {
    pub kind: ForceEffectKind,
    pub size: u32,
    pub flags: u32,
    pub duration: u32,
    pub sample_period: u32,
    pub gain: u32,
    pub start_delay: u32,
    pub axes: u32,
    pub axis: u32,
    pub direction: i32,
    pub envelope: Option<DIENVELOPE>,
    pub params: Params,
    /// Overrides `cbTypeSpecificParams` (malformed-input tests).
    pub type_size: Option<u32>,
    /// Passes a null `lpvTypeSpecificParams` (malformed-input tests).
    pub null_params: bool,
    custom: DICUSTOMFORCE,
}

impl Effect {
    fn new(kind: ForceEffectKind, params: Params) -> Self {
        Self {
            kind,
            size: size_of::<DIEFFECT>() as u32,
            flags: DIEFF_OBJECTIDS | DIEFF_CARTESIAN,
            duration: INFINITE,
            sample_period: 0,
            gain: 10_000,
            start_delay: 0,
            axes: 1,
            // DIDFT_ABSAXIS | DIDFT_MAKEINSTANCE(0): the X axis by object ID.
            axis: 0x0000_0003,
            direction: 1,
            envelope: None,
            params,
            type_size: None,
            null_params: false,
            custom: DICUSTOMFORCE::default(),
        }
    }

    pub fn constant(magnitude: i32) -> Self {
        Self::new(
            ForceEffectKind::Constant,
            Params::Constant(DICONSTANTFORCE {
                lMagnitude: magnitude,
            }),
        )
    }

    pub fn ramp(start: i32, end: i32) -> Self {
        Self::new(
            ForceEffectKind::Ramp,
            Params::Ramp(DIRAMPFORCE {
                lStart: start,
                lEnd: end,
            }),
        )
    }

    /// `kind` is one of the five periodic kinds; `phase` in 1/100 degree.
    pub fn periodic(
        kind: ForceEffectKind,
        magnitude: u32,
        offset: i32,
        phase: u32,
        period_us: u32,
    ) -> Self {
        Self::new(
            kind,
            Params::Periodic(DIPERIODIC {
                dwMagnitude: magnitude,
                lOffset: offset,
                dwPhase: phase,
                dwPeriod: period_us,
            }),
        )
    }

    /// `kind` is Spring, Damper, Friction or Inertia.
    #[allow(clippy::too_many_arguments)]
    pub fn condition(
        kind: ForceEffectKind,
        offset: i32,
        positive_coefficient: i32,
        negative_coefficient: i32,
        positive_saturation: u32,
        negative_saturation: u32,
        dead_band: i32,
    ) -> Self {
        Self::new(
            kind,
            Params::Condition(DICONDITION {
                lOffset: offset,
                lPositiveCoefficient: positive_coefficient,
                lNegativeCoefficient: negative_coefficient,
                dwPositiveSaturation: positive_saturation,
                dwNegativeSaturation: negative_saturation,
                lDeadBand: dead_band,
            }),
        )
    }

    pub fn custom(period_us: u32, samples: Vec<i32>) -> Self {
        let mut effect = Self::new(
            ForceEffectKind::Custom,
            Params::Custom {
                period: period_us,
                samples,
            },
        );
        effect.sample_period = period_us;
        effect
    }

    pub fn duration(mut self, duration_us: u32) -> Self {
        self.duration = duration_us;
        self
    }

    pub fn gain(mut self, gain: u32) -> Self {
        self.gain = gain;
        self
    }

    pub fn start_delay(mut self, delay_us: u32) -> Self {
        self.start_delay = delay_us;
        self
    }

    pub fn direction(mut self, direction: i32) -> Self {
        self.direction = direction;
        self
    }

    pub fn envelope(
        mut self,
        attack_level: u32,
        attack_time_us: u32,
        fade_level: u32,
        fade_time_us: u32,
    ) -> Self {
        self.envelope = Some(DIENVELOPE {
            dwSize: size_of::<DIENVELOPE>() as u32,
            dwAttackLevel: attack_level,
            dwAttackTime: attack_time_us,
            dwFadeLevel: fade_level,
            dwFadeTime: fade_time_us,
        });
        self
    }

    pub fn effect_id(&self) -> u32 {
        effect_id(self.kind)
    }

    /// The `DIEFFECT`, pointing into `self`.
    pub fn raw(&mut self) -> DIEFFECT {
        let (data, size): (*mut core::ffi::c_void, u32) = match &mut self.params {
            Params::Constant(value) => (
                (value as *mut DICONSTANTFORCE).cast(),
                size_of::<DICONSTANTFORCE>() as u32,
            ),
            Params::Ramp(value) => (
                (value as *mut DIRAMPFORCE).cast(),
                size_of::<DIRAMPFORCE>() as u32,
            ),
            Params::Periodic(value) => (
                (value as *mut DIPERIODIC).cast(),
                size_of::<DIPERIODIC>() as u32,
            ),
            Params::Condition(value) => (
                (value as *mut DICONDITION).cast(),
                size_of::<DICONDITION>() as u32,
            ),
            Params::Custom { period, samples } => {
                self.custom = DICUSTOMFORCE {
                    cChannels: 1,
                    dwSamplePeriod: *period,
                    cSamples: samples.len() as u32,
                    rglForceData: samples.as_mut_ptr(),
                };
                (
                    (&raw mut self.custom).cast(),
                    size_of::<DICUSTOMFORCE>() as u32,
                )
            }
        };
        DIEFFECT {
            dwSize: self.size,
            dwFlags: self.flags,
            dwDuration: self.duration,
            dwSamplePeriod: self.sample_period,
            dwGain: self.gain,
            dwTriggerButton: DIEB_NOTRIGGER,
            dwTriggerRepeatInterval: 0,
            cAxes: self.axes,
            rgdwAxes: &mut self.axis,
            rglDirection: &mut self.direction,
            lpEnvelope: self
                .envelope
                .as_mut()
                .map_or(core::ptr::null_mut(), |envelope| {
                    envelope as *mut DIENVELOPE
                }),
            cbTypeSpecificParams: self.type_size.unwrap_or(size),
            lpvTypeSpecificParams: if self.null_params {
                core::ptr::null_mut()
            } else {
                data
            },
            dwStartDelay: self.start_delay,
        }
    }

    /// The definition the provider sends for this effect: computed by the
    /// provider's own marshaller (linked into this test from the same crate)
    /// from the very `DIEFFECT` the test hands to the DLL.
    pub fn definition(&mut self) -> EffectDefinition {
        let id = self.effect_id();
        let raw = self.raw();
        // SAFETY: `raw` points into `self`, which outlives the call; every
        // pointer is valid for what its size field declares.
        let marshalled =
            unsafe { logicontrol_ffb::marshal::marshal_effect(id, &raw, DIEP_ALLPARAMS) };
        marshalled
            .unwrap_or_else(|hr| panic!("test effect {:?} does not marshal: {hr:?}", self.kind))
            .definition
    }
}
