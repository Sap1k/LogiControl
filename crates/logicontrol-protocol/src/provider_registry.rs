// SPDX-License-Identifier: GPL-3.0-or-later

//! What the DirectInput provider registers, as plain data.
//!
//! Ported from `tools/install/Register-Development.ps1` and the provider's
//! `EffectMarshaller` tables; every byte is pinned by
//! `fixtures/legacy/registration_plan.json` and `fixtures/legacy/di_layout.*.json`.
//! The provider DLL uses the effect-ID table to translate DirectInput effect
//! IDs; the setup tool writes the registry values. Nothing here touches the
//! registry.

use crate::catalog::CATALOG;
use crate::model::ForceEffectKind;
use uuid::Uuid;

/// Length of a GUID in registry form, `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`.
const GUID_TEXT_LEN: usize = 38;

/// `uuid` in registry form: braced, hyphenated, upper-case hex.
const fn registry_form(uuid: Uuid) -> [u8; GUID_TEXT_LEN] {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let bytes = uuid.as_bytes();
    let mut out = [0u8; GUID_TEXT_LEN];
    out[0] = b'{';
    let mut at = 1;
    let mut index = 0;
    while index < bytes.len() {
        if matches!(index, 4 | 6 | 8 | 10) {
            out[at] = b'-';
            at += 1;
        }
        out[at] = DIGITS[(bytes[index] >> 4) as usize];
        out[at + 1] = DIGITS[(bytes[index] & 0x0F) as usize];
        at += 2;
        index += 1;
    }
    out[at] = b'}';
    out
}

/// `prefix` followed by `suffix`; fails to compile unless `N` is their total length.
const fn concat<const N: usize>(prefix: &str, suffix: &str) -> [u8; N] {
    let (prefix, suffix) = (prefix.as_bytes(), suffix.as_bytes());
    assert!(prefix.len() + suffix.len() == N);
    let mut out = [0u8; N];
    let mut index = 0;
    while index < N {
        out[index] = if index < prefix.len() {
            prefix[index]
        } else {
            suffix[index - prefix.len()]
        };
        index += 1;
    }
    out
}

/// Text built by the const functions above; it is ASCII by construction, so
/// the conversion is checked at compile time.
const fn as_str(bytes: &'static [u8]) -> &'static str {
    match core::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => panic!("registry text must be UTF-8"),
    }
}

/// COM class ID of the LogiControl DirectInput effect driver.
pub const PROVIDER_CLSID: Uuid = Uuid::from_u128(0x32FC17A4_0050_419A_BB41_59B228B5CFF4);
/// [`PROVIDER_CLSID`] in registry form (braced, upper case).
pub const PROVIDER_CLSID_STRING: &str = as_str(&PROVIDER_CLSID_TEXT);
const PROVIDER_CLSID_TEXT: [u8; GUID_TEXT_LEN] = registry_form(PROVIDER_CLSID);
/// Default value of the COM class key.
pub const COM_CLASS_NAME: &str = "LogiControl DirectInput FFB Provider";
/// `InprocServer32\ThreadingModel` (`REG_SZ`).
pub const COM_THREADING_MODEL: &str = "Both";

/// `HKLM\SOFTWARE\Classes\CLSID\{clsid}` (64-bit DLL); relative to `HKLM`.
pub const COM_CLASS_KEY_64: &str = as_str(&COM_CLASS_KEY_64_TEXT);
const COM_CLASS_ROOT_64: &str = "SOFTWARE\\Classes\\CLSID\\";
const COM_CLASS_KEY_64_TEXT: [u8; COM_CLASS_ROOT_64.len() + GUID_TEXT_LEN] =
    concat(COM_CLASS_ROOT_64, PROVIDER_CLSID_STRING);
/// `HKLM\SOFTWARE\Classes\WOW6432Node\CLSID\{clsid}` (32-bit DLL); relative to `HKLM`.
pub const COM_CLASS_KEY_32: &str = as_str(&COM_CLASS_KEY_32_TEXT);
const COM_CLASS_ROOT_32: &str = "SOFTWARE\\Classes\\WOW6432Node\\CLSID\\";
const COM_CLASS_KEY_32_TEXT: [u8; COM_CLASS_ROOT_32.len() + GUID_TEXT_LEN] =
    concat(COM_CLASS_ROOT_32, PROVIDER_CLSID_STRING);

/// Joystick OEM key, below which each product has `VID_046D&PID_xxxx`. The
/// installer writes it under both `HKLM` and `HKCU`.
pub const OEM_BASE_KEY: &str =
    "SYSTEM\\CurrentControlSet\\Control\\MediaProperties\\PrivateProperties\\Joystick\\OEM";

/// Native-mode product IDs the provider is registered for, in installer order:
/// Driving Force GT, G27, G25, Driving Force Pro. These are the preferred
/// presentations of the wheel catalog, in catalog order.
pub const SUPPORTED_PRODUCT_IDS: [u16; 4] = {
    let mut ids = [0; 4];
    assert!(CATALOG.len() == ids.len());
    let mut index = 0;
    while index < ids.len() {
        ids[index] = CATALOG[index].preferred_product_id();
        index += 1;
    }
    ids
};

