// SPDX-License-Identifier: GPL-3.0-or-later
// Protocol behavior independently expressed from new-lg4ff, commit
// 2092db19f7b40854e0427a1b2e39eda9f8d0c3cd (GPL-2.0-or-later).
// Condition scaling preserves behavior translated from DFGT Control,
// commit 426d7007a1d40e4d2de5c5873959620f9066ec1c (MIT); see THIRD_PARTY_NOTICES.md.

//! Encoders for the shared Logitech classic four-slot force-feedback family.
//!
//! Ported from `ClassicWheelProtocol.cs`. Every encoder produces the seven
//! command bytes of one output report ([`LogitechCommand`]); the HID layer
//! formats a command into a report of exactly `HIDP_CAPS.OutputReportByteLength`
//! bytes (report ID first, zero padding after the command). For the classic
//! layout the legacy 8-byte report is `[report_id, command[0..7]]`.
//!
//! Arithmetic is ported exactly, including integer widths, truncating
//! division, clamps, and the one floating-point rounding site (constant force,
//! rounded half away from zero). Model differences come only from the
//! [`WheelProtocolProfile`]; there are no model branches here.

use crate::catalog::{
    AutocenterStrategy, ForceFeedbackProtocolFamily, SteeringRange, SteeringRangeStrategy,
    WheelDefinition, WheelProtocolProfile,
};
use crate::model::{ConditionKind, ConditionParameters, LogitechCommand};
use std::fmt;

/// Operation applied to a firmware slot. The value is the low nibble of the command byte.
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub enum FirmwareSlotOperation {
    /// Start the slot's effect.
    Start = 1,
    /// Stop the slot's effect.
    Stop = 3,
    /// Change the parameters of the slot's running effect.
    Update = 12,
}

/// One of the wheel's four firmware force slots.
///
/// Slot 0 carries the software-mixed constant force; slots 1..=3 carry
/// firmware-rendered conditions.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug)]
pub struct FirmwareSlot(u8);

impl FirmwareSlot {
    /// Number of firmware slots.
    pub const COUNT: u8 = 4;
    /// The constant-force slot.
    pub const CONSTANT: Self = Self(0);

    /// `None` unless `index < 4`.
    pub const fn new(index: u8) -> Option<Self> {
        if index < Self::COUNT {
            Some(Self(index))
        } else {
            None
        }
    }

    /// Accepts any integer; `None` outside `0..=3` (the legacy encoders threw).
    pub const fn from_i32(index: i32) -> Option<Self> {
        if index >= 0 && index < Self::COUNT as i32 {
            Some(Self(index as u8))
        } else {
            None
        }
    }

    /// Zero-based slot index, `0..=3`.
    pub const fn index(self) -> u8 {
        self.0
    }

    /// The command byte for `operation` on this slot: `(0x10 << slot) | operation`.
    pub const fn command_byte(self, operation: FirmwareSlotOperation) -> u8 {
        (0x10u8 << self.0) | operation as u8
    }
}

/// The requested steering range is not supported by this wheel.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct RangeUnsupported {
    /// The rejected range in degrees.
    pub degrees: i32,
}

impl fmt::Display for RangeUnsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the steering range {} is not supported by this wheel",
            self.degrees
        )
    }
}

impl std::error::Error for RangeUnsupported {}

/// The protocol profile cannot be driven by these encoders.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct UnsupportedProfile;

impl fmt::Display for UnsupportedProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("only the Logitech classic four-slot protocol is currently supported")
    }
}

impl std::error::Error for UnsupportedProfile {}

/// One or two commands, sent in order. Avoids allocation on the output path.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct CommandSequence {
    commands: [LogitechCommand; 2],
    len: u8,
}

impl CommandSequence {
    const fn one(command: LogitechCommand) -> Self {
        Self {
            commands: [command, LogitechCommand([0; LogitechCommand::LENGTH])],
            len: 1,
        }
    }

    const fn two(first: LogitechCommand, second: LogitechCommand) -> Self {
        Self {
            commands: [first, second],
            len: 2,
        }
    }

    /// The commands in send order (never empty).
    pub fn as_slice(&self) -> &[LogitechCommand] {
        &self.commands[..usize::from(self.len)]
    }

