// SPDX-License-Identifier: GPL-3.0-or-later

//! Core data model shared by every LogiControl component.
//!
//! Numeric conventions follow DirectInput: magnitudes, coefficients and
//! directions are signed `-10_000..=10_000`, gains and saturations are
//! `0..=10_000`, times are microseconds.

use num_enum::{IntoPrimitive, TryFromPrimitive};
use std::fmt;

/// DirectInput's nominal maximum (`DI_FFNOMINALMAX`).
pub const NOMINAL_MAX: i32 = 10_000;

/// Wire identifier of an effect type. Values are part of the IPC contract;
/// convert with `ForceEffectKind::try_from(u8)` and `u8::from(kind)`.
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, TryFromPrimitive, IntoPrimitive)]
pub enum ForceEffectKind {
    Constant = 1,
    Ramp = 2,
    Square = 3,
    Sine = 4,
    Triangle = 5,
    SawtoothUp = 6,
    SawtoothDown = 7,
    Spring = 8,
    Damper = 9,
    Friction = 10,
    Inertia = 11,
    Custom = 12,
}

impl ForceEffectKind {
    /// Whether this is one of the five periodic waveforms.
    pub const fn is_periodic(self) -> bool {
        matches!(
            self,
            Self::Square | Self::Sine | Self::Triangle | Self::SawtoothUp | Self::SawtoothDown
        )
    }

    /// Whether this is a firmware-rendered condition (spring, damper, friction, inertia).
    pub const fn is_condition(self) -> bool {
        matches!(
            self,
            Self::Spring | Self::Damper | Self::Friction | Self::Inertia
        )
    }
}

/// Periodic waveform shape.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum Waveform {
    Square,
    Sine,
    Triangle,
    SawtoothUp,
    SawtoothDown,
}

impl Waveform {
    pub const fn kind(self) -> ForceEffectKind {
        match self {
            Self::Square => ForceEffectKind::Square,
            Self::Sine => ForceEffectKind::Sine,
            Self::Triangle => ForceEffectKind::Triangle,
            Self::SawtoothUp => ForceEffectKind::SawtoothUp,
            Self::SawtoothDown => ForceEffectKind::SawtoothDown,
        }
    }

    pub const fn from_kind(kind: ForceEffectKind) -> Option<Self> {
        Some(match kind {
            ForceEffectKind::Square => Self::Square,
            ForceEffectKind::Sine => Self::Sine,
            ForceEffectKind::Triangle => Self::Triangle,
            ForceEffectKind::SawtoothUp => Self::SawtoothUp,
            ForceEffectKind::SawtoothDown => Self::SawtoothDown,
            _ => return None,
        })
    }
}

/// Condition effect class. Conditions are rendered by the wheel firmware, not mixed in software.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum ConditionKind {
    Spring,
    Damper,
    Friction,
    Inertia,
}

impl ConditionKind {
    pub const fn kind(self) -> ForceEffectKind {
        match self {
            Self::Spring => ForceEffectKind::Spring,
            Self::Damper => ForceEffectKind::Damper,
            Self::Friction => ForceEffectKind::Friction,
            Self::Inertia => ForceEffectKind::Inertia,
        }
    }

    pub const fn from_kind(kind: ForceEffectKind) -> Option<Self> {
        Some(match kind {
            ForceEffectKind::Spring => Self::Spring,
            ForceEffectKind::Damper => Self::Damper,
            ForceEffectKind::Friction => Self::Friction,
            ForceEffectKind::Inertia => Self::Inertia,
            _ => return None,
        })
    }
}

/// Which parts of an effect an update carries. Bit values are part of the IPC contract.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Default)]
pub struct EffectUpdateMask(u16);

impl EffectUpdateMask {
    pub const NONE: Self = Self(0);
    pub const DURATION: Self = Self(1 << 0);
    pub const START_DELAY: Self = Self(1 << 1);
    pub const SAMPLE_PERIOD: Self = Self(1 << 2);
    pub const GAIN: Self = Self(1 << 3);
    pub const DIRECTION: Self = Self(1 << 4);
    pub const ENVELOPE: Self = Self(1 << 5);
    pub const TYPE_SPECIFIC: Self = Self(1 << 6);
    pub const AXIS: Self = Self(1 << 7);
    pub const ALL: Self = Self(0x00FF);