/// `VID_046D&PID_C29A`-style OEM subkey name for `product_id` (upper-case hex).
pub fn oem_key_name(product_id: u16) -> String {
    format!(
        "VID_{:04X}&PID_{product_id:04X}",
        crate::catalog::LOGITECH_VENDOR_ID
    )
}

/// `<oem>\OEMForceFeedback` `Attributes` (`REG_BINARY`, `DIFFDEVICEATTRIBUTES`:
/// flags 0, FFSamplePeriod 8000 us, FFMinTimeResolution 8000 us).
pub const OEM_FORCE_FEEDBACK_ATTRIBUTES: [u8; 12] =
    [0, 0, 0, 0, 0x40, 0x1F, 0, 0, 0x40, 0x1F, 0, 0];

/// `<oem>\Axes\0` `Attributes` (`REG_BINARY`): `JOYREGHWVALUES`-style
/// `FFACTUATOR | ASPECTPOSITION`, Generic Desktop / X.
pub const AXIS_ATTRIBUTES: [u8; 8] = [1, 1, 0, 0, 1, 0, 48, 0];

/// `<oem>\Axes\0` `FFAttributes` (`REG_BINARY`): 10 N maximum, 256 force gradations.
pub const AXIS_FF_ATTRIBUTES: [u8; 8] = [10, 0, 0, 0, 0, 1, 0, 0];

/// `dwStaticParams`/`dwDynamicParams` for software-rendered effects
/// (`DIEP_DURATION | SAMPLEPERIOD | GAIN | AXES | DIRECTION | ENVELOPE | TYPESPECIFICPARAMS | STARTDELAY`).
pub const SOFTWARE_EFFECT_PARAMS: u32 = 0x0000_03E5;
/// Parameters for condition effects (no envelope).
pub const CONDITION_EFFECT_PARAMS: u32 = 0x0000_0365;
/// Parameters for the custom force (software parameters plus `DIEP_SAMPLEPERIOD`).
pub const CUSTOM_EFFECT_PARAMS: u32 = SOFTWARE_EFFECT_PARAMS | 2;
/// `dwCoords`: `DIEFF_CARTESIAN`.
pub const EFFECT_COORDS: u32 = 0x10;

/// One effect the provider registers under `<oem>\OEMForceFeedback\Effects\{guid}`.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct EffectRegistration {
    /// `DIEFFECTATTRIBUTES.dwEffectId`, the ID DirectInput passes to the driver.
    pub effect_id: u32,
    /// The DirectInput effect GUID (`GUID_ConstantForce` and so on).
    pub guid: Uuid,
    /// [`Self::guid`] in registry form (braced, upper case); the effect key name.
    pub guid_string: &'static str,
    /// Default value of the effect key.
    pub name: &'static str,
    /// The wire kind the provider maps this effect to.
    pub kind: ForceEffectKind,
    /// `dwEffType` (`DIEFT_*`).
    pub effect_type: u32,
    /// `dwStaticParams` (`DIEP_*` bits).
    pub static_params: u32,
    /// `dwDynamicParams` (`DIEP_*` bits).
    pub dynamic_params: u32,
    /// `dwCoords`.
    pub coords: u32,
}

impl EffectRegistration {
    /// The 20-byte `DIEFFECTATTRIBUTES` written as `Attributes` (`REG_BINARY`):
    /// five little-endian `u32`s, id, type, static, dynamic, coords.
    pub const fn attributes(&self) -> [u8; 20] {
        let values = [
            self.effect_id,
            self.effect_type,
            self.static_params,
            self.dynamic_params,
            self.coords,
        ];
        let mut out = [0u8; 20];
        let mut index = 0;
        while index < values.len() {
            let bytes = values[index].to_le_bytes();
            out[index * 4] = bytes[0];
            out[index * 4 + 1] = bytes[1];
            out[index * 4 + 2] = bytes[2];
            out[index * 4 + 3] = bytes[3];
            index += 1;
        }
        out
    }
}

const DIEFT_CONSTANT: u32 = 0x0000_8601;
const DIEFT_RAMP: u32 = 0x0000_8602;
const DIEFT_PERIODIC: u32 = 0x0000_8603;
const DIEFT_CONDITION: u32 = 0x0000_D804;
const DIEFT_CUSTOM: u32 = 0x0000_8605;

/// Every DirectInput effect GUID is `13541C2x-8E33-11D0-9AD0-00A0C9A06E35`.
const fn directinput_effect_guid(low_nibble: u8) -> Uuid {
    Uuid::from_u128(
        ((0x1354_1C20_u128 + low_nibble as u128) << 96) | 0x8E33_11D0_9AD0_00A0_C9A0_6E35_u128,
    )
}

