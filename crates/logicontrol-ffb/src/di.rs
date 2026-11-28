// SPDX-License-Identifier: GPL-3.0-or-later

//! The DirectInput ABI the provider reads and writes.
//!
//! Struct definitions and flag constants come from the `windows` crate
//! (`Win32::Devices::HumanInterfaceDevice`). Their sizes and every field
//! offset the provider touches are pinned at compile time to the MSVC values
//! recorded in `fixtures/legacy/di_layout.x86.json` and `di_layout.x64.json`;
//! a test also compares them, and every constant, against those fixtures.

pub use windows::Win32::Devices::HumanInterfaceDevice::{
    DICONDITION, DICONSTANTFORCE, DICUSTOMFORCE, DIDEVICESTATE, DIDRIVERVERSIONS, DIEFFECT,
    DIEFFESCAPE, DIENVELOPE, DIHIDFFINITINFO, DIPERIODIC, DIRAMPFORCE,
};
pub use windows::Win32::Devices::HumanInterfaceDevice::{
    DIEFF_CARTESIAN, DIEGES_PLAYING, DIEP_ALLPARAMS, DIEP_AXES, DIEP_DIRECTION, DIEP_DURATION,
    DIEP_ENVELOPE, DIEP_GAIN, DIEP_NODOWNLOAD, DIEP_NORESTART, DIEP_SAMPLEPERIOD, DIEP_START,
    DIEP_STARTDELAY, DIEP_TRIGGERBUTTON, DIEP_TRIGGERREPEATINTERVAL, DIEP_TYPESPECIFICPARAMS,
    DIES_NODOWNLOAD, DIES_SOLO, DIGFFS_ACTUATORSOFF, DIGFFS_ACTUATORSON, DIGFFS_PAUSED,
    DIGFFS_POWERON, DIGFFS_SAFETYSWITCHOFF, DIGFFS_USERFFSWITCHON, DISFFC_CONTINUE, DISFFC_PAUSE,
    DISFFC_RESET, DISFFC_SETACTUATORSOFF, DISFFC_SETACTUATORSON, DISFFC_STOPALL,
};

/// `DIEFFECTATTRIBUTES.dwEffectId` values registered for each effect GUID
/// (`EffectMarshaller.h:11-22`). DirectInput passes the registered id to
/// `DownloadEffect`; any other value is `DIERR_UNSUPPORTED`.
pub mod effect_id {
    pub const CONSTANT: u32 = 0;
    pub const RAMP: u32 = 1;
    pub const SQUARE: u32 = 2;
    pub const SINE: u32 = 3;
    pub const TRIANGLE: u32 = 4;
    pub const SAWTOOTH_UP: u32 = 5;
    pub const SAWTOOTH_DOWN: u32 = 6;
    pub const SPRING: u32 = 7;
    pub const DAMPER: u32 = 8;
    pub const INERTIA: u32 = 9;
    pub const FRICTION: u32 = 10;
    pub const CUSTOM_FORCE: u32 = 0x100;
}

/// One struct field as laid out in memory.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct FieldLayout {
    pub name: &'static str,
    pub offset: usize,
    pub size: usize,
}

/// A struct's size and the fields the provider reads or writes.
#[derive(Copy, Clone, Debug)]
pub struct StructLayout {
    pub name: &'static str,
    pub size: usize,
    pub fields: &'static [FieldLayout],
}

/// Returns the size of a field's type through a projection, so field sizes in
/// the layout table are computed from the real Rust definitions.
const fn field_size<S, F>(_projection: fn(&S) -> &F) -> usize {
    size_of::<F>()
}