    /// Returns `None` when any bit outside [`Self::ALL`] is set.
    pub const fn from_bits(bits: u16) -> Option<Self> {
        if bits & !Self::ALL.0 == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    pub const fn bits(self) -> u16 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl std::ops::BitOr for EffectUpdateMask {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

impl std::ops::BitOrAssign for EffectUpdateMask {
    fn bitor_assign(&mut self, rhs: Self) {
        *self = self.union(rhs);
    }
}

impl fmt::Debug for EffectUpdateMask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EffectUpdateMask({:#06x})", self.0)
    }
}

/// Attack/fade envelope. Levels are `0..=10_000`.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct EffectEnvelope {
    pub attack_level: i32,
    pub attack_time_us: u32,
    pub fade_level: i32,
    pub fade_time_us: u32,
}

/// Parameters common to every effect type.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct EffectCommon {
    /// [`EffectCommon::INFINITE_DURATION`] means "until stopped".
    pub duration_us: u32,
    pub start_delay_us: u32,
    pub sample_period_us: u32,
    /// `0..=10_000`.
    pub gain: i32,
    /// Signed projection onto the steering axis, `-10_000..=10_000`.
    pub direction: i32,
    pub envelope: Option<EffectEnvelope>,
    /// Axis identifier; only the steering axis (0) exists today.
    pub axis: u32,
}

impl EffectCommon {
    pub const INFINITE_DURATION: u32 = u32::MAX;
}

/// Parameters of a condition effect (spring, damper, friction, inertia).
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct ConditionParameters {
    pub kind: ConditionKind,
    pub offset: i32,
    pub positive_coefficient: i32,
    pub negative_coefficient: i32,
    pub positive_saturation: i32,
    pub negative_saturation: i32,
    pub dead_band: i32,
}

/// Type-specific effect parameters.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub enum EffectParameters {
    Constant {
        magnitude: i32,
    },
    Ramp {
        start: i32,
        end: i32,
    },
    Periodic {
        waveform: Waveform,
        /// `0..=10_000`.
        magnitude: i32,
        offset: i32,
        /// Hundredths of a degree.
        phase: u32,
        period_us: u32,
    },
    Condition(ConditionParameters),
    /// One channel of sample-and-hold force values, `1..=4096` samples.
    Custom {
        samples: Vec<i32>,
    },
}

/// A complete, deep-copied effect description. Never contains native pointers.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct EffectDefinition {
    pub common: EffectCommon,
    pub parameters: EffectParameters,
}

impl EffectDefinition {
    pub fn kind(&self) -> ForceEffectKind {
        match &self.parameters {
            EffectParameters::Constant { .. } => ForceEffectKind::Constant,
            EffectParameters::Ramp { .. } => ForceEffectKind::Ramp,
            EffectParameters::Periodic { waveform, .. } => waveform.kind(),
            EffectParameters::Condition(condition) => condition.kind.kind(),
            EffectParameters::Custom { .. } => ForceEffectKind::Custom,
        }
    }
}

/// Playback state of a downloaded effect. Values are part of the IPC contract;
/// convert with `try_from(u8)` and `u8::from`.
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, TryFromPrimitive, IntoPrimitive)]
pub enum EffectPlaybackState {
    Downloaded = 0,
    Delayed = 1,
    Playing = 2,
    Paused = 3,
    Stopped = 4,
    Completed = 5,
}

/// Device-wide commands a DirectInput provider may issue. Values are part of
/// the IPC contract; convert with `try_from(u8)` and `u8::from`.
///
/// Emergency Stop is deliberately absent: only the control role can latch it.
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, TryFromPrimitive, IntoPrimitive)]
pub enum ProviderDeviceCommand {
    Pause = 0,
    Continue = 1,
    ActuatorsOn = 2,
    ActuatorsOff = 3,
    StopAll = 4,
    Reset = 5,
}

/// Device state reported to a DirectInput provider.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Default)]
pub struct ProviderDeviceState {
    pub paused: bool,
    pub actuators_enabled: bool,
    pub has_active_effects: bool,
    pub ready: bool,
    pub emergency_stop_latched: bool,
    pub downloaded_effect_count: u32,
}

/// Live tuning applied by the broker. Gains use the DirectInput `0..=10_000` scale.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct RuntimeSettings {
    pub range_degrees: i32,
    pub master_gain: i32,
    pub periodic_gain: i32,
    pub spring_gain: i32,
    pub damper_gain: i32,
    pub friction_gain: i32,
    pub boundary_force: i32,
    pub idle_autocenter: i32,
}

impl RuntimeSettings {
    pub const DEFAULT: Self = Self {
        range_degrees: 900,
        master_gain: 10_000,
        periodic_gain: 10_000,
        spring_gain: 10_000,
        damper_gain: 10_000,
        friction_gain: 10_000,
        boundary_force: 3_000,
        idle_autocenter: 0,
    };
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Physical wheel model.
///
/// In JSON (control plane, profile store, export files) it is a camelCase
/// string: `drivingForcePro`, `g25`, `drivingForceGt`, `g27`. The numeric
/// value (`try_from(u8)`, `u8::from`) matches the legacy enum.
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, TryFromPrimitive, IntoPrimitive)]
#[cfg_attr(feature = "control", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "control", serde(rename_all = "camelCase"))]
pub enum WheelModel {
    DrivingForcePro = 0,
    G25 = 1,
    #[cfg_attr(feature = "control", serde(rename = "drivingForceGt"))]
    DrivingForceGT = 2,
    G27 = 3,
}