    /// Number of commands, 1 or 2.
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    /// Always false; present for API symmetry with slices.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl<'a> IntoIterator for &'a CommandSequence {
    type Item = &'a LogitechCommand;
    type IntoIter = std::slice::Iter<'a, LogitechCommand>;

    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

const fn command(bytes: [u8; LogitechCommand::LENGTH]) -> LogitechCommand {
    LogitechCommand(bytes)
}

/// Encoder for one wheel definition.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct ClassicWheelProtocol {
    profile: WheelProtocolProfile,
    steering_range: SteeringRange,
}

impl ClassicWheelProtocol {
    /// Encoder for a catalog definition. Every built-in definition is supported.
    pub fn new(definition: &WheelDefinition) -> Result<Self, UnsupportedProfile> {
        Self::from_parts(definition.protocol_profile, definition.steering_range)
    }

    /// Encoder for an explicit profile and range (for example a profile
    /// without native friction).
    pub fn from_parts(
        profile: WheelProtocolProfile,
        steering_range: SteeringRange,
    ) -> Result<Self, UnsupportedProfile> {
        let layout = profile.native_report_layout;
        if !layout.is_valid()
            || profile.family != ForceFeedbackProtocolFamily::LogitechClassicFourSlot
            || layout.command_payload_len != LogitechCommand::LENGTH
        {
            return Err(UnsupportedProfile);
        }
        Ok(Self {
            profile,
            steering_range,
        })
    }

    /// The protocol profile in use.
    pub const fn profile(&self) -> &WheelProtocolProfile {
        &self.profile
    }

    /// Output report length including the report ID (`HIDP_CAPS.OutputReportByteLength`).
    pub const fn report_len(&self) -> usize {
        self.profile.native_report_layout.output_report_len
    }

    /// Report ID that precedes every command.
    pub const fn report_id(&self) -> u8 {
        self.profile.native_report_layout.report_id
    }

    /// Whether [`Self::range`] accepts `degrees`.
    pub const fn is_range_supported(&self, degrees: i32) -> bool {
        self.steering_range.supports(degrees)
    }

    /// Firmware StopAll (`F3`): stops every slot.
    pub const fn stop_all(&self) -> LogitechCommand {
        command([0xF3, 0, 0, 0, 0, 0, 0])
    }

    /// Disables the firmware autocenter spring (`F5`).
    pub const fn disable_autocenter(&self) -> LogitechCommand {
        command([0xF5, 0, 0, 0, 0, 0, 0])
    }

    /// Enables the firmware autocenter spring (`14`).
    pub const fn enable_autocenter(&self) -> LogitechCommand {
        command([0x14, 0, 0, 0, 0, 0, 0])
    }

    /// Stops one slot.
    pub const fn slot_stop(&self, slot: FirmwareSlot) -> LogitechCommand {
        command([
            slot.command_byte(FirmwareSlotOperation::Stop),
            0,
            0,
            0,
            0,
            0,
            0,
        ])
    }

    /// Constant force in `slot`. `magnitude` is clamped to `-10_000..=10_000`
    /// and mapped to `0x01..=0xFF` (centre `0x80`), rounded half away from zero.
    ///
    /// Sign convention: a positive force turns the wheel to the right
    /// (clockwise, towards higher steering-axis values) and a negative force
    /// turns it to the left; established from a hardware observation on
    /// 2026-11-29. On the wire a positive magnitude therefore produces a byte
    /// below `0x80` (`10_000` gives `0x01`) and a negative magnitude a byte
    /// above it (`-10_000` gives `0xFF`); zero is `0x80`. The earlier
    /// .NET/C++ implementation, and the legacy vectors in
    /// `fixtures/legacy/golden_reports.json`, used the mirrored byte.
    pub fn constant(
        &self,
        slot: FirmwareSlot,
        operation: FirmwareSlotOperation,
        magnitude: i32,
    ) -> LogitechCommand {
        let mut bytes = [0u8; LogitechCommand::LENGTH];
        bytes[0] = slot.command_byte(operation);
        bytes[1] = 0x00;
        bytes[2 + usize::from(slot.index())] = translate_signed_magnitude(magnitude);
        command(bytes)
    }

