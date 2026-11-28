// SPDX-License-Identifier: GPL-3.0-or-later

//! What `register` writes, computed from `logicontrol_protocol::provider_registry`.
//!
//! The plan is pure data: building it reads neither the registry nor the file
//! system.

use crate::value::{Hive, KeyLocation, RegValue, View};
use logicontrol_protocol::provider_registry as pr;
use serde::Serialize;

// Key and value names that `provider_registry` does not carry (it holds the
// CLSID, the base paths and every byte; these are the fixed COM/DirectInput
// names around them, as `Register-Development.ps1` writes them).

/// COM server subkey. The registry is case-insensitive; this is the
/// conventional Windows spelling (the legacy script wrote `InProcServer32`).
pub const IN_PROC_SERVER_32: &str = "InprocServer32";
/// `REG_SZ` threading model value of [`IN_PROC_SERVER_32`].
pub const THREADING_MODEL: &str = "ThreadingModel";
/// Per-product DirectInput force-feedback subkey.
pub const OEM_FORCE_FEEDBACK: &str = "OEMForceFeedback";
/// Effect list below [`OEM_FORCE_FEEDBACK`].
pub const EFFECTS: &str = "Effects";
/// Per-product axis subkey.
pub const AXES: &str = "Axes";
/// The steering axis (X) below [`AXES`].
pub const AXIS_X: &str = "0";
/// `REG_BINARY` attributes value (force feedback, effect and axis keys).
pub const ATTRIBUTES: &str = "Attributes";
/// `REG_BINARY` axis force-feedback attributes value.
pub const FF_ATTRIBUTES: &str = "FFAttributes";
/// `REG_SZ` provider CLSID value of [`OEM_FORCE_FEEDBACK`].
pub const CLSID: &str = "CLSID";
/// The default (unnamed) value.
pub const DEFAULT: &str = "";

/// Hives the OEM data is written to, in write order. DirectInput reads the
/// joystick OEM data per user and per machine; the legacy installer wrote both
/// so either lookup finds the provider, and this tool does the same. `HKCU`
/// is the hive of the account the (elevated) tool runs as.
pub const OEM_HIVES: [Hive; 2] = [Hive::LocalMachine, Hive::CurrentUser];

/// Which step of the registration a key belongs to, in write order.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Section {
    /// The COM class in one registry view.
    Com,
    /// `OEMForceFeedback` with its effects.
    OemForceFeedback,
    /// `Axes\0`.
    Axes,
}

/// One value the plan writes.
#[derive(Clone, Eq, PartialEq, Debug, Serialize)]
pub struct PlannedValue {
    /// Value name (`""` = default value).
    pub name: &'static str,
    /// Type and data.
    #[serde(flatten)]
    pub value: RegValue,
}

/// One key the plan creates (if missing) and writes values into.
#[derive(Clone, Eq, PartialEq, Debug, Serialize)]
pub struct PlannedKey {
    /// The step it belongs to.
    pub section: Section,
    /// Where it is.
    #[serde(flatten)]
    pub key: KeyLocation,
    /// Values written into it, in write order (may be empty).
    pub values: Vec<PlannedValue>,
}

/// The complete registration for one pair of provider DLLs.
#[derive(Clone, Eq, PartialEq, Debug)]
pub struct Plan {
    /// Path written as the 64-bit view's `InprocServer32` default value.
    pub x64_dll: String,
    /// Path written as the 32-bit view's `InprocServer32` default value.
    pub x86_dll: String,
    /// Keys in write order: COM (64-bit, 32-bit), then `OEMForceFeedback` for
    /// every hive and product, then `Axes` for every hive and product.
    pub keys: Vec<PlannedKey>,
}

/// `HKLM\SOFTWARE\Classes\CLSID\{clsid}` in `view`.
pub fn com_class_key(view: View) -> KeyLocation {
    // The 64-bit path is also the 32-bit path once opened with KEY_WOW64_32KEY;
    // WOW64 maps it to `WOW6432Node` (`pr::COM_CLASS_KEY_32`).
    KeyLocation::new(Hive::LocalMachine, view, pr::COM_CLASS_KEY_64)
}

/// `<hive>\...\Joystick\OEM\VID_046D&PID_xxxx`.
pub fn oem_root(hive: Hive, product_id: u16) -> KeyLocation {
    KeyLocation::new(hive, View::Bits64, pr::OEM_BASE_KEY).child(&pr::oem_key_name(product_id))
}

/// `<oem root>\OEMForceFeedback`.
pub fn force_feedback_key(hive: Hive, product_id: u16) -> KeyLocation {
    oem_root(hive, product_id).child(OEM_FORCE_FEEDBACK)
}

/// `<oem root>\OEMForceFeedback\Effects`.
pub fn effects_key(hive: Hive, product_id: u16) -> KeyLocation {
    force_feedback_key(hive, product_id).child(EFFECTS)
}

/// Every `(hive, product)` pair in write order.
pub fn oem_targets() -> impl Iterator<Item = (Hive, u16)> {
    OEM_HIVES.into_iter().flat_map(|hive| {
        pr::SUPPORTED_PRODUCT_IDS
            .into_iter()
            .map(move |product| (hive, product))
    })
}

