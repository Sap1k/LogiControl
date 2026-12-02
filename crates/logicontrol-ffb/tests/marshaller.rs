// SPDX-License-Identifier: GPL-3.0-or-later

//! The effect marshaller: every case of the legacy
//! `native/tests/EffectMarshallerTests.cpp` (by name), plus hostile inputs.
//! Hostile buffers end at a guard page, so any read past what the provider is
//! allowed to read kills the test process instead of passing silently.

mod common;

use common::{GuardedPage, effect_id, poison};
use logicontrol_ffb::hresult::{DIERR_INVALIDPARAM, DIERR_UNSUPPORTED, HRESULT};
use logicontrol_ffb::marshal::{MarshalledEffect, marshal_download, marshal_effect};
use logicontrol_protocol::model::{
    ConditionKind, ConditionParameters, EffectEnvelope, EffectParameters, EffectUpdateMask,
    ForceEffectKind,
};
use windows::Win32::Devices::HumanInterfaceDevice::{
    DICONDITION, DICONSTANTFORCE, DICUSTOMFORCE, DIEB_NOTRIGGER, DIEFF_CARTESIAN, DIEFF_POLAR,
    DIEFFECT, DIENVELOPE, DIEP_ALLPARAMS, DIEP_AXES, DIEP_DIRECTION, DIEP_ENVELOPE, DIEP_GAIN,
    DIEP_NODOWNLOAD, DIEP_NORESTART, DIEP_SAMPLEPERIOD, DIEP_START, DIEP_TRIGGERBUTTON,
    DIEP_TRIGGERREPEATINTERVAL, DIEP_TYPESPECIFICPARAMS, DIPERIODIC, DIRAMPFORCE,
};

fn empty_effect() -> DIEFFECT {
    DIEFFECT {
        dwSize: size_of::<DIEFFECT>() as u32,
        ..Default::default()
    }
}

fn marshal(id: u32, effect: &DIEFFECT, flags: u32) -> Result<MarshalledEffect, HRESULT> {
    // SAFETY: `effect` is a complete DIEFFECT; every pointer the tests set is
    // either valid for the declared size or deliberately unselected/poisoned.
    unsafe { marshal_effect(id, effect, flags) }
}

fn rejected(id: u32, effect: &DIEFFECT, flags: u32) -> HRESULT {
    marshal(id, effect, flags).expect_err("expected rejection")
}

// --- Legacy EffectMarshallerTests.cpp ------------------------------------

/// "Gain-only update failed or dereferenced an unselected field."
#[test]
fn gain_only_update_does_not_dereference_unselected_fields() {
    let mut gain_only = empty_effect();
    gain_only.dwGain = 7500;
    // Poison unselected pointers: a partial update must not dereference them.
    gain_only.rgdwAxes = poison();
    gain_only.rglDirection = poison();
    gain_only.lpEnvelope = poison();
    gain_only.lpvTypeSpecificParams = poison();
    let result = marshal(effect_id::constant(), &gain_only, DIEP_GAIN).expect("gain-only update");
    assert_eq!(result.definition.common.gain, 7500);
    assert_eq!(result.mask, EffectUpdateMask::GAIN);
}

