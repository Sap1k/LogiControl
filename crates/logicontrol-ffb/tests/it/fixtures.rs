// SPDX-License-Identifier: GPL-3.0-or-later

//! The provider's ABI facts and mapping tables against the legacy fixtures:
//! `di_layout.{x86,x64}.json` (MSVC struct layouts, constants, HRESULTs, IID)
//! and `provider_mapping.json` (hand-extracted legacy tables).

mod common;

use common::{Fake, driver_with, effect_id, fixture, layout_fixture, parse_hex};
use logicontrol_ffb::com::{CLSID_LOGICONTROL_FFB, IID_IDIRECTINPUTEFFECTDRIVER};
use logicontrol_ffb::di;
use logicontrol_ffb::driver::{
    DRIVER_VERSION, FIRMWARE_REVISION, device_command, device_load, device_state_flags,
    effect_status_flags,
};
use logicontrol_ffb::hresult::{self, HRESULT, map_result};
use logicontrol_ffb::marshal::{ACCEPTED_DOWNLOAD_FLAGS, default_definition, marshal_effect};
use logicontrol_protocol::ipc::ResultCode;
use logicontrol_protocol::model::{
    EffectCommon, EffectParameters, EffectPlaybackState, EffectUpdateMask, ProviderDeviceState,
};
use serde_json::Value;
use windows::Win32::Devices::HumanInterfaceDevice as win;
use windows::core::{GUID, Interface};

fn as_u64(value: &Value) -> u64 {
    value
        .as_u64()
        .unwrap_or_else(|| panic!("not a u64: {value}"))
}

fn guid_text(guid: &GUID) -> String {
    format!("{{{guid:?}}}").to_uppercase()
}

#[test]
fn struct_layouts_match_the_msvc_fixture_for_this_target() {
    let fixture = layout_fixture();
    assert_eq!(
        as_u64(&fixture["pointer_size"]) as usize,
        size_of::<usize>()
    );
    let structs = &fixture["structs"];
    for layout in di::LAYOUTS {
        let expected = &structs[layout.name];
        assert!(expected.is_object(), "{} missing from fixture", layout.name);
        assert_eq!(
            layout.size as u64,
            as_u64(&expected["size"]),
            "size of {}",
            layout.name
        );
        let fields = expected["fields"].as_array().expect("fields");
        for field in layout.fields {
            let entry = fields
                .iter()
                .find(|f| f["name"] == field.name)
                .unwrap_or_else(|| panic!("{}.{} missing from fixture", layout.name, field.name));
            assert_eq!(
                field.offset as u64,
                as_u64(&entry["offset"]),
                "{}.{}",
                layout.name,
                field.name
            );
            assert_eq!(
                field.size as u64,
                as_u64(&entry["size"]),
                "{}.{}",
                layout.name,
                field.name
            );
        }
        // Every field the fixture lists is covered by the Rust table.
        for entry in fields {
            let name = entry["name"].as_str().expect("name");
            assert!(
                layout.fields.iter().any(|f| f.name == name),
                "{}.{name} not asserted",
                layout.name
            );
        }
    }
}