impl WheelModel {
    /// Every model, in numeric order.
    pub const ALL: [WheelModel; 4] = [
        Self::DrivingForcePro,
        Self::G25,
        Self::DrivingForceGT,
        Self::G27,
    ];
}

/// Where a wheel is in the broker's device lifecycle.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
#[cfg_attr(feature = "control", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "control", serde(rename_all = "camelCase"))]
pub enum DeviceLifecycleState {
    Absent,
    Observed,
    Identified,
    Calibrating,
    Switching,
    AwaitingNativeMode,
    NativeModeReady,
    Attached,
    Faulted,
    WaitingForPower,
}

/// Whether a saved wheel configuration maps to exactly one physical wheel.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
#[cfg_attr(feature = "control", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "control", serde(rename_all = "camelCase"))]
pub enum WheelIdentityStatus {
    Confirmed,
    Conflicting,
}

/// Direction of the low-force, hold-to-run force-feedback test.
///
/// `Left` becomes a negative software force and `Right` a positive one.
/// Sign convention: a positive force turns the wheel to the right
/// (clockwise, towards higher steering-axis values) and a negative force
/// turns it to the left; established from a hardware observation on
/// 2026-11-29.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
#[cfg_attr(feature = "control", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "control", serde(rename_all = "camelCase"))]
pub enum ForceTestDirection {
    Left,
    Stop,
    Right,
}

impl ForceTestDirection {
    /// `-1`, `0` or `1`.
    pub const fn sign(self) -> i32 {
        match self {
            Self::Left => -1,
            Self::Stop => 0,
            Self::Right => 1,
        }
    }
}

/// A single immutable seven-byte command understood by classic Logitech wheels.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct LogitechCommand(pub [u8; LogitechCommand::LENGTH]);

impl LogitechCommand {
    pub const LENGTH: usize = 7;

    pub const fn bytes(&self) -> &[u8; Self::LENGTH] {
        &self.0
    }
}

/// Shape of a wheel's HID output report.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct HidReportLayout {
    /// Total output report length including the report ID byte
    /// (`HIDP_CAPS.OutputReportByteLength`).
    pub output_report_len: usize,
    pub report_id: u8,
    pub command_payload_len: usize,
}

impl HidReportLayout {
    /// The eight-byte, report-ID-zero layout used by every supported classic wheel.
    pub const CLASSIC_UNNUMBERED: Self = Self {
        output_report_len: 8,
        report_id: 0,
        command_payload_len: LogitechCommand::LENGTH,
    };

    pub const fn is_valid(&self) -> bool {
        self.output_report_len > 0
            && self.command_payload_len > 0
            && self.command_payload_len < self.output_report_len
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effect_kind_round_trips_and_classifies() {
        for value in 0u8..=20 {
            match ForceEffectKind::try_from(value).ok() {
                Some(kind) => {
                    assert_eq!(u8::from(kind), value);
                    let classes = [
                        kind.is_periodic(),
                        kind.is_condition(),
                        matches!(
                            kind,
                            ForceEffectKind::Constant
                                | ForceEffectKind::Ramp
                                | ForceEffectKind::Custom
                        ),
                    ];
                    assert_eq!(classes.iter().filter(|c| **c).count(), 1);
                }
                None => assert!(value == 0 || value > 12),
            }
        }
    }

    #[test]
    fn update_mask_rejects_unknown_bits() {
        assert_eq!(EffectUpdateMask::from_bits(0x0100), None);
        let mask = EffectUpdateMask::GAIN | EffectUpdateMask::ENVELOPE;
        assert_eq!(mask.bits(), 0x0028);
        assert!(mask.contains(EffectUpdateMask::GAIN));
        assert!(!mask.contains(EffectUpdateMask::AXIS));
        assert!(EffectUpdateMask::ALL.contains(mask));
    }

    #[test]
    fn wheel_model_values_are_stable() {
        assert_eq!(u8::from(WheelModel::DrivingForcePro), 0);
        assert_eq!(u8::from(WheelModel::G25), 1);
        assert_eq!(u8::from(WheelModel::DrivingForceGT), 2);
        assert_eq!(u8::from(WheelModel::G27), 3);
        assert!(WheelModel::try_from(4u8).is_err());
    }

    #[test]
    fn classic_layout_is_valid() {
        assert!(HidReportLayout::CLASSIC_UNNUMBERED.is_valid());
        assert!(
            !HidReportLayout {
                output_report_len: 7,
                report_id: 0,
                command_payload_len: 7
            }
            .is_valid()
        );
    }
}