/// "Complete periodic effect did not marshal." / "Complete periodic semantic fields differ."
#[test]
fn complete_periodic_effect_marshals() {
    let mut axis = 42u32;
    let mut direction = -10_000i32;
    let mut periodic = DIPERIODIC {
        dwMagnitude: 8000,
        lOffset: -500,
        dwPhase: 9000,
        dwPeriod: 100_000,
    };
    let all = DIEFFECT {
        dwSize: size_of::<DIEFFECT>() as u32,
        dwFlags: DIEFF_CARTESIAN,
        dwDuration: 2_000_000,
        dwSamplePeriod: 2_000,
        dwGain: 7_500,
        dwTriggerButton: DIEB_NOTRIGGER,
        cAxes: 1,
        rgdwAxes: &mut axis,
        rglDirection: &mut direction,
        cbTypeSpecificParams: size_of::<DIPERIODIC>() as u32,
        lpvTypeSpecificParams: (&raw mut periodic).cast(),
        dwStartDelay: 10_000,
        ..Default::default()
    };
    let result = marshal(effect_id::triangle(), &all, DIEP_ALLPARAMS).expect("complete periodic");
    let definition = &result.definition;
    assert_eq!(definition.kind(), ForceEffectKind::Triangle);
    assert_eq!(definition.common.axis, 42);
    assert_eq!(definition.common.direction, -10_000);
    assert_eq!(definition.common.duration_us, 2_000_000);
    assert_eq!(definition.common.sample_period_us, 2_000);
    assert_eq!(definition.common.start_delay_us, 10_000);
    assert_eq!(definition.common.gain, 7_500);
    assert_eq!(definition.common.envelope, None);
    match definition.parameters {
        EffectParameters::Periodic {
            magnitude,
            offset,
            phase,
            period_us,
            ..
        } => {
            assert_eq!(
                (magnitude, offset, phase, period_us),
                (8000, -500, 9000, 100_000)
            );
        }
        ref other => panic!("{other:?}"),
    }
    assert_eq!(result.mask, EffectUpdateMask::ALL);
}

/// "Valid Cartesian direction failed to marshal." / "Cartesian direction was
/// not normalized to its one-axis sign."
#[test]
fn cartesian_direction_is_normalized_to_its_one_axis_sign() {
    let inputs = [1, 10_000, 0, -1, -10_000];
    let expected = [10_000, 10_000, 10_000, -10_000, -10_000];
    for id in [
        effect_id::constant(),
        effect_id::sine(),
        effect_id::spring(),
    ] {
        for (input, expected) in inputs.into_iter().zip(expected) {
            let mut input = input;
            let direction_only = DIEFFECT {
                dwFlags: DIEFF_CARTESIAN,
                cAxes: 1,
                rglDirection: &mut input,
                ..empty_effect()
            };
            let result = marshal(id, &direction_only, DIEP_DIRECTION).expect("direction");
            assert_eq!(
                result.definition.common.direction, expected,
                "id {id} input {input}"
            );
            assert_eq!(result.mask, EffectUpdateMask::DIRECTION);
        }
    }
}

/// "Out-of-range Cartesian direction was accepted."
#[test]
fn out_of_range_cartesian_direction_is_rejected() {
    for value in [10_001, -10_001, i32::MIN, i32::MAX] {
        let mut value = value;
        let invalid = DIEFFECT {
            dwFlags: DIEFF_CARTESIAN,
            cAxes: 1,
            rglDirection: &mut value,
            ..empty_effect()
        };
        assert_eq!(
            rejected(effect_id::constant(), &invalid, DIEP_DIRECTION),
            DIERR_INVALIDPARAM
        );
    }
}

/// "Oversized custom force data was accepted."
#[test]
fn oversized_custom_force_data_is_rejected() {
    let mut malicious = DICUSTOMFORCE {
        cChannels: 1,
        dwSamplePeriod: 1000,
        cSamples: 4097,
        rglForceData: poison(),
    };
    let custom = DIEFFECT {
        cbTypeSpecificParams: size_of::<DICUSTOMFORCE>() as u32,
        lpvTypeSpecificParams: (&raw mut malicious).cast(),
        ..empty_effect()
    };
    assert_eq!(
        rejected(effect_id::custom_force(), &custom, DIEP_TYPESPECIFICPARAMS),
        DIERR_INVALIDPARAM
    );
    let mut malicious = DICUSTOMFORCE {
        cSamples: u32::MAX,
        ..malicious
    };
    let custom = DIEFFECT {
        lpvTypeSpecificParams: (&raw mut malicious).cast(),
        ..custom
    };
    assert_eq!(
        rejected(effect_id::custom_force(), &custom, DIEP_TYPESPECIFICPARAMS),
        DIERR_INVALIDPARAM
    );
}