impl Plan {
    /// The plan for these DLL paths (written verbatim; the caller makes them
    /// absolute).
    pub fn new(x64_dll: &str, x86_dll: &str) -> Self {
        let mut keys = Vec::new();
        for (view, dll) in [(View::Bits64, x64_dll), (View::Bits32, x86_dll)] {
            let class = com_class_key(view);
            keys.push(PlannedKey {
                section: Section::Com,
                key: class.clone(),
                values: vec![value(DEFAULT, RegValue::string(pr::COM_CLASS_NAME))],
            });
            keys.push(PlannedKey {
                section: Section::Com,
                key: class.child(IN_PROC_SERVER_32),
                values: vec![
                    value(DEFAULT, RegValue::string(dll)),
                    value(THREADING_MODEL, RegValue::string(pr::COM_THREADING_MODEL)),
                ],
            });
        }
        for (hive, product) in oem_targets() {
            let root = force_feedback_key(hive, product);
            keys.push(PlannedKey {
                section: Section::OemForceFeedback,
                key: root.clone(),
                values: vec![
                    value(
                        ATTRIBUTES,
                        RegValue::binary(pr::OEM_FORCE_FEEDBACK_ATTRIBUTES.to_vec()),
                    ),
                    value(CLSID, RegValue::string(pr::PROVIDER_CLSID_STRING)),
                ],
            });
            let effects = root.child(EFFECTS);
            keys.push(PlannedKey {
                section: Section::OemForceFeedback,
                key: effects.clone(),
                values: Vec::new(),
            });
            for effect in &pr::EFFECT_REGISTRATIONS {
                keys.push(PlannedKey {
                    section: Section::OemForceFeedback,
                    key: effects.child(effect.guid_string),
                    values: vec![
                        value(DEFAULT, RegValue::string(effect.name)),
                        value(ATTRIBUTES, RegValue::binary(effect.attributes().to_vec())),
                    ],
                });
            }
        }
        for (hive, product) in oem_targets() {
            let axes = oem_root(hive, product).child(AXES);
            keys.push(PlannedKey {
                section: Section::Axes,
                key: axes.clone(),
                values: Vec::new(),
            });
            keys.push(PlannedKey {
                section: Section::Axes,
                key: axes.child(AXIS_X),
                values: vec![
                    value(ATTRIBUTES, RegValue::binary(pr::AXIS_ATTRIBUTES.to_vec())),
                    value(
                        FF_ATTRIBUTES,
                        RegValue::binary(pr::AXIS_FF_ATTRIBUTES.to_vec()),
                    ),
                ],
            });
        }
        Self {
            x64_dll: x64_dll.to_owned(),
            x86_dll: x86_dll.to_owned(),
            keys,
        }
    }

    /// Every planned value with its key, in write order.
    pub fn values(&self) -> impl Iterator<Item = (&KeyLocation, &PlannedValue)> {
        self.keys
            .iter()
            .flat_map(|planned| planned.values.iter().map(move |v| (&planned.key, v)))
    }

    /// The planned value at `key`/`name`, if the plan writes it.
    pub fn value_at(&self, key: &KeyLocation, name: &str) -> Option<&RegValue> {
        self.values()
            .find(|(k, v)| k.identity() == key.identity() && v.name.eq_ignore_ascii_case(name))
            .map(|(_, v)| &v.value)
    }

    /// Every key the plan may create: each planned key and all its ancestors,
    /// parents first, without duplicates.
    pub fn creatable_keys(&self) -> Vec<KeyLocation> {
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for planned in &self.keys {
            for key in planned.key.lineage() {
                if seen.insert(key.identity()) {
                    out.push(key);
                }
            }
        }
        out
    }

    /// The `Effects` keys whose unplanned subkeys belong to another provider.
    pub fn effects_keys(&self) -> Vec<KeyLocation> {
        oem_targets()
            .map(|(hive, product)| effects_key(hive, product))
            .collect()
    }

    /// The `(view, InprocServer32 key, DLL path)` triples.
    pub fn com_servers(&self) -> [(View, KeyLocation, &str); 2] {
        [
            (
                View::Bits64,
                com_class_key(View::Bits64).child(IN_PROC_SERVER_32),
                self.x64_dll.as_str(),
            ),
            (
                View::Bits32,
                com_class_key(View::Bits32).child(IN_PROC_SERVER_32),
                self.x86_dll.as_str(),
            ),
        ]
    }
}

fn value(name: &'static str, value: RegValue) -> PlannedValue {
    PlannedValue { name, value }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_shape() {
        let plan = Plan::new("C:\\a.dll", "C:\\b.dll");
        // 2 views × 2 COM keys + 8 OEM roots × (FF + Effects + 12 effects) + 8 × (Axes + Axes\0).
        assert_eq!(plan.keys.len(), 4 + 8 * 14 + 8 * 2);
        assert_eq!(plan.values().count(), 6 + 8 * (2 + 24) + 8 * 2);
        let sections: Vec<_> = plan.keys.iter().map(|k| k.section).collect();
        assert!(sections.is_sorted(), "sections are written in order");
        assert_eq!(
            plan.value_at(&com_class_key(View::Bits32).child("inprocserver32"), ""),
            Some(&RegValue::string("C:\\b.dll"))
        );
    }
}