    /// The commands that set the steering range, in send order.
    pub fn range(&self, degrees: i32) -> Result<CommandSequence, RangeUnsupported> {
        if !self.is_range_supported(degrees) {
            return Err(RangeUnsupported { degrees });
        }
        match self.profile.steering_range {
            SteeringRangeStrategy::ExtendedCommand81 => {
                // Truncating byte casts, as the legacy `(byte)degrees` / `(byte)(degrees >> 8)`.
                Ok(CommandSequence::one(command([
                    0xF8,
                    0x81,
                    degrees as u8,
                    (degrees >> 8) as u8,
                    0,
                    0,
                    0,
                ])))
            }
            SteeringRangeStrategy::DrivingForceProDiscrete => {
                let coarse = match degrees {
                    200 => 0x02,
                    900 => 0x03,
                    _ => return Err(RangeUnsupported { degrees }),
                };
                Ok(CommandSequence::two(
                    command([0xF8, coarse, 0, 0, 0, 0, 0]),
                    command([0x81, 0x0B, 0, 0, 0, 0, 0]),
                ))
            }
        }
    }

    /// Spring (`0B`). "Left" is the negative side, "right" the positive side.
    #[allow(clippy::too_many_arguments)]
    pub fn spring(
        &self,
        slot: FirmwareSlot,
        operation: FirmwareSlotOperation,
        center: i32,
        dead_band: i32,
        left_coefficient: i32,
        right_coefficient: i32,
        left_saturation: i32,
        right_saturation: i32,
    ) -> LogitechCommand {
        // C# `int` arithmetic is unchecked: `center -/+ deadBand / 2` wraps.
        let half = dead_band / 2;
        let mut d1 = scale_condition_position(center.wrapping_sub(half));
        let mut d2 = scale_condition_position(center.wrapping_add(half));
        let mut raw_k1 = scale_signed16_magnitude(left_coefficient);
        let mut raw_k2 = scale_signed16_magnitude(right_coefficient);
        if raw_k1 < 2048 {
            d1 = 0;
        } else {
            raw_k1 -= 2048;
        }
        if raw_k2 < 2048 {
            d2 = 2047;
        } else {
            raw_k2 -= 2048;
        }
        let k1 = scale_raw_coefficient(raw_k1, 4);
        let k2 = scale_raw_coefficient(raw_k2, 4);
        let s1: u16 = u16::from(left_coefficient < 0);
        let s2: u16 = u16::from(right_coefficient < 0);
        command([
            slot.command_byte(operation),
            0x0B,
            (d1 >> 3) as u8,
            (d2 >> 3) as u8,
            (k2 << 4) | k1,
            (((d2 & 7) << 5) | ((d1 & 7) << 1) | (s2 << 4) | s1) as u8,
            scale_saturation(left_saturation.max(right_saturation)),
        ])
    }

    /// Damper (`0C`). `center` and `dead_band` are ignored by the firmware command.
    #[allow(clippy::too_many_arguments)]
    pub fn damper(
        &self,
        slot: FirmwareSlot,
        operation: FirmwareSlotOperation,
        center: i32,
        dead_band: i32,
        left_coefficient: i32,
        right_coefficient: i32,
        left_saturation: i32,
        right_saturation: i32,
    ) -> LogitechCommand {
        let _ = (center, dead_band);
        command([
            slot.command_byte(operation),
            0x0C,
            scale_coefficient(left_coefficient, 4),
            u8::from(left_coefficient < 0),
            scale_coefficient(right_coefficient, 4),
            u8::from(right_coefficient < 0),
            scale_saturation(left_saturation.max(right_saturation)),
        ])
    }

    /// Native friction (`0E`). `center` and `dead_band` are ignored by the firmware command.
    #[allow(clippy::too_many_arguments)]
    pub fn friction(
        &self,
        slot: FirmwareSlot,
        operation: FirmwareSlotOperation,
        center: i32,
        dead_band: i32,
        left_coefficient: i32,
        right_coefficient: i32,
        left_saturation: i32,
        right_saturation: i32,
    ) -> LogitechCommand {
        let _ = (center, dead_band);
        command([
            slot.command_byte(operation),
            0x0E,
            scale_coefficient(left_coefficient, 8),
            scale_coefficient(right_coefficient, 8),
            scale_saturation(left_saturation.max(right_saturation)),
            (if right_coefficient < 0 { 0x10 } else { 0 })
                | (if left_coefficient < 0 { 0x01 } else { 0 }),
            0,
        ])
    }