/// Every DirectInput constant in the fixture that the `windows` crate defines
/// must match, and every constant the provider uses must be in the fixture.
#[test]
fn constants_match_the_fixture_and_the_windows_crate() {
    let fixture = layout_fixture();
    let constants = fixture["constants"].as_object().expect("constants");
    let windows_values: &[(&str, u32)] = &[
        ("DIEP_DURATION", win::DIEP_DURATION),
        ("DIEP_SAMPLEPERIOD", win::DIEP_SAMPLEPERIOD),
        ("DIEP_GAIN", win::DIEP_GAIN),
        ("DIEP_TRIGGERBUTTON", win::DIEP_TRIGGERBUTTON),
        (
            "DIEP_TRIGGERREPEATINTERVAL",
            win::DIEP_TRIGGERREPEATINTERVAL,
        ),
        ("DIEP_AXES", win::DIEP_AXES),
        ("DIEP_DIRECTION", win::DIEP_DIRECTION),
        ("DIEP_ENVELOPE", win::DIEP_ENVELOPE),
        ("DIEP_TYPESPECIFICPARAMS", win::DIEP_TYPESPECIFICPARAMS),
        ("DIEP_STARTDELAY", win::DIEP_STARTDELAY),
        ("DIEP_ALLPARAMS_DX5", win::DIEP_ALLPARAMS_DX5),
        ("DIEP_ALLPARAMS", win::DIEP_ALLPARAMS),
        ("DIEP_START", win::DIEP_START),
        ("DIEP_NORESTART", win::DIEP_NORESTART),
        ("DIEP_NODOWNLOAD", win::DIEP_NODOWNLOAD),
        ("DIEB_NOTRIGGER", win::DIEB_NOTRIGGER),
        ("DIES_SOLO", win::DIES_SOLO),
        ("DIES_NODOWNLOAD", win::DIES_NODOWNLOAD),
        ("DISFFC_RESET", win::DISFFC_RESET),
        ("DISFFC_STOPALL", win::DISFFC_STOPALL),
        ("DISFFC_PAUSE", win::DISFFC_PAUSE),
        ("DISFFC_CONTINUE", win::DISFFC_CONTINUE),
        ("DISFFC_SETACTUATORSON", win::DISFFC_SETACTUATORSON),
        ("DISFFC_SETACTUATORSOFF", win::DISFFC_SETACTUATORSOFF),
        ("DIGFFS_EMPTY", win::DIGFFS_EMPTY),
        ("DIGFFS_STOPPED", win::DIGFFS_STOPPED),
        ("DIGFFS_PAUSED", win::DIGFFS_PAUSED),
        ("DIGFFS_ACTUATORSON", win::DIGFFS_ACTUATORSON),
        ("DIGFFS_ACTUATORSOFF", win::DIGFFS_ACTUATORSOFF),
        ("DIGFFS_POWERON", win::DIGFFS_POWERON),
        ("DIGFFS_POWEROFF", win::DIGFFS_POWEROFF),
        ("DIGFFS_SAFETYSWITCHON", win::DIGFFS_SAFETYSWITCHON),
        ("DIGFFS_SAFETYSWITCHOFF", win::DIGFFS_SAFETYSWITCHOFF),
        ("DIGFFS_USERFFSWITCHON", win::DIGFFS_USERFFSWITCHON),
        ("DIGFFS_USERFFSWITCHOFF", win::DIGFFS_USERFFSWITCHOFF),
        ("DIGFFS_DEVICELOST", win::DIGFFS_DEVICELOST),
        ("DIEGES_PLAYING", win::DIEGES_PLAYING),
        ("DIEGES_EMULATED", win::DIEGES_EMULATED),
        ("DIEFF_OBJECTIDS", win::DIEFF_OBJECTIDS),
        ("DIEFF_OBJECTOFFSETS", win::DIEFF_OBJECTOFFSETS),
        ("DIEFF_CARTESIAN", win::DIEFF_CARTESIAN),
        ("DIEFF_POLAR", win::DIEFF_POLAR),
        ("DIEFF_SPHERICAL", win::DIEFF_SPHERICAL),
        ("DIEFT_ALL", win::DIEFT_ALL),
        ("DIEFT_CONSTANTFORCE", win::DIEFT_CONSTANTFORCE),
        ("DIEFT_RAMPFORCE", win::DIEFT_RAMPFORCE),
        ("DIEFT_PERIODIC", win::DIEFT_PERIODIC),
        ("DIEFT_CONDITION", win::DIEFT_CONDITION),
        ("DIEFT_CUSTOMFORCE", win::DIEFT_CUSTOMFORCE),
        ("DIEFT_HARDWARE", win::DIEFT_HARDWARE),
        ("DIEFT_FFATTACK", win::DIEFT_FFATTACK),
        ("DIEFT_FFFADE", win::DIEFT_FFFADE),
        ("DIEFT_SATURATION", win::DIEFT_SATURATION),
        ("DIEFT_POSNEGCOEFFICIENTS", win::DIEFT_POSNEGCOEFFICIENTS),
        ("DIEFT_POSNEGSATURATION", win::DIEFT_POSNEGSATURATION),
        ("DIEFT_DEADBAND", win::DIEFT_DEADBAND),
        ("DIEFT_STARTDELAY", win::DIEFT_STARTDELAY),
        ("DI_FFNOMINALMAX", win::DI_FFNOMINALMAX),
    ];
    for (name, value) in windows_values {
        let expected = constants
            .get(*name)
            .unwrap_or_else(|| panic!("{name} missing"));
        assert_eq!(u64::from(*value), as_u64(expected), "windows crate {name}");
    }
    for (name, value) in di::CONSTANTS {
        let expected = constants
            .get(*name)
            .unwrap_or_else(|| panic!("{name} missing"));
        assert_eq!(u64::from(*value), as_u64(expected), "provider {name}");
    }
    // Every fixture constant in the families the provider uses is checked.
    for name in constants.keys() {
        let family = [
            "DIEP_", "DIES_", "DISFFC_", "DIGFFS_", "DIEGES_", "DIEFF_", "DIEFT_",
        ];
        if family.iter().any(|prefix| name.starts_with(prefix)) {
            assert!(
                windows_values.iter().any(|(n, _)| n == name),
                "{name} not compared"
            );
        }
    }
    assert_eq!(as_u64(&constants["DI_FFNOMINALMAX"]), 10_000);
}