/// Declares the expected MSVC layout of a struct for x86 and x64, asserts it
/// at compile time for the current target, and records it in [`LAYOUTS`].
macro_rules! layouts {
    ($(
        $ty:ident { size: ($x86:expr, $x64:expr), fields: { $($field:ident: ($fx86:expr, $fx64:expr)),* $(,)? } }
    )*) => {
        $(
            #[cfg(target_pointer_width = "32")]
            const _: () = {
                assert!(size_of::<$ty>() == $x86, concat!("size of ", stringify!($ty)));
                $(assert!(
                    core::mem::offset_of!($ty, $field) == $fx86,
                    concat!("offset of ", stringify!($ty), ".", stringify!($field))
                );)*
            };
            #[cfg(target_pointer_width = "64")]
            const _: () = {
                assert!(size_of::<$ty>() == $x64, concat!("size of ", stringify!($ty)));
                $(assert!(
                    core::mem::offset_of!($ty, $field) == $fx64,
                    concat!("offset of ", stringify!($ty), ".", stringify!($field))
                );)*
            };
        )*

        /// Layouts of every DirectInput struct the provider touches, computed
        /// from the Rust definitions for the current target.
        pub const LAYOUTS: &[StructLayout] = &[
            $(StructLayout {
                name: stringify!($ty),
                size: size_of::<$ty>(),
                fields: &[$(FieldLayout {
                    name: stringify!($field),
                    offset: core::mem::offset_of!($ty, $field),
                    size: field_size::<$ty, _>(|value| &value.$field),
                }),*],
            }),*
        ];
    };
}

layouts! {
    DIEFFECT {
        size: (56, 80),
        fields: {
            dwSize: (0, 0),
            dwFlags: (4, 4),
            dwDuration: (8, 8),
            dwSamplePeriod: (12, 12),
            dwGain: (16, 16),
            dwTriggerButton: (20, 20),
            dwTriggerRepeatInterval: (24, 24),
            cAxes: (28, 28),
            rgdwAxes: (32, 32),
            rglDirection: (36, 40),
            lpEnvelope: (40, 48),
            cbTypeSpecificParams: (44, 56),
            lpvTypeSpecificParams: (48, 64),
            dwStartDelay: (52, 72),
        }
    }
    DIENVELOPE {
        size: (20, 20),
        fields: {
            dwSize: (0, 0),
            dwAttackLevel: (4, 4),
            dwAttackTime: (8, 8),
            dwFadeLevel: (12, 12),
            dwFadeTime: (16, 16),
        }
    }
    DICONSTANTFORCE {
        size: (4, 4),
        fields: { lMagnitude: (0, 0) }
    }
    DIRAMPFORCE {
        size: (8, 8),
        fields: { lStart: (0, 0), lEnd: (4, 4) }
    }
    DIPERIODIC {
        size: (16, 16),
        fields: {
            dwMagnitude: (0, 0),
            lOffset: (4, 4),
            dwPhase: (8, 8),
            dwPeriod: (12, 12),
        }
    }
    DICONDITION {
        size: (24, 24),
        fields: {
            lOffset: (0, 0),
            lPositiveCoefficient: (4, 4),
            lNegativeCoefficient: (8, 8),
            dwPositiveSaturation: (12, 12),
            dwNegativeSaturation: (16, 16),
            lDeadBand: (20, 20),
        }
    }
    DICUSTOMFORCE {
        size: (16, 24),
        fields: {
            cChannels: (0, 0),
            dwSamplePeriod: (4, 4),
            cSamples: (8, 8),
            rglForceData: (12, 16),
        }
    }
    DIHIDFFINITINFO {
        size: (24, 32),
        fields: {
            dwSize: (0, 0),
            pwszDeviceInterface: (4, 8),
            GuidInstance: (8, 16),
        }
    }
    DIDRIVERVERSIONS {
        size: (16, 16),
        fields: {
            dwSize: (0, 0),
            dwFirmwareRevision: (4, 4),
            dwHardwareRevision: (8, 8),
            dwFFDriverVersion: (12, 12),
        }
    }
    DIDEVICESTATE {
        size: (12, 12),
        fields: {
            dwSize: (0, 0),
            dwState: (4, 4),
            dwLoad: (8, 8),
        }
    }
    DIEFFESCAPE {
        size: (24, 40),
        fields: {
            dwSize: (0, 0),
            dwCommand: (4, 4),
            lpvInBuffer: (8, 8),
            cbInBuffer: (12, 16),
            lpvOutBuffer: (16, 24),
            cbOutBuffer: (20, 32),
        }
    }
}