/// "Conflicting custom sample periods were accepted." / "A valid custom effect
/// failed to marshal." / "Custom sample data or period was not copied semantically."
#[test]
fn custom_sample_periods_must_agree_and_valid_custom_effect_marshals() {
    let mut samples = [-10_000i32, 0, 10_000];
    let mut parameters = DICUSTOMFORCE {
        cChannels: 1,
        dwSamplePeriod: 2000,
        cSamples: 3,
        rglForceData: samples.as_mut_ptr(),
    };
    let mut custom = DIEFFECT {
        dwSamplePeriod: 1000,
        cbTypeSpecificParams: size_of::<DICUSTOMFORCE>() as u32,
        lpvTypeSpecificParams: (&raw mut parameters).cast(),
        ..empty_effect()
    };
    let flags = DIEP_SAMPLEPERIOD | DIEP_TYPESPECIFICPARAMS;
    assert_eq!(
        rejected(effect_id::custom_force(), &custom, flags),
        DIERR_INVALIDPARAM
    );

    custom.dwSamplePeriod = 2000;
    let result = marshal(effect_id::custom_force(), &custom, flags).expect("valid custom");
    assert_eq!(result.definition.common.sample_period_us, 2000);
    assert_eq!(
        result.definition.parameters,
        EffectParameters::Custom {
            samples: vec![-10_000, 0, 10_000]
        }
    );
    assert_eq!(
        result.mask,
        EffectUpdateMask::SAMPLE_PERIOD | EffectUpdateMask::TYPE_SPECIFIC
    );

    // A zero DIEFFECT sample period does not conflict; the custom one wins and
    // the sample-period bit is added even without DIEP_SAMPLEPERIOD.
    custom.dwSamplePeriod = 0;
    let result = marshal(effect_id::custom_force(), &custom, flags).expect("zero period");
    assert_eq!(result.definition.common.sample_period_us, 2000);
    custom.dwSamplePeriod = 999;
    let result =
        marshal(effect_id::custom_force(), &custom, DIEP_TYPESPECIFICPARAMS).expect("no flag");
    assert_eq!(result.definition.common.sample_period_us, 2000);
    assert_eq!(
        result.mask,
        EffectUpdateMask::SAMPLE_PERIOD | EffectUpdateMask::TYPE_SPECIFIC
    );
}

// --- Hostile inputs ------------------------------------------------------

#[test]
fn null_effect_is_invalid() {
    // SAFETY: a null pointer is part of the contract.
    let result =
        unsafe { marshal_effect(effect_id::constant(), core::ptr::null(), DIEP_ALLPARAMS) };
    assert_eq!(result.unwrap_err(), DIERR_INVALIDPARAM);
}

#[test]
fn short_dw_size_is_rejected_before_reading_the_rest() {
    let mut page = GuardedPage::new();
    for size in [0u32, 4, size_of::<DIEFFECT>() as u32 - 1] {
        // Only the dwSize field exists; the guard page follows it.
        let pointer = page.place(&size).cast::<DIEFFECT>();
        // SAFETY: 4 readable bytes; the provider must not read more.
        let result = unsafe { marshal_effect(effect_id::constant(), pointer, DIEP_ALLPARAMS) };
        assert_eq!(result.unwrap_err(), DIERR_INVALIDPARAM, "dwSize {size}");
    }
    // A larger dwSize is accepted (legacy checks `<` only).
    let mut magnitude = DICONSTANTFORCE { lMagnitude: 5 };
    let effect = DIEFFECT {
        dwSize: size_of::<DIEFFECT>() as u32 + 100,
        cbTypeSpecificParams: 4,
        lpvTypeSpecificParams: (&raw mut magnitude).cast(),
        ..Default::default()
    };
    assert!(marshal(effect_id::constant(), &effect, DIEP_TYPESPECIFICPARAMS).is_ok());
}