#[test]
fn hresults_match_the_fixture() {
    let fixture = layout_fixture();
    let hresults = fixture["hresults"].as_object().expect("hresults");
    let mut compared = 0;
    for (name, value) in hresult::ALL {
        let Some(expected) = hresults.get(*name) else {
            // E_UNEXPECTED is not in the fixture (the legacy DLL never returned it).
            assert_eq!(*name, "E_UNEXPECTED");
            assert_eq!(value.0 as u32, 0x8000_FFFF);
            continue;
        };
        let expected_hex = parse_hex(expected["hex"].as_str().expect("hex"));
        assert_eq!(value.0 as u32, expected_hex, "{name}");
        assert_eq!(
            i64::from(value.0),
            expected["i32"].as_i64().expect("i32"),
            "{name}"
        );
        compared += 1;
    }
    assert_eq!(compared, hresult::ALL.len() - 1);
}

#[test]
fn interface_and_class_ids_match() {
    let fixture = layout_fixture();
    assert_eq!(
        guid_text(&IID_IDIRECTINPUTEFFECTDRIVER),
        fixture["guids"]["IID_IDirectInputEffectDriver"]
            .as_str()
            .expect("iid")
    );
    assert_eq!(
        IID_IDIRECTINPUTEFFECTDRIVER,
        win::IDirectInputEffectDriver::IID
    );
    assert_eq!(
        logicontrol_ffb::com::IID_ICLASSFACTORY,
        windows::Win32::System::Com::IClassFactory::IID
    );
    assert_eq!(
        logicontrol_ffb::com::IID_IUNKNOWN,
        windows::core::IUnknown::IID
    );
    assert_eq!(
        guid_text(&CLSID_LOGICONTROL_FFB),
        "{32FC17A4-0050-419A-BB41-59B228B5CFF4}"
    );

    // One source of truth: the CLSID the DLL answers is the one setup registers.
    assert_eq!(
        guid_text(&CLSID_LOGICONTROL_FFB),
        logicontrol_protocol::provider_registry::PROVIDER_CLSID_STRING
    );

    let plan = fixture_registration_clsid();
    assert_eq!(plan, "{32FC17A4-0050-419A-BB41-59B228B5CFF4}");
}