    /// Encodes a prepared condition: negative parameters map to "left", positive
    /// to "right". Damper and inertia use the damper command; friction uses the
    /// native friction command when the profile supports it and the damper
    /// command otherwise.
    pub fn condition(
        &self,
        slot: FirmwareSlot,
        operation: FirmwareSlotOperation,
        parameters: &ConditionParameters,
    ) -> LogitechCommand {
        let p = parameters;
        match p.kind {
            ConditionKind::Spring => self.spring(
                slot,
                operation,
                p.offset,
                p.dead_band,
                p.negative_coefficient,
                p.positive_coefficient,
                p.negative_saturation,
                p.positive_saturation,
            ),
            ConditionKind::Friction if self.profile.supports_native_friction => self.friction(
                slot,
                operation,
                p.offset,
                p.dead_band,
                p.negative_coefficient,
                p.positive_coefficient,
                p.negative_saturation,
                p.positive_saturation,
            ),
            ConditionKind::Damper | ConditionKind::Inertia | ConditionKind::Friction => self
                .damper(
                    slot,
                    operation,
                    p.offset,
                    p.dead_band,
                    p.negative_coefficient,
                    p.positive_coefficient,
                    p.negative_saturation,
                    p.positive_saturation,
                ),
        }
    }

    /// Autocenter spring parameters (`FE 0D`). `magnitude` is clamped to `0..=10_000`.
    pub fn autocenter_parameters(&self, magnitude: i32) -> LogitechCommand {
        match self.profile.autocenter {
            AutocenterStrategy::Classic => {}
        }
        const KNEE: u32 = 0xAAAA;
        let scaled: u32 = magnitude.clamp(0, 10_000) as u32 * 0xFFFF / 10_000;
        let (mut expanded_a, expanded_b) = if scaled <= KNEE {
            (0x0C * scaled, 0x80 * scaled)
        } else {
            (
                0x0C * KNEE + 0x06 * (scaled - KNEE),
                0x80 * KNEE + 0xFF * (scaled - KNEE),
            )
        };
        expanded_a >>= 1;
        let strength = clamp_byte(expanded_a / KNEE);
        command([
            0xFE,
            0x0D,
            strength,
            strength,
            clamp_byte(expanded_b / KNEE),
            0,
            0,
        ])
    }
}

/// `clamp(m, ±10000) / 10000.0 * 127.0`, rounded half away from zero
/// (`MidpointRounding.AwayFromZero`), then `clamp(0x80 - v, 0x01, 0xFF)`.
///
/// The centre-and-scale mapping follows new-lg4ff's constant-force
/// encoding. The sign is the opposite of what the first implementation
/// assumed (`0x80 + v`): on a physical wheel that turned "left" forces to the
/// right (hardware observation, 2026-11-29). The byte produced for `m` is the
/// legacy byte for `-m`; rounding half away from zero is odd-symmetric, so
/// the mirror is exact.
///
/// This agrees with new-lg4ff: it sends `0x80 + level/256` and mixes a
/// Linux "left" effect (direction `0x4000`) to a positive level, i.e. a byte
/// above `0x80` pulls left, as it does here for a negative force.
fn translate_signed_magnitude(magnitude: i32) -> u8 {
    let clamped = magnitude.clamp(-10_000, 10_000);
    // `f64::round` rounds half away from zero, matching the legacy call.
    let scaled = (f64::from(clamped) / 10_000.0 * 127.0).round() as i32;
    (0x80 - scaled).clamp(0x01, 0xFF) as u8
}

/// `((clamp(v, ±10000) + 10000) * 65535 / 20000) >> 5`, in 64-bit, result `0..=2047`.
fn scale_condition_position(value: i32) -> u16 {
    let bounded = i64::from(value).clamp(-10_000, 10_000);
    (((bounded + 10_000) * 65_535 / 20_000) >> 5) as u16
}