#[test]
fn exact_size_effect_at_a_guard_page_is_read_in_bounds() {
    let mut page = GuardedPage::new();
    let pointer = page.place(&DIEFFECT {
        dwGain: 1234,
        ..empty_effect()
    });
    // SAFETY: a complete DIEFFECT ends exactly at the guard page.
    let result = unsafe { marshal_effect(effect_id::ramp(), pointer, DIEP_GAIN) }.expect("gain");
    assert_eq!(result.definition.common.gain, 1234);
}

#[test]
fn axis_count_other_than_one_is_rejected_without_reading_arrays() {
    for count in [0u32, 2, 3, u32::MAX] {
        let effect = DIEFFECT {
            dwFlags: DIEFF_CARTESIAN,
            cAxes: count,
            rgdwAxes: poison(),
            rglDirection: poison(),
            ..empty_effect()
        };
        assert_eq!(
            rejected(effect_id::constant(), &effect, DIEP_AXES),
            DIERR_INVALIDPARAM
        );
        assert_eq!(
            rejected(effect_id::constant(), &effect, DIEP_DIRECTION),
            DIERR_INVALIDPARAM
        );
    }
    let null_arrays = DIEFFECT {
        dwFlags: DIEFF_CARTESIAN,
        cAxes: 1,
        ..empty_effect()
    };
    assert_eq!(
        rejected(effect_id::constant(), &null_arrays, DIEP_AXES),
        DIERR_INVALIDPARAM
    );
    assert_eq!(
        rejected(effect_id::constant(), &null_arrays, DIEP_DIRECTION),
        DIERR_INVALIDPARAM
    );
}

#[test]
fn one_axis_arrays_are_read_exactly_once_at_a_guard_page() {
    let mut page = GuardedPage::new();
    let axis = page.place(&7u32);
    let mut other = GuardedPage::new();
    let direction = other.place(&-3i32);
    let effect = DIEFFECT {
        dwFlags: DIEFF_CARTESIAN,
        cAxes: 1,
        rgdwAxes: axis,
        rglDirection: direction,
        ..empty_effect()
    };
    let result = marshal(effect_id::sine(), &effect, DIEP_AXES | DIEP_DIRECTION).expect("axes");
    assert_eq!(result.definition.common.axis, 7);
    assert_eq!(result.definition.common.direction, -10_000);
}

#[test]
fn non_cartesian_direction_is_rejected() {
    let mut direction = 100;
    let effect = DIEFFECT {
        dwFlags: DIEFF_POLAR,
        cAxes: 1,
        rglDirection: &mut direction,
        ..empty_effect()
    };
    assert_eq!(
        rejected(effect_id::constant(), &effect, DIEP_DIRECTION),
        DIERR_INVALIDPARAM
    );
}

#[test]
fn gain_above_nominal_max_is_rejected() {
    let effect = DIEFFECT {
        dwGain: 10_001,
        ..empty_effect()
    };
    assert_eq!(
        rejected(effect_id::constant(), &effect, DIEP_GAIN),
        DIERR_INVALIDPARAM
    );
}