/// The CLSID in the legacy registration plan (what setup registers).
fn fixture_registration_clsid() -> String {
    let plan = fixture("registration_plan.json");
    let text = plan.to_string().to_uppercase();
    assert!(
        text.contains("32FC17A4-0050-419A-BB41-59B228B5CFF4"),
        "registration plan CLSID"
    );
    "{32FC17A4-0050-419A-BB41-59B228B5CFF4}".to_owned()
}

// --- provider_mapping.json ------------------------------------------------

fn mapping() -> Value {
    fixture("provider_mapping.json")
}

#[test]
fn effect_ids_map_to_kinds_and_presets() {
    let mapping = mapping();
    let table = &mapping["effect_id_to_kind"];
    let entries = table["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 12);
    let defaults = &mapping["defaults_before_marshalling"]["fields"];
    for entry in entries {
        let id = as_u64(&entry["effect_id"]) as u32;
        let definition = default_definition(id).expect("known id");
        assert_eq!(
            u64::from(definition.kind() as u8),
            as_u64(&entry["kind_id"]),
            "id {id}"
        );

        // Unmasked common fields carry the legacy defaults.
        let common = &definition.common;
        assert_eq!(
            u64::from(common.duration_us),
            as_u64(&defaults["duration_us"])
        );
        assert_eq!(common.duration_us, EffectCommon::INFINITE_DURATION);
        assert_eq!(
            u64::from(common.start_delay_us),
            as_u64(&defaults["start_delay_us"])
        );
        assert_eq!(
            i64::from(common.gain),
            defaults["gain"].as_i64().expect("gain")
        );
        assert_eq!(
            i64::from(common.direction),
            defaults["direction"].as_i64().expect("dir")
        );
        assert_eq!(u64::from(common.axis), as_u64(&defaults["axis_identifier"]));
        assert!(common.envelope.is_none() && defaults["envelope"].is_null());

        let preset = &entry["preset"];
        let expected_sample_period = preset
            .get("sample_period_us")
            .map_or_else(|| as_u64(&defaults["sample_period_us"]), as_u64);
        assert_eq!(
            u64::from(common.sample_period_us),
            expected_sample_period,
            "id {id}"
        );
        match &definition.parameters {
            EffectParameters::Periodic {
                magnitude,
                offset,
                phase,
                period_us,
                ..
            } => {
                assert_eq!(
                    u64::from(*period_us),
                    as_u64(&preset["period_us"]),
                    "id {id}"
                );
                assert_eq!((*magnitude, *offset, *phase), (0, 0, 0));
            }
            EffectParameters::Custom { samples } => {
                let expected: Vec<i32> = preset["samples"]
                    .as_array()
                    .expect("samples")
                    .iter()
                    .map(|s| s.as_i64().expect("sample") as i32)
                    .collect();
                assert_eq!(samples, &expected);
            }
            EffectParameters::Constant { magnitude } => {
                assert!(preset.as_object().is_some_and(|p| p.is_empty()));
                assert_eq!(*magnitude, 0);
            }
            EffectParameters::Ramp { start, end } => {
                assert!(preset.as_object().is_some_and(|p| p.is_empty()));
                assert_eq!((*start, *end), (0, 0));
            }
            EffectParameters::Condition(condition) => {
                assert!(preset.as_object().is_some_and(|p| p.is_empty()));
                assert_eq!(
                    (
                        condition.offset,
                        condition.positive_coefficient,
                        condition.negative_coefficient,
                        condition.positive_saturation,
                        condition.negative_saturation,
                        condition.dead_band
                    ),
                    (0, 0, 0, 0, 0, 0)
                );
            }
        }
    }
    // The ids in the table are exactly the ones the provider knows.
    let known = [
        effect_id::constant(),
        effect_id::ramp(),
        effect_id::square(),
        effect_id::sine(),
        effect_id::triangle(),
        effect_id::sawtooth_up(),
        effect_id::sawtooth_down(),
        effect_id::spring(),
        effect_id::damper(),
        effect_id::inertia(),
        effect_id::friction(),
        effect_id::custom_force(),
    ];
    for id in 0..=0x200u32 {
        assert_eq!(
            default_definition(id).is_ok(),
            known.contains(&id),
            "id {id}"
        );
    }
    assert_eq!(table["otherwise"]["hresult"], "DIERR_UNSUPPORTED");
    assert_eq!(
        default_definition(11).unwrap_err(),
        hresult::DIERR_UNSUPPORTED
    );
}

#[test]
fn diep_flags_map_to_update_mask_bits() {
    let mapping = mapping();
    let entries = mapping["defaults_before_marshalling"].clone();
    assert!(entries.is_object());
    let table = mapping["diep_flag_to_update_mask"]["entries"]
        .as_array()
        .expect("entries");
    assert_eq!(table.len(), 10);
    for entry in table {
        let flag = as_u64(&entry["diep_value"]) as u32;
        let expected_mask = as_u64(&entry["mask_value"]) as u16;
        let mask = mask_for_single_flag(flag);
        assert_eq!(mask.bits(), expected_mask, "{}", entry["diep"]);
    }
    let control = mapping["diep_flag_to_update_mask"]["download_control_flags"]
        .as_array()
        .expect("control flags");
    let mut control_bits = 0u32;
    for entry in control {
        control_bits |= as_u64(&entry["value"]) as u32;
    }
    assert_eq!(ACCEPTED_DOWNLOAD_FLAGS, win::DIEP_ALLPARAMS | control_bits);
}

/// The update mask produced by one `DIEP_*` flag with a fully valid effect.
fn mask_for_single_flag(flag: u32) -> EffectUpdateMask {
    let mut axis = 0u32;
    let mut direction = 1i32;
    let mut envelope = win::DIENVELOPE {
        dwSize: size_of::<win::DIENVELOPE>() as u32,
        ..Default::default()
    };
    let mut constant = win::DICONSTANTFORCE { lMagnitude: 1 };
    let effect = win::DIEFFECT {
        dwSize: size_of::<win::DIEFFECT>() as u32,
        dwFlags: win::DIEFF_CARTESIAN,
        cAxes: 1,
        rgdwAxes: &mut axis,
        rglDirection: &mut direction,
        lpEnvelope: &mut envelope,
        cbTypeSpecificParams: size_of::<win::DICONSTANTFORCE>() as u32,
        lpvTypeSpecificParams: (&raw mut constant).cast(),
        ..Default::default()
    };
    // SAFETY: every pointer in `effect` is valid for its declared size.
    unsafe { marshal_effect(effect_id::constant(), &effect, flag) }
        .expect("valid single-flag update")
        .mask
}

#[test]
fn disffc_commands_map_to_device_commands() {
    let mapping = mapping();
    let table = &mapping["disffc_to_device_command"];
    for entry in table["entries"].as_array().expect("entries") {
        let disffc = as_u64(&entry["disffc_value"]) as u32;
        let command = device_command(disffc).unwrap_or_else(|| panic!("{}", entry["disffc"]));
        assert_eq!(
            u64::from(command as u8),
            as_u64(&entry["device_command_value"])
        );
    }
    assert_eq!(table["otherwise"]["hresult"], "E_INVALIDARG");
    for value in [0u32, 3, 6, 7, 12, 64, 0x3F, u32::MAX] {
        assert_eq!(device_command(value), None, "{value:#x}");
    }
}

#[test]
fn result_codes_map_to_hresults() {
    let mapping = mapping();
    let hresults = layout_fixture()["hresults"].clone();
    let table = &mapping["broker_result_to_hresult"];
    for entry in table["entries"].as_array().expect("entries") {
        let code =
            ResultCode::try_from(entry["value"].as_i64().expect("value") as i32).expect("code");
        let expected = parse_hex(entry["hex"].as_str().expect("hex"));
        assert_eq!(map_result(code).0 as u32, expected, "{code:?}");
        let name = entry["hresult"].as_str().expect("name");
        assert_eq!(
            parse_hex(hresults[name]["hex"].as_str().expect("hex")),
            expected,
            "{name}"
        );
    }
    assert_eq!(table["otherwise"]["hresult"], "E_FAIL");
}

#[test]
fn get_versions_values_match() {
    let mapping = mapping();
    let versions = &mapping["get_versions"];
    assert_eq!(
        u64::from(FIRMWARE_REVISION),
        as_u64(&versions["dwFirmwareRevision"])
    );
    assert_eq!(
        u64::from(FIRMWARE_REVISION),
        as_u64(&versions["dwHardwareRevision"])
    );
    assert_eq!(
        u64::from(DRIVER_VERSION),
        as_u64(&versions["dwFFDriverVersion"])
    );

    // And through the real vtable.
    let fake = Fake::new();
    let driver = driver_with(&fake);
    let mut out = win::DIDRIVERVERSIONS {
        dwSize: size_of::<win::DIDRIVERVERSIONS>() as u32,
        ..Default::default()
    };
    assert_eq!(driver.get_versions_raw(&mut out), HRESULT(0));
    assert_eq!(
        (
            out.dwFirmwareRevision,
            out.dwHardwareRevision,
            out.dwFFDriverVersion
        ),
        (0x1322, 0x1322, 0x0002_0000)
    );
    assert_eq!(driver.release(), 0);
}

#[test]
fn force_feedback_state_flags_and_load_match() {
    let mapping = mapping();
    let state = &mapping["get_force_feedback_state"];
    assert_eq!(
        u64::from(
            device_state_flags(&ProviderDeviceState {
                actuators_enabled: true,
                ..Default::default()
            }) & !win::DIGFFS_ACTUATORSON
        ),
        as_u64(&state["dwState"]["always_value"])
    );
    for example in state["dwState"]["examples"].as_array().expect("examples") {
        let reported = ProviderDeviceState {
            paused: example["paused"].as_bool().expect("paused"),
            actuators_enabled: example["actuators_enabled"].as_bool().expect("actuators"),
            // Ignored by the provider.
            has_active_effects: true,
            ready: true,
            emergency_stop_latched: true,
            downloaded_effect_count: 0,
        };
        assert_eq!(
            u64::from(device_state_flags(&reported)),
            as_u64(&example["dwState"])
        );
    }
    for example in state["dwLoad"]["examples"].as_array().expect("examples") {
        let downloaded = as_u64(&example["downloaded"]) as u32;
        assert_eq!(
            u64::from(device_load(downloaded)),
            as_u64(&example["dwLoad"])
        );
    }
    // Recorded deviation from the legacy formula: the C++ multiplied in
    // unsigned 32 bits, so counts above u32::MAX / 100 wrapped. The Rust
    // driver multiplies in 64 bits and saturates at 100 %. Every fixture
    // example above (counts 0..=16, the only values a valid broker reports)
    // is unchanged.
    let legacy = |count: u32| (count.wrapping_mul(100) / 16).min(100);
    // count u32::MAX: legacy 100 (the wrapped product still exceeds 1600), new 100.
    assert_eq!(legacy(u32::MAX), 100);
    assert_eq!(device_load(u32::MAX), 100);
    // count 42 949 673: legacy 0 (42 949 673 * 100 wraps to 4), new 100.
    assert_eq!(legacy(42_949_673), 0);
    assert_eq!(device_load(42_949_673), 100);
    // Agreement wherever the legacy product did not wrap.
    for count in [0, 1, 15, 16, 17, 1000, u32::MAX / 100] {
        assert_eq!(device_load(count), legacy(count), "count {count}");
    }
}

#[test]
fn effect_status_matches() {
    let mapping = mapping();
    for entry in mapping["get_effect_status"]["entries"]
        .as_array()
        .expect("entries")
    {
        let state = EffectPlaybackState::try_from(as_u64(&entry["value"]) as u8).expect("state");
        let expected = if entry["status"].is_u64() {
            0
        } else {
            win::DIEGES_PLAYING
        };
        assert_eq!(effect_status_flags(state), expected, "{state:?}");
    }
}