/// One [`EffectRegistration`]; the GUID and its registry form are derived
/// from `guid_low`, the last digit of the GUID's first group.
macro_rules! effect {
    ($effect_id:expr, $guid_low:expr, $name:expr, $kind:expr, $effect_type:expr, $params:expr) => {{
        const GUID: Uuid = directinput_effect_guid($guid_low);
        const GUID_TEXT: [u8; GUID_TEXT_LEN] = registry_form(GUID);
        EffectRegistration {
            effect_id: $effect_id,
            guid: GUID,
            guid_string: as_str(&GUID_TEXT),
            name: $name,
            kind: $kind,
            effect_type: $effect_type,
            static_params: $params,
            dynamic_params: $params,
            coords: EFFECT_COORDS,
        }
    }};
}

/// Every effect the provider registers, in installer order. Effect IDs
/// `0..=10` and `0x100`; any other ID is `DIERR_UNSUPPORTED`.
pub static EFFECT_REGISTRATIONS: [EffectRegistration; 12] = [
    effect!(
        0,
        0x0,
        "Constant",
        ForceEffectKind::Constant,
        DIEFT_CONSTANT,
        SOFTWARE_EFFECT_PARAMS
    ),
    effect!(
        1,
        0x1,
        "Ramp Force",
        ForceEffectKind::Ramp,
        DIEFT_RAMP,
        SOFTWARE_EFFECT_PARAMS
    ),
    effect!(
        2,
        0x2,
        "Square Wave",
        ForceEffectKind::Square,
        DIEFT_PERIODIC,
        SOFTWARE_EFFECT_PARAMS
    ),
    effect!(
        3,
        0x3,
        "Sine Wave",
        ForceEffectKind::Sine,
        DIEFT_PERIODIC,
        SOFTWARE_EFFECT_PARAMS
    ),
    effect!(
        4,
        0x4,
        "Triangle Wave",
        ForceEffectKind::Triangle,
        DIEFT_PERIODIC,
        SOFTWARE_EFFECT_PARAMS
    ),
    effect!(
        5,
        0x5,
        "Sawtooth Up",
        ForceEffectKind::SawtoothUp,
        DIEFT_PERIODIC,
        SOFTWARE_EFFECT_PARAMS
    ),
    effect!(
        6,
        0x6,
        "Sawtooth Down",
        ForceEffectKind::SawtoothDown,
        DIEFT_PERIODIC,
        SOFTWARE_EFFECT_PARAMS
    ),
    effect!(
        7,
        0x7,
        "Spring",
        ForceEffectKind::Spring,
        DIEFT_CONDITION,
        CONDITION_EFFECT_PARAMS
    ),
    effect!(
        8,
        0x8,
        "Damper",
        ForceEffectKind::Damper,
        DIEFT_CONDITION,
        CONDITION_EFFECT_PARAMS
    ),
    effect!(
        9,
        0x9,
        "Inertia",
        ForceEffectKind::Inertia,
        DIEFT_CONDITION,
        CONDITION_EFFECT_PARAMS
    ),
    effect!(
        10,
        0xA,
        "Friction",
        ForceEffectKind::Friction,
        DIEFT_CONDITION,
        CONDITION_EFFECT_PARAMS
    ),
    effect!(
        0x100,
        0xB,
        "Custom Force",
        ForceEffectKind::Custom,
        DIEFT_CUSTOM,
        CUSTOM_EFFECT_PARAMS
    ),
];

/// The registration for a DirectInput effect ID.
pub fn registration_for_effect_id(effect_id: u32) -> Option<&'static EffectRegistration> {
    EFFECT_REGISTRATIONS
        .iter()
        .find(|registration| registration.effect_id == effect_id)
}

/// The wire kind for a DirectInput effect ID; `None` means `DIERR_UNSUPPORTED`.
pub fn kind_for_effect_id(effect_id: u32) -> Option<ForceEffectKind> {
    registration_for_effect_id(effect_id).map(|registration| registration.kind)
}

/// The registration whose GUID is `guid`.
pub fn registration_for_guid(guid: &Uuid) -> Option<&'static EffectRegistration> {
    EFFECT_REGISTRATIONS
        .iter()
        .find(|registration| registration.guid == *guid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry_form(uuid: &Uuid) -> String {
        format!("{{{}}}", uuid.hyphenated()).to_uppercase()
    }

    #[test]
    fn strings_match_guids() {
        assert_eq!(registry_form(&PROVIDER_CLSID), PROVIDER_CLSID_STRING);
        assert!(COM_CLASS_KEY_64.ends_with(PROVIDER_CLSID_STRING));
        assert!(COM_CLASS_KEY_32.ends_with(PROVIDER_CLSID_STRING));
        for registration in &EFFECT_REGISTRATIONS {
            assert_eq!(registry_form(&registration.guid), registration.guid_string);
        }
    }

    #[test]
    fn effect_id_lookup() {
        assert_eq!(kind_for_effect_id(9), Some(ForceEffectKind::Inertia));
        assert_eq!(kind_for_effect_id(10), Some(ForceEffectKind::Friction));
        assert_eq!(kind_for_effect_id(0x100), Some(ForceEffectKind::Custom));
        assert_eq!(kind_for_effect_id(11), None);
        assert_eq!(oem_key_name(0xC29A), "VID_046D&PID_C29A");
    }
}