#[test]
fn envelope_size_and_levels_are_checked() {
    let mut page = GuardedPage::new();
    // dwSize short: only 4 bytes exist before the guard page.
    let short = page
        .place(&(size_of::<DIENVELOPE>() as u32 - 1))
        .cast::<DIENVELOPE>();
    let effect = DIEFFECT {
        lpEnvelope: short,
        ..empty_effect()
    };
    assert_eq!(
        rejected(effect_id::constant(), &effect, DIEP_ENVELOPE),
        DIERR_INVALIDPARAM
    );

    let good = DIENVELOPE {
        dwSize: size_of::<DIENVELOPE>() as u32,
        dwAttackLevel: 10_000,
        dwAttackTime: 5,
        dwFadeLevel: 0,
        dwFadeTime: 6,
    };
    let effect = DIEFFECT {
        lpEnvelope: page.place(&good),
        ..empty_effect()
    };
    let result = marshal(effect_id::constant(), &effect, DIEP_ENVELOPE).expect("envelope");
    assert_eq!(
        result.definition.common.envelope,
        Some(EffectEnvelope {
            attack_level: 10_000,
            attack_time_us: 5,
            fade_level: 0,
            fade_time_us: 6
        })
    );
    assert_eq!(result.mask, EffectUpdateMask::ENVELOPE);

    for (attack, fade) in [(10_001, 0), (0, 10_001), (u32::MAX, 0)] {
        let bad = DIENVELOPE {
            dwAttackLevel: attack,
            dwFadeLevel: fade,
            ..good
        };
        let effect = DIEFFECT {
            lpEnvelope: page.place(&bad),
            ..empty_effect()
        };
        assert_eq!(
            rejected(effect_id::constant(), &effect, DIEP_ENVELOPE),
            DIERR_INVALIDPARAM
        );
    }

    // A null envelope with DIEP_ENVELOPE removes it but still sets the mask bit.
    let result = marshal(effect_id::constant(), &empty_effect(), DIEP_ENVELOPE).expect("null");
    assert_eq!(result.definition.common.envelope, None);
    assert_eq!(result.mask, EffectUpdateMask::ENVELOPE);
}

#[test]
fn type_specific_size_must_match_exactly() {
    let cases: [(u32, usize); 12] = [
        (effect_id::constant(), size_of::<DICONSTANTFORCE>()),
        (effect_id::ramp(), size_of::<DIRAMPFORCE>()),
        (effect_id::square(), size_of::<DIPERIODIC>()),
        (effect_id::sine(), size_of::<DIPERIODIC>()),
        (effect_id::triangle(), size_of::<DIPERIODIC>()),
        (effect_id::sawtooth_up(), size_of::<DIPERIODIC>()),
        (effect_id::sawtooth_down(), size_of::<DIPERIODIC>()),
        (effect_id::spring(), size_of::<DICONDITION>()),
        (effect_id::damper(), size_of::<DICONDITION>()),
        (effect_id::inertia(), size_of::<DICONDITION>()),
        (effect_id::friction(), size_of::<DICONDITION>()),
        (effect_id::custom_force(), size_of::<DICUSTOMFORCE>()),
    ];
    let mut page = GuardedPage::new();
    for (id, size) in cases {
        for declared in [size - 1, size + 1, 0, 2 * size, u32::MAX as usize] {
            // Only `size - 1` bytes exist before the guard page: a provider
            // that read the struct before checking cb would fault here.
            let data = page.place_bytes(&vec![0u8; size - 1]);
            let effect = DIEFFECT {
                cbTypeSpecificParams: declared as u32,
                lpvTypeSpecificParams: data.cast(),
                ..empty_effect()
            };
            assert_eq!(
                rejected(id, &effect, DIEP_TYPESPECIFICPARAMS),
                DIERR_INVALIDPARAM,
                "id {id} cb {declared}"
            );
        }
        let effect = DIEFFECT {
            cbTypeSpecificParams: size as u32,
            ..empty_effect()
        };
        assert_eq!(
            rejected(id, &effect, DIEP_TYPESPECIFICPARAMS),
            DIERR_INVALIDPARAM,
            "null params, id {id}"
        );
    }
}