/// `DIEFFECT.dwSize` must be at least this (`EffectMarshaller.cpp:126`).
pub const DIEFFECT_SIZE: u32 = size_of::<DIEFFECT>() as u32;
/// `DIENVELOPE.dwSize` must be at least this (`EffectMarshaller.cpp:167`).
pub const DIENVELOPE_SIZE: u32 = size_of::<DIENVELOPE>() as u32;
/// `DIHIDFFINITINFO.dwSize` must be at least this (`LogiControlFfb.cpp:188`).
pub const DIHIDFFINITINFO_SIZE: u32 = size_of::<DIHIDFFINITINFO>() as u32;
/// `DIDRIVERVERSIONS.dwSize` must be at least this (`LogiControlFfb.cpp:198`).
pub const DIDRIVERVERSIONS_SIZE: u32 = size_of::<DIDRIVERVERSIONS>() as u32;
/// `DIDEVICESTATE.dwSize` must be at least this (`LogiControlFfb.cpp:244`).
pub const DIDEVICESTATE_SIZE: u32 = size_of::<DIDEVICESTATE>() as u32;
/// `cbTypeSpecificParams` must equal exactly one of these for the effect's type.
pub const DICONSTANTFORCE_SIZE: u32 = size_of::<DICONSTANTFORCE>() as u32;
pub const DIRAMPFORCE_SIZE: u32 = size_of::<DIRAMPFORCE>() as u32;
pub const DIPERIODIC_SIZE: u32 = size_of::<DIPERIODIC>() as u32;
pub const DICONDITION_SIZE: u32 = size_of::<DICONDITION>() as u32;
pub const DICUSTOMFORCE_SIZE: u32 = size_of::<DICUSTOMFORCE>() as u32;

/// Every DirectInput flag constant the provider uses, with its C name, for the
/// fixture tests.
pub const CONSTANTS: &[(&str, u32)] = &[
    ("DIEFF_CARTESIAN", DIEFF_CARTESIAN),
    ("DIEGES_PLAYING", DIEGES_PLAYING),
    ("DIEP_ALLPARAMS", DIEP_ALLPARAMS),
    ("DIEP_AXES", DIEP_AXES),
    ("DIEP_DIRECTION", DIEP_DIRECTION),
    ("DIEP_DURATION", DIEP_DURATION),
    ("DIEP_ENVELOPE", DIEP_ENVELOPE),
    ("DIEP_GAIN", DIEP_GAIN),
    ("DIEP_NODOWNLOAD", DIEP_NODOWNLOAD),
    ("DIEP_NORESTART", DIEP_NORESTART),
    ("DIEP_SAMPLEPERIOD", DIEP_SAMPLEPERIOD),
    ("DIEP_START", DIEP_START),
    ("DIEP_STARTDELAY", DIEP_STARTDELAY),
    ("DIEP_TRIGGERBUTTON", DIEP_TRIGGERBUTTON),
    ("DIEP_TRIGGERREPEATINTERVAL", DIEP_TRIGGERREPEATINTERVAL),
    ("DIEP_TYPESPECIFICPARAMS", DIEP_TYPESPECIFICPARAMS),
    ("DIES_NODOWNLOAD", DIES_NODOWNLOAD),
    ("DIES_SOLO", DIES_SOLO),
    ("DIGFFS_ACTUATORSOFF", DIGFFS_ACTUATORSOFF),
    ("DIGFFS_ACTUATORSON", DIGFFS_ACTUATORSON),
    ("DIGFFS_PAUSED", DIGFFS_PAUSED),
    ("DIGFFS_POWERON", DIGFFS_POWERON),
    ("DIGFFS_SAFETYSWITCHOFF", DIGFFS_SAFETYSWITCHOFF),
    ("DIGFFS_USERFFSWITCHON", DIGFFS_USERFFSWITCHON),
    ("DISFFC_CONTINUE", DISFFC_CONTINUE),
    ("DISFFC_PAUSE", DISFFC_PAUSE),
    ("DISFFC_RESET", DISFFC_RESET),
    ("DISFFC_SETACTUATORSOFF", DISFFC_SETACTUATORSOFF),
    ("DISFFC_SETACTUATORSON", DISFFC_SETACTUATORSON),
    ("DISFFC_STOPALL", DISFFC_STOPALL),
];