/// `|clamp(c, ±10000)| * 32767 / 10000`, result `0..=32767`.
fn scale_signed16_magnitude(coefficient: i32) -> u32 {
    let bounded = i64::from(coefficient).clamp(-10_000, 10_000);
    (bounded.abs() * 32_767 / 10_000) as u32
}

/// `min(raw * 2, 65535) >> (16 - bits)`, truncated to a byte.
fn scale_raw_coefficient(raw_magnitude: u32, bits: u32) -> u8 {
    let doubled = raw_magnitude.saturating_mul(2).min(65_535);
    (doubled >> (16 - bits)) as u8
}

fn scale_coefficient(value: i32, bits: u32) -> u8 {
    scale_raw_coefficient(scale_signed16_magnitude(value), bits)
}

/// `(clamp(s, 0, 10000) * 65535 / 10000) >> 8`.
fn scale_saturation(saturation: i32) -> u8 {
    let bounded = i64::from(saturation).clamp(0, 10_000);
    ((bounded * 65_535 / 10_000) >> 8) as u8
}

fn clamp_byte(value: u32) -> u8 {
    value.min(u32::from(u8::MAX)) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::definition;
    use crate::model::WheelModel;

    fn dfgt() -> ClassicWheelProtocol {
        ClassicWheelProtocol::new(definition(WheelModel::DrivingForceGT)).unwrap()
    }

    #[test]
    fn slot_bounds_and_command_bytes() {
        assert_eq!(FirmwareSlot::new(4), None);
        assert_eq!(FirmwareSlot::from_i32(-1), None);
        assert_eq!(FirmwareSlot::from_i32(i32::MAX), None);
        let bytes: Vec<u8> = (0..4)
            .map(|i| {
                FirmwareSlot::new(i)
                    .unwrap()
                    .command_byte(FirmwareSlotOperation::Stop)
            })
            .collect();
        assert_eq!(bytes, [0x13, 0x23, 0x43, 0x83]);
        assert_eq!(
            FirmwareSlot::new(3)
                .unwrap()
                .command_byte(FirmwareSlotOperation::Update),
            0x8C
        );
    }

    #[test]
    fn constant_rounds_half_away_from_zero() {
        // The full grid (including midpoints) is pinned by `golden_reports.json`
        // with the legacy (mirrored) sign; these are the boundary bytes the
        // legacy unit tests asserted, mirrored about 0x80 (positive turns
        // right, which is a byte below 0x80; hardware observation 2026-11-29).
        let p = dfgt();
        let slot = FirmwareSlot::CONSTANT;
        assert_eq!(
            p.constant(slot, FirmwareSlotOperation::Start, 0).0,
            [0x11, 0, 0x80, 0, 0, 0, 0]
        );
        assert_eq!(
            p.constant(slot, FirmwareSlotOperation::Start, -10_000).0[2],
            0xFF
        );
        assert_eq!(
            p.constant(slot, FirmwareSlotOperation::Start, 10_000).0[2],
            0x01
        );
        assert_eq!(
            p.constant(slot, FirmwareSlotOperation::Start, i32::MIN).0[2],
            0xFF
        );
        assert_eq!(
            p.constant(slot, FirmwareSlotOperation::Start, i32::MAX).0[2],
            0x01
        );
    }

    #[test]
    fn positive_force_is_below_centre_and_negative_above() {
        // Regression for the reversed force direction seen on hardware
        // (2026-11-29): positive turns right, which is a byte below 0x80.
        let p = dfgt();
        let byte = |m| {
            p.constant(FirmwareSlot::CONSTANT, FirmwareSlotOperation::Update, m)
                .0[2]
        };
        assert_eq!(byte(0), 0x80);
        for m in [40, 1_000, 3_000, 10_000] {
            assert!(byte(m) < 0x80, "{m}");
            assert!(byte(-m) > 0x80, "{m}");
            assert_eq!(u16::from(byte(m)) + u16::from(byte(-m)), 0x100, "{m}");
        }
    }

    #[test]
    fn unsupported_profile_is_rejected() {
        let mut profile = definition(WheelModel::G25).protocol_profile;
        profile.native_report_layout.command_payload_len = 6;
        assert_eq!(
            ClassicWheelProtocol::from_parts(profile, SteeringRange::CONTINUOUS_40_900),
            Err(UnsupportedProfile)
        );
    }
}