#[test]
fn type_specific_ranges_are_checked() {
    let mut page = GuardedPage::new();
    let mut check = |id: u32, bytes: Vec<u8>, ok: bool| {
        let data = page.place_bytes(&bytes);
        let effect = DIEFFECT {
            cbTypeSpecificParams: bytes.len() as u32,
            lpvTypeSpecificParams: data.cast(),
            ..empty_effect()
        };
        let result = marshal(id, &effect, DIEP_TYPESPECIFICPARAMS);
        assert_eq!(result.is_ok(), ok, "id {id} bytes {bytes:?}: {result:?}");
        if !ok {
            assert_eq!(result.unwrap_err(), DIERR_INVALIDPARAM);
        }
    };
    let words = |values: &[i64]| -> Vec<u8> {
        values
            .iter()
            .flat_map(|v| (*v as u32).to_le_bytes())
            .collect()
    };
    check(effect_id::constant(), words(&[10_000]), true);
    check(effect_id::constant(), words(&[-10_000]), true);
    check(effect_id::constant(), words(&[10_001]), false);
    check(effect_id::ramp(), words(&[-10_000, 10_000]), true);
    check(effect_id::ramp(), words(&[0, -10_001]), false);
    check(
        effect_id::sine(),
        words(&[10_000, -10_000, 35_999, 1]),
        true,
    );
    check(effect_id::sine(), words(&[10_001, 0, 0, 1]), false);
    check(effect_id::sine(), words(&[0, 10_001, 0, 1]), false);
    check(effect_id::sine(), words(&[0, 0, 36_000, 1]), false);
    check(effect_id::sine(), words(&[0, 0, 0, 0]), false);
    check(
        effect_id::spring(),
        words(&[10_000, -10_000, 10_000, 10_000, 0, 10_000]),
        true,
    );
    check(effect_id::spring(), words(&[0, 0, 0, 0, 0, -1]), false);
    check(effect_id::damper(), words(&[0, 0, 0, 0, 0, 10_001]), false);
    check(effect_id::inertia(), words(&[0, 0, 0, 10_001, 0, 0]), false);
    check(
        effect_id::friction(),
        words(&[0, 0, 0, 0, 10_001, 0]),
        false,
    );
    check(
        effect_id::friction(),
        words(&[0, 10_001, 0, 0, 0, 0]),
        false,
    );
    check(
        effect_id::friction(),
        words(&[-10_001, 0, 0, 0, 0, 0]),
        false,
    );
}

#[test]
fn condition_parameters_are_copied_per_kind() {
    let mut condition = DICONDITION {
        lOffset: -1,
        lPositiveCoefficient: 2,
        lNegativeCoefficient: -3,
        dwPositiveSaturation: 4,
        dwNegativeSaturation: 5,
        lDeadBand: 6,
    };
    for (id, kind) in [
        (effect_id::spring(), ConditionKind::Spring),
        (effect_id::damper(), ConditionKind::Damper),
        (effect_id::inertia(), ConditionKind::Inertia),
        (effect_id::friction(), ConditionKind::Friction),
    ] {
        let effect = DIEFFECT {
            cbTypeSpecificParams: size_of::<DICONDITION>() as u32,
            lpvTypeSpecificParams: (&raw mut condition).cast(),
            ..empty_effect()
        };
        let result = marshal(id, &effect, DIEP_TYPESPECIFICPARAMS).expect("condition");
        assert_eq!(
            result.definition.parameters,
            EffectParameters::Condition(ConditionParameters {
                kind,
                offset: -1,
                positive_coefficient: 2,
                negative_coefficient: -3,
                positive_saturation: 4,
                negative_saturation: 5,
                dead_band: 6,
            })
        );
    }
}

#[test]
fn custom_force_shape_is_checked_before_samples_are_read() {
    let base = DICUSTOMFORCE {
        cChannels: 1,
        dwSamplePeriod: 1000,
        cSamples: 1,
        rglForceData: poison(),
    };
    let invalid = [
        DICUSTOMFORCE {
            cChannels: 2,
            ..base
        },
        DICUSTOMFORCE {
            cChannels: 0,
            ..base
        },
        DICUSTOMFORCE {
            dwSamplePeriod: 0,
            ..base
        },
        DICUSTOMFORCE {
            cSamples: 0,
            ..base
        },
        DICUSTOMFORCE {
            cSamples: 4097,
            ..base
        },
        DICUSTOMFORCE {
            rglForceData: core::ptr::null_mut(),
            ..base
        },
    ];
    for mut parameters in invalid {
        let effect = DIEFFECT {
            cbTypeSpecificParams: size_of::<DICUSTOMFORCE>() as u32,
            lpvTypeSpecificParams: (&raw mut parameters).cast(),
            ..empty_effect()
        };
        assert_eq!(
            rejected(effect_id::custom_force(), &effect, DIEP_TYPESPECIFICPARAMS),
            DIERR_INVALIDPARAM,
            "{parameters:?}"
        );
    }
}

#[test]
fn maximum_custom_samples_are_read_exactly_at_a_guard_page() {
    let mut page = GuardedPage::new();
    let samples: Vec<i32> = (0..4096).map(|i| (i % 20_001) - 10_000).collect();
    let data = page.place_slice(&samples);
    let mut parameters = DICUSTOMFORCE {
        cChannels: 1,
        dwSamplePeriod: 1000,
        cSamples: 4096,
        rglForceData: data,
    };
    let effect = DIEFFECT {
        cbTypeSpecificParams: size_of::<DICUSTOMFORCE>() as u32,
        lpvTypeSpecificParams: (&raw mut parameters).cast(),
        ..empty_effect()
    };
    let result =
        marshal(effect_id::custom_force(), &effect, DIEP_TYPESPECIFICPARAMS).expect("4096 samples");
    assert_eq!(
        result.definition.parameters,
        EffectParameters::Custom {
            samples: samples.clone()
        }
    );

    // An out-of-range last sample rejects the whole effect.
    let mut bad = samples;
    bad[4095] = 10_001;
    parameters.rglForceData = page.place_slice(&bad);
    let effect = DIEFFECT {
        cbTypeSpecificParams: size_of::<DICUSTOMFORCE>() as u32,
        lpvTypeSpecificParams: (&raw mut parameters).cast(),
        ..empty_effect()
    };
    assert_eq!(
        rejected(effect_id::custom_force(), &effect, DIEP_TYPESPECIFICPARAMS),
        DIERR_INVALIDPARAM
    );
}

#[test]
fn unknown_effect_ids_are_unsupported() {
    for id in [11u32, 12, 0xFF, 0x101, 0x1_0000, u32::MAX] {
        assert_eq!(
            rejected(id, &empty_effect(), DIEP_GAIN),
            DIERR_UNSUPPORTED,
            "id {id}"
        );
    }
    // A short dwSize is reported before the effect id (legacy order).
    let short = DIEFFECT {
        dwSize: 4,
        ..Default::default()
    };
    assert_eq!(rejected(u32::MAX, &short, 0), DIERR_INVALIDPARAM);
}

#[test]
fn download_flags_outside_the_accepted_set_are_rejected_first() {
    for flags in [0x400u32, 0x800, 0x0100_0000, 0x1000_0000, u32::MAX] {
        // SAFETY: the effect pointer is poisoned; flags are checked before it is read.
        let result = unsafe { marshal_download(effect_id::constant(), poison(), flags) };
        assert_eq!(result.unwrap_err(), DIERR_INVALIDPARAM, "flags {flags:#x}");
    }
}

#[test]
fn download_control_flags_are_decoded() {
    let effect = empty_effect();
    let decode = |flags| {
        // SAFETY: complete DIEFFECT with nothing selected that carries pointers.
        unsafe { marshal_download(effect_id::constant(), &effect, flags) }.expect("flags")
    };
    let plain = decode(0);
    assert!(!plain.validate_only && !plain.start && plain.restart);
    let start = decode(DIEP_START);
    assert!(start.start && start.restart);
    let no_restart = decode(DIEP_START | DIEP_NORESTART);
    assert!(no_restart.start && !no_restart.restart);
    assert!(decode(DIEP_NODOWNLOAD).validate_only);
}

#[test]
fn trigger_flags_are_accepted_and_ignored() {
    let effect = DIEFFECT {
        dwTriggerButton: 3,
        dwTriggerRepeatInterval: 77,
        ..empty_effect()
    };
    let result = marshal(
        effect_id::constant(),
        &effect,
        DIEP_TRIGGERBUTTON | DIEP_TRIGGERREPEATINTERVAL,
    )
    .expect("trigger flags");
    assert_eq!(result.mask, EffectUpdateMask::empty());
}
